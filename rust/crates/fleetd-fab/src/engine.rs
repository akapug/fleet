//! Job state machine, elastic cores, placement with strict `queue.blocker`,
//! overrun re-placement, `Executor` trait + `LocalProcessExecutor`, and node
//! booking / maintenance displacement & restore.

use crate::compiler_use::{
    self, CompilerUse, CompilerUseCatalog, KindKey, Metric, Sample,
    CompilerUseDefault, ScratchBook, ScratchTarget, ShellCompilerUse, WarmNeed,
};
use crate::grant_release::{
    self, CoreAsk, CpuSample, GrantDirection, GrantMove, GrantRoundTracker, PreviewAnswer,
    PreviewPlaceError, PreviewRefusal, RunningJobGrantState,
};
use crate::jobmeter::{Pool, PoolConfig};
use crate::kind_identity;
use crate::node_runner::{
    self, LookupObservation, MemoryNeedEntry, MemoryPropsDoc, NodeRunnerClaims, TerminalResources,
};
use crate::requirements::{self, Evidence};
use crate::sources::SourceStore;
use crate::store::{
    classify_failure, AttemptRecord, BookingState, FabStore, FailureClass, JobRecord, JobState,
    NodeBooking, NodeRecord, NodeStatus, Receipt, StoreSnapshot, WallSample, FAILURE_CLASS_KEY,
};
use crate::{now_ms, ErrorCode, FabConfig, FabError, FamilyLean, SchedulerRole};
pub use crate::is_reserve_job;
use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) mod booking_notice;
mod unplaced;

// ---------------------------------------------------------------------------
// Placement & queue.blocker types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitRequest {
    pub project: String,
    pub repo: String,
    #[serde(default, alias = "argv")]
    pub command: Vec<String>,
    #[serde(default)]
    pub tip: Option<String>,
    #[serde(default)]
    pub tree: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub min_cores: Option<u32>,
    #[serde(default)]
    pub max_cores: Option<u32>,
    #[serde(default)]
    pub pin_host: Option<String>,
    #[serde(default)]
    pub strict: bool,
    #[serde(default)]
    pub exclude_hosts: Vec<String>,
    #[serde(default)]
    pub land_priority: bool,
    #[serde(default = "default_job_priority")]
    pub priority: String,
    #[serde(default)]
    pub scratch_bytes: u64,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub expected_wall_ms: Option<u64>,
    #[serde(default = "default_true")]
    pub run_now: bool,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub artifacts: Vec<String>,
    #[serde(skip)]
    pub source_bare_dir: Option<PathBuf>,
    /// The tree of `tip` as the server read it from the project's own source repository (`source_check`), never a
    /// request's word: the job record keeps it, and a lane receipt binds to it (DECISIONS 12-04 duty 4 records, call A (3)).
    #[serde(skip)]
    pub verified_tree: Option<String>,
    /// The idempotency key this submit was sent under and its payload's hash, set by the server: the job's commit keeps the
    /// receipt too (`commit_admitted`).
    #[serde(skip)]
    pub keyed: Option<(String, String)>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// Commit the job just admitted and, when its submit named a key, the answer that key gets from now on, in one commit: a
/// fabd that dies here has kept both or neither, so the key sent again names the job or admits the only one (gen3 wrote its
/// operations row in the job's own transaction, fabd/server.py op_job_submit).
pub(crate) fn commit_admitted(store: &mut dyn FabStore, actor: &str, keyed: Option<&(String, String)>, answer: &Value) -> Result<(), FabError> {
    match keyed {
        Some((key, payload_hash)) => store.record_receipt(actor, "job.submit", key, payload_hash, answer.clone()),
        None => store.commit(),
    }
}

/// The submit fields a job record keeps beside its tip, each only when the submit carried it: `kind` (gen3's job kind,
/// `TEST` for `fab test`), `serves` (what the caller says the job serves, checked at the server: gen3 F8d,
/// fabd/server.py `_serves`) and `isolated_home` (the submit's ask for an isolated home).
fn kept_submit_fields(req: &SubmitRequest, extra: &mut BTreeMap<String, Value>) {
    if let Some(tree) = &req.verified_tree {
        extra.insert("tree".to_owned(), json!(tree));
    }
    if let Some(kind) = req.kind.as_deref().filter(|k| !k.is_empty()) {
        extra.insert("kind".to_owned(), json!(kind));
    }
    if let Some(suite) = req.extra.get("suite").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        extra.insert("suite".to_owned(), json!(suite));
    }
    // The scheduler rounds millicores to whole-core bounds. Keep the original ask even when
    // no explicit wall limit causes the rest of the resource map to be retained.
    if let Some(milli) = req.extra.get("resources").and_then(|r| r.get("cpu_millicores")).and_then(Value::as_u64).filter(|&m| m > 0) {
        extra.insert("cpu_millicores_asked".to_owned(), json!(milli));
    }
    for key in ["serves", "gate", "supersede_key", "input", "isolated_home", "executor", "strict_reason", "isolated_network", "unsandboxed", "user_manager", "docker", "hub_ports", "min_core_speed_milli", "floor_hard", crate::node_drain::CANARY_KEY] {
        if let Some(v) = req.extra.get(key).filter(|v| !v.is_null()) {
            extra.insert(key.to_owned(), v.clone());
        }
    }
    if let Some(key) = req
        .extra
        .get("idempotency_key")
        .or_else(|| req.extra.get("key"))
        .and_then(Value::as_str)
    {
        extra.insert("idempotency_key".to_owned(), Value::String(key.to_owned()));
    }
    if req.extra.get("keep_on_loss").and_then(Value::as_bool) == Some(true) {
        extra.insert("keep_on_loss".to_owned(), json!(true));
    }
    if req.extra.get("attached").and_then(Value::as_bool) == Some(true) {
        extra.insert("custody".to_owned(), json!("attached"));
    }
}

fn default_true() -> bool {
    true
}

fn default_job_priority() -> String {
    crate::DEFAULT_JOB_PRIORITY.to_owned()
}

fn deserialize_null_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<Vec<String>>::deserialize(deserializer)?.unwrap_or_default())
}

/// Gen3 `fabd/server.py:artifact_selectors`: literal relative paths under the job's worktree
/// (or `target/...` under its Cargo target), rejecting absolute paths, `..`/`.`/empty segments,
/// NUL bytes, glob metacharacters, duplicates, and overlapping parent/child paths.
pub fn validate_artifact_selectors(values: &[String]) -> Result<(), FabError> {
    for (idx, value) in values.iter().enumerate() {
        if value.is_empty()
            || value.starts_with('/')
            || value.contains('\0')
            || value.contains('\n')
            || value.contains(['*', '?', '[', ']', '{', '}'])
            || value.split('/').any(|w| w.is_empty() || w == "." || w == "..")
        {
            return Err(FabError::new(
                ErrorCode::Invalid,
                format!("an artifact is a literal relative path: {value:?}"),
            ));
        }
        for (jdx, other) in values.iter().enumerate() {
            if idx == jdx {
                continue;
            }
            if value == other
                || value.starts_with(&format!("{other}/"))
                || other.starts_with(&format!("{value}/"))
            {
                return Err(FabError::new(
                    ErrorCode::Invalid,
                    format!("overlapping artifact paths at {value:?}"),
                ));
            }
        }
    }
    Ok(())
}

/// A node a queued job's free-core count refused: the cores it was short there, and how many of them a reclaim of
/// outranked elastic grants makes admission accept (`QueueBlocker::reclaim`). The reserves take back `cores` (a stop
/// ends a borrower's load as well as its claim); the outranked reclaim asks only `reclaim`. When
/// `reclaim_uncovered_only` is set (reclaiming only to lower `uncovered_cores`), only starts the CPU reading has not
/// seen yet (`JobEngine::uncovered_start`) count toward room or shrink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Short { pub host: String, pub cores: u32, pub reclaim: u32, pub reclaim_uncovered_only: bool }

/// Whose a shrink is (`JobEngine::shrink_grant`): the grant's own idle, a reserve taking back its loan, or a waiter that
/// outranks it (its return is published to the waiter's `ClaimWait` under the same store lock as the claim).
#[derive(Clone, Copy)]
enum ShrinkFor<'a> { Idle, Reserve(crate::reserves::Kind), Waiter(&'a str) }

/// A queued job its nodes' free-core count refused: its urgency and every node it may use with what it was short there
/// (`QueueBlocker::claims_short`).
#[derive(Debug, Clone, PartialEq)]
/// `land`: land work (a land class or land_priority; mere p0 priority is not): `outranked_room` reclaims for it on the node
/// it holds (gen3 gatefloor.hold_target), any other waiter only where what it outranks covers its short;
/// `land_reserve`: the land reserve's owner, land or p0 work (`JobEngine::takes_land_reserve`, crate::reserves): its wait
/// wakes the reserve on the node it is least short on (the yield round takes back what it lent, and no new borrower takes
/// it). 9ca0f0ca18 read `land` for this too, so a plain p0 owned the reserve but never woke it (12-15 03:39Z, job_70900e17);
/// `least`: its least cores, what the land reserve on the node it is least short on grows to hold for it.
/// `project`: whose project floor its wait wakes.
/// `reclaim_asks`: returns from grants the reading already saw, by host. Unseen starts return room directly through
/// `uncovered_cores`. Admission credits the rest (`JobEngine::reclaimed_for`) from one placement pass to the next only while
/// the job waits in both and its short there is no fresh debt against whole grants (which already counts every shrink).
/// `asked`: by host, what it was given since `shorts` was measured: a short measured later is net of it.
struct ClaimWait {
    rank: usize, priority: String, queued_ms: u64, shorts: Vec<Short>, land: bool, land_reserve: bool, least: u32, project: String,
    reclaim_asks: BTreeMap<String, u32>, asked: BTreeMap<String, u32>,
}

/// A job waiting for cores, as the resize round reads it: (rank, job id, priority, the nodes it is short on).
type CoreWaiter = (usize, String, String, Vec<String>);

impl ClaimWait {
    /// The node a land waiter holds: the one it is least short on (gen3 gatefloor.hold_target), ties by name.
    fn hold_host(&self) -> Option<&Short> {
        self.shorts.iter().min_by(|a, b| a.cores.cmp(&b.cores).then(a.host.cmp(&b.host)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueBlocker {
    pub reason: String, pub host: Option<String>, pub required_cores: u32, pub available_cores: u32,
    pub blocking_jobs: Vec<String>, pub hold_holder: Option<String>, pub booking_owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub disk_refusal: Option<Value>,
    /// The refusal came from the free-core count (claims, load, a core booking or a reserve), not from anything else.
    #[serde(skip)] pub cores_short: bool,
    /// Maximum grant once other jobs leave, after reserves, bookings and this node's ask cap.
    #[serde(skip)] pub finish_capacity: u32,
    /// The cores the node's claims must give back for this job (claims + its least past the claim capacity), the debt the
    /// free count hides when it clamps at zero; 0 when shrinking claims cannot seat it (a load, a want, a reserve).
    #[serde(skip)] pub deficit: u32,
    /// What of the short a reclaim of outranked elastic grants makes admission accept: with every grant counted whole, the
    /// claims `deficit`; admitted by the reading (only when guaranteed room fits), either an exact (whole) ask's load
    /// shortfall when the cores given back for it would seat it within placement.admit_overcommit_max
    /// (`JobEngine::reclaimed_for`), or the part held by unseen starts (`uncovered_cores`, with `reclaim_uncovered_only`).
    /// 0 otherwise: a shrink toward an elastic grant's least never lowers guaranteed claims or a reading that already saw it.
    #[serde(skip)] pub reclaim: u32,
    /// When set, `reclaim` only lowers `uncovered_cores`, so `outranked_room` counts and shrinks only unseen starts.
    #[serde(skip)] pub reclaim_uncovered_only: bool,
    /// Every node the job may use that its free-core count refused, with what it was short there (`Short`): the reserves
    /// take back its cores and the one resize round reclaims its `reclaim` (`JobEngine::run_grant_release_round`).
    #[serde(skip)] pub claims_short: Vec<Short>,
    /// Nodes where the shortfall is a fresh debt against whole grants, not a lagging CPU reading: a wait there carries no
    /// credit from an earlier pass.
    #[serde(skip)] pub grant_debt: BTreeSet<String>,
    /// Every refusal this placement made, as (host, rule key, cores short): what the pass-over table records
    /// (`crate::pass_overs`), apart from the one reason `last_reason` keeps.
    #[serde(skip)] pub pass_overs: Vec<(Option<String>, String, u32)>,
    /// The hold this placement made or keeps (`JobEngine::finish_hold`): the queue writes it on the job.
    #[serde(skip)] finish_hold: Option<FinishHold>,
}

/// Where a queued job stands in a dispatch pass (`JobEngine::dispatch_order`): bulk after the reserve's own, class, priority,
/// blocked wait, queue time, job id.
type DispatchOrder = (bool, usize, usize, u64, u64, String);

/// The job record's key for its one hold (`FinishHold`).
pub const FINISH_HOLD_KEY: &str = "finish_hold";

/// A job's one hold for a faster node that is full now (gen3 fabd/executors.py finish_holds): its node and its end, both
/// fixed when it is made. It lives on the job's own record, so it goes with the job, shows in `job.get`, and a restart
/// neither forgets what is promised nor lets the job hold a second time. Until it ends, and while the job is still queued,
/// the job's least on that node is promised to it. An end in the past is a spent hold: the job never holds again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FinishHold { host: String, since_ms: u64, until_ms: u64 }

impl FinishHold {
    fn of(job: &JobRecord) -> Option<Self> {
        job.extra.get(FINISH_HOLD_KEY).and_then(|v| Self::deserialize(v).ok())
    }

    /// The job starts: whatever is left of its hold ends now.
    fn spend(job: &mut JobRecord, now: u64) {
        if let Some(hold) = Self::of(job).filter(|h| h.until_ms > now) {
            job.extra.insert(FINISH_HOLD_KEY.to_owned(), json!(Self { until_ms: now, ..hold }));
        }
    }
}

impl QueueBlocker {
    fn for_node(reason: impl Into<String>, host: &str, required_cores: u32, available_cores: u32, blocking_jobs: Vec<String>) -> Self {
        Self { reason: reason.into(), host: Some(host.to_owned()), required_cores, available_cores, blocking_jobs, hold_holder: None, booking_owner: None, disk_refusal: None, cores_short: false, finish_capacity: 0, deficit: 0, reclaim: 0, reclaim_uncovered_only: false, claims_short: Vec::new(), grant_debt: BTreeSet::new(), pass_overs: Vec::new(), finish_hold: None }
    }
    fn for_want(host: &str, wanted: u32, avail: u32, min: u32, jobs: Vec<String>) -> Self {
        // No cores_short or deficit: outside demand must not cause shrink or preemption.
        Self::for_node(format!("{host} fab want {wanted} leaves {avail} free, under ask {min}"), host, min, avail, jobs)
    }
    /// This refusal as the pass-over table keeps it: (host, rule key, cores short).
    fn pass_over(&self) -> (Option<String>, String, u32) {
        let rule = crate::pass_overs::rule_key(&self.reason, self.disk_refusal.is_some(), self.hold_holder.is_some(), self.booking_owner.is_some(), self.cores_short);
        // A `fab want` refusal is a core count too, though never one the grant round reclaims (for_want: no cores_short).
        let short = if self.cores_short || rule == crate::pass_overs::FAB_WANT_RULE { self.required_cores.saturating_sub(self.available_cores) } else { 0 };
        (self.host.clone(), rule, short)
    }
    fn bare(reason: impl Into<String>, host: Option<String>, required_cores: u32) -> Self {
        Self { reason: reason.into(), host, required_cores, available_cores: 0, blocking_jobs: Vec::new(), hold_holder: None, booking_owner: None, disk_refusal: None, cores_short: false, finish_capacity: 0, deficit: 0, reclaim: 0, reclaim_uncovered_only: false, claims_short: Vec::new(), grant_debt: BTreeSet::new(), pass_overs: Vec::new(), finish_hold: None }
    }
}

/// Gen3 policy.pinned_hold (c733f7d185): last queue entry starts patience, not job creation or the
/// last node probe. A resting host cannot drain, but a probe on return never renews the deadline.
struct PinDrain {
    patience_ms: u64,
    max_s: u64,
}

pub(crate) const PIN_NOTE: &str = "; Pin: ";

impl PinDrain {
    fn ended(&self, waited_ms: u64) -> bool {
        self.max_s != 0 && waited_ms.saturating_sub(self.patience_ms) / 1000 >= self.max_s
    }

    /// What the hold keeps for a pin that starts on `least` cores (`PinHold`), or that its window is over.
    fn words(&self, host: &str, waited_ms: u64, least: u32) -> String {
        if self.ended(waited_ms) {
            return format!("the hold window for {host} expired {} s after patience (node.pinned_drain_max_hold_s, including time offline); the job stays pinned but no longer holds the node", self.max_s);
        }
        let bound = if self.max_s == 0 { "with no bound".to_owned() } else { format!("for up to {} s after patience", self.max_s) };
        format!("{host} is kept for this pinned job's start, its least cores ({least}) and its hot disk, {bound} (node.pinned_drain_max_hold_s)")
    }
}

/// gen3 executors.py FLOOR_UNMET: the words of a soft speed floor that relaxed because no node the job may use meets it.
const FLOOR_UNMET: &str = "relaxed at once (no catalog node outside the exclusions meets the floor)";

/// gen3 executors.py `place`: "every node gets its reason". A blocked placement's reason leads with the refusal chosen for
/// it (a stall, a strict pin's drain, else the last node's), then each other node's own, host first, so a stalled or
/// kept node never hides what the job waits on elsewhere. On 12-11 the report named one stalled node and called four
/// others calm, but omitted the reasons two of those four refused the job.
fn every_node_reason(lead: &str, refusals: &[QueueBlocker]) -> String {
    let mut parts = vec![lead.to_owned()];
    for b in refusals {
        let clause = match b.host.as_deref() {
            Some(h) if !b.reason.contains(h) => format!("{h}: {}", b.reason),
            _ => b.reason.clone(),
        };
        if !parts.iter().any(|p| *p == clause || *p == b.reason) {
            parts.push(clause);
        }
    }
    parts.join("; ")
}

/// Gen3 7a6e35e1844f (`engine.unplaced_reason`): put allowed nodes' refusal clauses first,
/// name left-out nodes after, keep `(judged ...)`, cap at `cap` chars, and classify blockers.
pub fn unplaced_reason(reason: &str, cap: usize) -> (String, Vec<(String, Vec<String>)>) {
    let text = reason.trim();
    if text.is_empty() { return ("no refusal recorded".to_owned(), Vec::new()); }
    let (body, judged) = match text.rfind(" (judged ") {
        Some(i) if text.ends_with(')') && !text[i + 9..text.len() - 1].contains(['(', ')']) => (&text[..i], &text[i..]),
        _ => (text, ""),
    };
    let (prefix, rest) = match body.strip_prefix("placement: ") { Some(r) => ("placement: ", r), None => ("", body) };
    let (mut kept, mut left_out) = (Vec::<&str>::new(), Vec::<&str>::new());
    let mut blocks: Vec<(String, Vec<String>)> = Vec::new();
    for clause in rest.split("; ").filter(|p| !p.is_empty()) {
        if let Some((h, tail)) = clause.split_once(' ') {
            let is_left = ["is excluded", "is not the pinned host", "takes only pinned jobs", "core speed ", "is too small for the ask", "declares no volume", "is held", "is down", "is the box fabd runs on"]
                .iter().any(|p| tail.starts_with(p)) || (tail.starts_with("has the ") && tail.contains(" role and takes only"));
            if is_left { left_out.push(h); continue; }
        }
        kept.push(clause);
        // PIN_NOTE says what the hold keeps ("cores and hot disk"), never what refused the job.
        if clause.starts_with("Pin: ") { continue; }
        let host = clause.split_once(' ').and_then(|(h, t)| ["has ", "claims ", "keeps ", "is ", "load ", "measured "].iter().any(|p| t.starts_with(p)).then_some(h));
        if let Some(kind) = classify_block_kind(clause) {
            let entry = match blocks.iter_mut().find(|(k, _)| k == kind) {
                Some(e) => e,
                None => { blocks.push((kind.to_owned(), Vec::new())); blocks.last_mut().unwrap() }
            };
            if let Some(h) = host { if !entry.1.iter().any(|x| x == h) { entry.1.push(h.to_owned()); } }
        }
    }
    let mut parts: Vec<String> = kept.into_iter().map(str::to_owned).collect();
    if !left_out.is_empty() { parts.push(format!("left out: {}", left_out.join(", "))); }
    let mut quote = format!("{prefix}{}", parts.join("; "));
    if quote.chars().count() > cap {
        let take = cap.saturating_sub(3);
        quote = format!("{}...", quote.chars().take(take).collect::<String>());
    }
    (format!("{quote}{judged}"), blocks)
}

fn classify_block_kind(clause: &str) -> Option<&'static str> {
    if clause.contains("on its hot disk") || clause.contains("MB of job scratch") { return Some("hot disk"); }
    if clause.contains("memory") || clause.contains("MemAvailable") || clause.contains("MB free, under") { return Some("memory"); }
    if clause.contains("core") || clause.contains("claims ") || clause.contains("measured idle") || clause.contains("load") || clause.contains("capacity") || clause.contains("pressure") { return Some("cores"); }
    None
}

/// Gen3 7a6e35e1844f (`engine.unplaced_escalations` message format).
#[allow(clippy::too_many_arguments)]
pub fn format_unplaced_escalation(seat: &str, cls: &str, project: &str, job_id: &str, others: usize, batch: &str, cores: f64, waited_s: u64, bound_s: u64, last_reason: &str, cap: usize) -> String {
    let (quote, blocks) = unplaced_reason(last_reason, cap);
    let addr = if seat.is_empty() { String::new() } else { format!("@{seat} ") };
    let more = if others > 0 { format!(" and {others} more of {batch}") } else { String::new() };
    let blocked = if blocks.is_empty() { String::new() } else {
        let items: Vec<String> = blocks.iter().map(|(w, hs)| if hs.is_empty() { w.clone() } else { format!("{w} at {}", hs.join(", ")) }).collect();
        format!(" Blocked on {}.", items.join(" and "))
    };
    let remedies: Vec<String> = blocks.iter().filter(|(_, hs)| !hs.is_empty()).map(|(w, hs)| {
        let joined = hs.join(", ");
        match w.as_str() { "hot disk" => format!("free hot disk on {joined}, or end a job that claims it"), "memory" => format!("free memory on {joined}"), _ => format!("free cores on {joined}") }
    }).collect();
    let remedy = if remedies.is_empty() { "free a node".to_owned() } else { remedies.join("; ") };
    format!("[ACT] {addr}fabd: {cls} job {project}/{job_id}{more} asks {cores} cores and is still unplaced, queued {waited_s}s (dispatch.reserve_unplaced_escalate_s {bound_s}s): {quote}.{blocked} It never starts short of its ask; {remedy}.")
}

/// Gen3 d076bb20a03c (`engine.pin_blocker` / `refusal_blocker`): for a partially booked node
/// (`kept_node == "booked"`), return the actual refusing constraint (`disk`/`memory`/`cores`/
/// `placement`) unless the booking itself caused the refusal; else `{"kind":"pin",...}`.
pub fn pin_blocker(host: &str, kept_node: &str, owner: &str, reason: Option<&str>) -> Value {
    if kept_node == "booked" {
        if let Some(raw) = reason.map(str::trim).filter(|s| !s.is_empty()) {
            let body = match raw.rfind(" (judged ") { Some(i) if raw.ends_with(')') => &raw[..i], _ => raw };
            let body = body.strip_prefix("placement: ").or_else(|| body.strip_prefix("disk_blocked: ")).unwrap_or(body);
            let hpref = format!("{host} ");
            if let Some(clause) = body.split("; ").find(|c| c.starts_with(&hpref)) {
                if !clause.contains("booked cores") && !clause.contains("memory booking") {
                    let kind = match classify_block_kind(clause) { Some("hot disk") => "disk", Some(k) => k, None => "placement" };
                    let mut doc = json!({ "kind": kind, "host": host, "refused": clause });
                    if let (Some(obj), Some((free_mb, ask_mb, claimed_mb, claims, min_free_gb))) = (doc.as_object_mut(), parse_disk_clause_nums(clause)) {
                        obj.insert("free_mb".into(), json!(free_mb)); obj.insert("ask_mb".into(), json!(ask_mb));
                        obj.insert("claimed_mb".into(), json!(claimed_mb)); obj.insert("claims".into(), json!(claims));
                        obj.insert("min_free_gb".into(), min_free_gb);
                    }
                    return doc;
                }
            }
        }
    }
    json!({ "kind": "pin", "host": host, "node": kept_node, "owner": owner })
}

fn parse_disk_clause_nums(clause: &str) -> Option<(u64, u64, u64, u64, Value)> {
    let (_, after_has) = clause.split_once(" has ")?;
    let free_mb: u64 = after_has.split_once(" MB free on its hot disk, under this job's ")?.0.parse().ok()?;
    let (_, after_job) = clause.split_once("under this job's ")?;
    let ask_mb: u64 = after_job.split_once(" MB ")?.0.parse().ok()?;
    let (_, after_plus) = after_job.split_once(" + ")?;
    let claimed_mb: u64 = after_plus.split_once(" MB claimed by ")?.0.parse().ok()?;
    let (_, after_by) = after_plus.split_once(" MB claimed by ")?;
    let claims: u64 = after_by.split_once(' ')?.0.parse().ok()?;
    let (_, after_floor) = after_by.split_once("node.min_free_gb ")?;
    let tok = after_floor.split(|c: char| !c.is_ascii_digit() && c != '.').next()?;
    let floor = if tok.contains('.') { json!(tok.parse::<f64>().ok()?) } else { json!(tok.parse::<u64>().ok()?) };
    Some((free_mb, ask_mb, claimed_mb, claims, floor))
}

const KEEPER_KEY_PREFIX: &str = "keeper-";
/// placement.io_settle_s: how long a start on a node reading past half its I/O bar keeps further starts off it while
/// another node reads calm (the stall reading's own averaging window); 0 turns the settle off.
const DEFAULT_IO_SETTLE_S: u64 = 60;
/// The wall a job's caller declared, ms (`fab test --wall-min`, the submit's `wall_ms` or `resources.wall_ms`), kept on the
/// job: a verdict is owed within it of the job's first start, across every retry (wave 2 E, case 12).
pub const WALL_KEY: &str = "declared_wall_ms";
/// When that verdict is owed, epoch ms: the first attempt's start + the declared wall, stamped at its first placement. A
/// retry has what is left of it (`JobEngine::wall_left_s`).
pub const WALL_BY_KEY: &str = "wall_by_ms";

/// The reason a job ends FAILED with when its declared wall cannot hold another attempt (wave 2 E, case 12): its caller
/// gets "no verdict" at once instead of a run its own deadline cancels.
pub const NO_VERDICT: &str = "NO_VERDICT";

/// The wall a submit declared, in ms: its `wall_ms` or `resources.wall_ms` (`fab test --wall-min`).
fn declared_wall_ms(extra: &BTreeMap<String, Value>) -> Option<u64> {
    extra.get("wall_ms").and_then(Value::as_u64).filter(|&ms| ms > 0)
        .or_else(|| extra.get("resources").and_then(|r| r.get("wall_ms")).and_then(Value::as_u64).filter(|&ms| ms > 0))
}

/// node.link_jobs: each node's link budget, `<host>=<n>` words (`*=<n>` for every node not named), the cargo jobs its
/// Rust jobs run at once (JobEngine::link_jobs). None by default: a node whose disk keeps up needs none. 12-12 21:46Z
/// a node with its fab hot dir on one SAS SSD ran 37, then 53 rust-lld at once from four land gates, each CARGO_BUILD_JOBS =
/// its grant, and its disk collapsed (read 91 + write 169 MB/s, I/O full avg60 93 %, memory pressure 0.09 %).
/// Use node.link_slots instead where the links are the harm: this one also cuts the compiles (12-15: each Rust job after
/// the one holding the budget ran a single rustc on its whole core grant). It is for a node whose disk the compiles
/// themselves overrun; on a node with slots only a word naming that node still applies, never `*`.
pub const LINK_JOBS_SETTING: &str = "node.link_jobs";
pub const DEFAULT_LINK_JOBS: &[&str] = &[];
/// An attempt's cargo job count when node.link_jobs bound it (JobEngine::link_jobs), what its CARGO_BUILD_JOBS was.
const LINK_JOBS_KEY: &str = "link_jobs";
/// node.link_slots: how many links run at once on a node, over every Rust job there, `<host>=<n>` words (`*=<n>` for every
/// node not named). None by default. A job's compiles keep its whole grant: only its cc waits, when it links, for one of
/// the node's slots (node_runner.rs LINK_SLOTS_SH). The setting for a node whose disk a burst of links overruns. A link
/// that waits keeps its cargo job (its rustc's memory is bounded by the grant), so a job compiles less while its links queue.
pub const LINK_SLOTS_SETTING: &str = "node.link_slots";
pub const DEFAULT_LINK_SLOTS: &[&str] = &[];
/// node.link_slot_wait_max_s: the longest one link waits for a slot; past it the link runs without one and the job's log
/// says so, so a stuck holder delays a node's links and never stops them. Under job.silence_s: a waiting job says nothing.
/// 12-15 two 12-core workspace test builds through 4 slots on one SATA SSD: 142 links, the longest wait 241 s.
pub const LINK_SLOT_WAIT_SETTING: &str = "node.link_slot_wait_max_s";
pub const DEFAULT_LINK_SLOT_WAIT_MAX_S: u64 = 600;
/// node.link_slot_poll_ms: how often the one link at the head of the node's line looks for a free slot.
pub const LINK_SLOT_POLL_SETTING: &str = "node.link_slot_poll_ms";
pub const DEFAULT_LINK_SLOT_POLL_MS: u64 = 200;
/// The env pair that hands a job its node's slots, `<slots> <longest wait s> <poll ms>`: the engine's alone, dropped from a
/// submitter's env.
pub const LINK_SLOTS_ENV: &str = "FAB_LINK_SLOTS";

/// How a starting attempt's links are bounded on its node: its CARGO_BUILD_JOBS (node.link_jobs) and its LINK_SLOTS_ENV
/// value (node.link_slots). Neither for one already running, which keeps what it started with.
#[derive(Default)]
struct LinkBounds { jobs: Option<u32>, slots: Option<String> }

/// What a node.link_* setting refuses, as it is loaded (daemon.rs) and as it is set live (server.rs); None: not one of them.
pub(crate) fn validate_link_setting(key: &str, v: &Value) -> Option<Result<(), String>> {
    match key {
        LINK_JOBS_SETTING | LINK_SLOTS_SETTING => Some(crate::daemon::parse_reserve_words::<u32>(key, v).map(|_| ())),
        LINK_SLOT_WAIT_SETTING | LINK_SLOT_POLL_SETTING =>
            Some(v.as_u64().filter(|n| *n >= 1).map(|_| ()).ok_or_else(|| format!("policy.{key} must be a whole number >= 1"))),
        _ => None,
    }
}
/// placement.preempt_max_age_s: a borrower running longer than this is never stopped for a reserve's owner (its progress
/// is worth more than the wait; crate::reserves).
const DEFAULT_PREEMPT_MAX_AGE_S: u64 = 1800;
/// placement.gate_preempt_max: a job a reserve's owner has sent back to the queue this many times (its record's
/// preempt_count) never borrows a reserve for its least again; 0 without limit. 12-12: the clockdag gate job_fa5e90dd was
/// bumped 4 times on one node by p0 land gates and lost 55 min.
const DEFAULT_GATE_PREEMPT_MAX: u64 = 2;
/// placement.refuse_unplaceable (default true): job.submit refuses a strict pin whose least passes its node's threads
/// (JobEngine::unplaceable_cores), or a requirement every node lacks (JobEngine::unplaceable_requires), with
/// PLACEMENT_UNSATISFIABLE; false queues it as before.
pub const REFUSE_UNPLACEABLE: &str = "placement.refuse_unplaceable";
fn format_stall_pct(pct: f64) -> String { if pct.fract().abs() < 1e-9 { format!("{pct:.0}%") } else { format!("{pct:.1}%") } }

/// Full avg60 I/O PSI past `io_bar` and memory PSI past `memory_bar` (gen3 `_stalls`, one bar for both). Placement
/// passes a p0 land gate's own I/O bar (placement.gate_io_pressure_max_pct); every other reading uses one bar for both.
pub fn node_stalls(node: &NodeRecord, io_bar: f64, memory_bar: f64) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(io) = node.io_pressure_full_pct.filter(|p| p.is_finite() && *p > io_bar) { out.push(format!("I/O {}", format_stall_pct(io))); }
    if let Some(mem) = node.memory_pressure_full_pct.filter(|p| p.is_finite() && *p > memory_bar) { out.push(format!("memory {}", format_stall_pct(mem))); }
    out
}

/// Joined stall readout for `capacity.read` (e.g. `"I/O 30% and memory 82%"`), or `None` when calm.
pub fn node_stalled_text(node: &NodeRecord, bar: f64) -> Option<String> {
    let stalls = node_stalls(node, bar, bar);
    (!stalls.is_empty()).then(|| stalls.join(" and "))
}

/// gen5follow_build::build submits an ordinary TEST. Its shape is a ranking hint only:
/// neither the caller's key nor its command authorizes a reserve, a stop or a retry.
fn follow_build(kind: Option<&str>, extra: &BTreeMap<String, Value>, artifacts: &[String], command: &[String]) -> bool {
    kind == Some("TEST") && artifacts == ["out"]
        && extra.get("idempotency_key").or_else(|| extra.get("key")).and_then(Value::as_str)
            .is_some_and(|key| key.starts_with("gen5-follow-"))
        && extra.get("compiler_use").and_then(Value::as_str) == Some("rust")
        && kind_identity::family_of(command).as_deref() == Some("cargo build")
}

/// A job's work as its expected finish is learned (fab placement rebuild wave 2 A): its kind (kind_identity::kind_id) and
/// program family (kind_identity::family_of) within its project and repo (JobEngine::finish_pool reads the kind's walls,
/// else the family's), whether it is a release follow build (`follow_build`, which leans fast), and the wall bound it is
/// cut at (its timeout): a node whose expected finish passes it is no choice while another meets it.
#[derive(Debug, Clone, Copy)]
/// What a job's expected finish is judged against (wave 2 A's wall check): `wall_s` the wall it has left (`JobEngine::wall_left_s`),
/// `bound` when its caller declared that wall (`--wall-min`: a verdict is owed within it of the first start, across every
/// retry), `retry` when an attempt of it already ran.
struct FinishOf<'a> { project: &'a str, repo: &'a str, kind: Option<&'a str>, family: Option<&'a str>, follow: bool, wall_s: Option<u64>, bound: bool, retry: bool }

/// Whose retained walls a job's expected finish reads (JobEngine::finish_pool): its own kind's, or its program family's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WallPool<'a> { Kind(&'a str), Family(&'a str) }

#[derive(Debug, Clone, Copy)]
struct PlacementNeeds<'a> {
    write_bps: Option<u64>,
    scratch_ask: u64, scratch_need: u64, scratch_family: Option<&'a str>,
    /// The scratch need is placement.scratch_unseen_floor's node.expected_disk_gb: the kind has no figure in the book.
    scratch_unseen: bool,
    mem_ask: u64, mem_need: u64, mem_family: Option<&'a str>,
    exclude_key: &'a str, tmp_ask: JobTmpAsk,
    requires: &'a [String], pin_waited_ms: u64,
    min_core_speed_milli: Option<u32>, floor_hard: bool, waited_s: u64,
    /// Land work (`JobEngine::job_class_of` names a class `fab.land_reserve` keeps cores for): it takes the land reserve,
    /// and its speed floor is the land floor (crate::reserves).
    land_work: bool,
    /// A declared gate (JobEngine::declared_gate): it holds its whole grant as a guaranteed claim, not land privileges.
    gate: bool,
    /// What its expected finish is learned from (JobEngine::finish_rank); None ranks by the grant's work as before.
    finish: Option<FinishOf<'a>>,
    /// The submit asked a calm node (`placement.quiet`, `fab test --quiet-node`): the calm gate of a land gate
    /// (placement.gate_max_runq_per_core for placement.timing_patience_s) holds for it too, and its outcome is recorded.
    quiet: bool,
    /// Per node, a lease-possible job's scratch need under `scratch_need` (JobEngine::scratch_by_host); a node not in it
    /// pays `scratch_need`.
    scratch_by_host: Option<&'a BTreeMap<String, WarmNeed>>,
    /// Its grant can shrink (`JobEngine::shrinkable`): a reserve may lend it the part above its least.
    elastic: bool,
    /// fab may stop it and requeue it for a reserve's owner (`JobEngine::restartable`): a reserve may lend it its least too.
    restartable: bool,
    /// Explicit job executor (`placement.executor`), if requested by the submitter.
    executor: Option<&'a str>,
    /// The drain generation this job is the return canary of (`fab node return`): only that drain's hold lets it through.
    drain_canary: Option<&'a str>,
    /// Its kind's learned width and why (`JobEngine::learned_width`, placement.learned_claims): an elastic seat ask places
    /// within it (`plan_placement_with_needs_note`); None places within its ask.
    learned: Option<(u32, &'a str)>,
    /// Which side of a strict pin's hold on the node this job is on (`PinSide`), set per node by `place_among`.
    pin: PinSide<'a>,
}

/// What the strict pins waiting past node.pin_patience_s for one node are kept there while they wait: what they START on,
/// their least cores and their hot disk, never their most. `job` and `waited_s` are the first pin's, `pins` how many.
#[derive(Debug)]
struct PinHold { job: String, waited_s: u64, patience_s: u64, pins: u32, cores: u32, disk: u64, asks: Vec<PinAsk> }

/// One held pin's least cores, and what says which reserve of the node it starts on (`PinHold::within`).
#[derive(Debug)]
struct PinAsk { cores: u32, takes_land: bool, by: String, project: String }

/// Where a hold's cores sit among what is held on the node already: inside the land reserve, a core booking or a project
/// floor (by its index), and the `rest` beside them all.
#[derive(Default)]
struct PinsWithin { land: u32, booking: u32, floors: Vec<u32>, rest: u32 }

/// The phrase of every refusal a `PinHold` makes (pass_overs::rule_key reads it).
pub(crate) const KEPT_FOR_PIN: &str = "kept for strict pin";

impl PinHold {
    fn for_whom(&self) -> String {
        let more = if self.pins > 1 { format!(" and {} more", self.pins - 1) } else { String::new() };
        format!("{KEPT_FOR_PIN} {}{more}, waiting {} s (node.pin_patience_s {})", self.job, self.waited_s, self.patience_s)
    }
    /// A pin starts on the reserve it owns, so its cores are held there, not a second time beside it: each ask goes to the
    /// one of its reserves with the most left (`land` and `booking` cores held, `floors` by project).
    fn within(&self, land: u32, booking: Option<(&str, u32)>, floors: &[(String, u32)]) -> PinsWithin {
        let mut at = PinsWithin { floors: vec![0; floors.len()], ..PinsWithin::default() };
        for a in &self.asks {
            let mut best: (u32, &mut u32) = (0, &mut at.rest);
            if a.takes_land { let left = land.saturating_sub(at.land); if left > best.0 { best = (left, &mut at.land); } }
            if let Some((_, cores)) = booking.filter(|(owner, _)| *owner == a.by) {
                let left = cores.saturating_sub(at.booking);
                if left > best.0 { best = (left, &mut at.booking); }
            }
            for ((project, cores), used) in floors.iter().zip(at.floors.iter_mut()) {
                let left = cores.saturating_sub(*used);
                if *project == a.project && left > best.0 { best = (left, used); }
            }
            *best.1 = best.1.saturating_add(a.cores);
        }
        at
    }
    /// The refusal of a job the cores left beside the hold do not fit. No `cores_short`: shrinking running grants for it
    /// would free cores for the pin, not for it.
    fn cores_refusal(&self, host: &str, avail: u32, min: u32, jobs: Vec<String>) -> QueueBlocker {
        QueueBlocker::for_node(format!("{host} has {} cores {}: {avail} free beside them, under ask {min}", self.cores, self.for_whom()), host, min, avail, jobs)
    }
}

#[derive(Debug, Clone, Copy, Default)]
enum PinSide<'a> {
    #[default]
    Neither,
    /// A strict pin past node.pin_patience_s, judged on its own node: work on a reserve's loan there sits in that reserve,
    /// which is already out of its room, so it is not charged for it twice (`JobEngine::on_loan`).
    Aged,
    /// Any job such a pin holds the node from: it starts beside what the hold keeps.
    Beside(&'a PinHold),
}

/// Reserved cores of a node that borrowers hold: their claims, the guaranteed part of those, and what they use of them.
#[derive(Default)]
struct OnLoan { claimed: u32, least: u32, busy: f64 }

impl<'a> PlacementNeeds<'a> {
    fn from_scratch(scratch: u64, elastic: bool) -> Self {
        Self { write_bps: None, scratch_ask: scratch, scratch_need: scratch, scratch_family: None, scratch_unseen: false, mem_ask: 0, mem_need: 0, mem_family: None, exclude_key: "", tmp_ask: JobTmpAsk { scratch_ask_bytes: scratch, ..JobTmpAsk::default() }, min_core_speed_milli: None, floor_hard: false, waited_s: 0, requires: &[], pin_waited_ms: 0, land_work: false, gate: false, finish: None, quiet: false, scratch_by_host: None, elastic, restartable: false, executor: None, drain_canary: None, learned: None, pin: PinSide::Neither }
    }

    /// These needs as `host` sees them: the scratch need its warm slot nets (scratch_by_host), else the any-node need.
    fn on_host(self, host: &str) -> Self {
        Self { scratch_need: self.warm_on(host).map_or(self.scratch_need, |w| w.need), ..self }
    }

    /// The warm slot `host`'s need was judged over, None when it pays the any-node figure.
    fn warm_on(&self, host: &str) -> Option<WarmNeed> { self.scratch_by_host?.get(host).copied() }
}

// The refusal carries every node's reason and the pass-over rows; a placement is decided once per job per pass.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum PlacementDecision {
    Selected { host: String, cores: u32 },
    Blocked(QueueBlocker),
}

/// One candidate's grant and the bound that kept this evaluation below its ask; `borrowed`: the cores of it reserves lent
/// (crate::reserves), by kind, and whether its least is among them (then only a stop gives them back).
#[derive(Clone)]
struct NodeFit { write_headroom: u64, cores: u32, short_reason: Option<String>, borrowed: BTreeMap<crate::reserves::Kind, u32>, borrowed_least: bool }

/// One placement: its decision, the note it says beside it, and (when the calm gate held for the job: a land gate with a
/// speed floor, or a `placement.quiet` ask) the gate's outcome on the chosen node, recorded on the job and its attempt.
#[derive(Debug, Clone)]
/// `borrow`: the cores of the grant reserves lent, by kind, and whether its least is among them (crate::reserves).
struct Placement { decision: PlacementDecision, note: Option<String>, calm: Option<crate::gate_calm::CalmResult>, borrow: Option<(BTreeMap<crate::reserves::Kind, u32>, bool)> }

impl Placement {
    fn blocked(blocker: QueueBlocker) -> Self { Self { decision: PlacementDecision::Blocked(blocker), note: None, calm: None, borrow: None } }

    fn selected(host: String, fit: NodeFit, max_cores: u32, note: Option<String>, calm: Option<crate::gate_calm::CalmResult>) -> Self {
        let NodeFit { cores, short_reason, borrowed, borrowed_least, .. } = fit;
        let short = short_reason.map(|why| format!("placed on {cores} of its {max_cores} cores: {why}"));
        let lent = (!borrowed.is_empty()).then(|| {
            let words: Vec<String> = borrowed.iter().map(|(k, n)| format!("{n} of its {} reserve", k.word())).collect();
            format!("{host} lent it {} (crate::reserves: it gives them back when their owner wakes{})", words.join(", "),
                if borrowed_least { ", stopped and requeued if a shrink cannot" } else { ", shrinking toward its least" })
        });
        let note = [note, short, lent].into_iter().flatten().reduce(|a, b| format!("{a}; {b}"));
        let borrow = (!borrowed.is_empty()).then_some((borrowed, borrowed_least));
        Self { decision: PlacementDecision::Selected { host, cores }, note, calm, borrow }
    }

    /// A pin or the local fallback places without the calm gate: a quiet ask placed so is recorded unmeasured.
    fn ungated(host: String, fit: NodeFit, max_cores: u32, needs: &PlacementNeeds<'_>) -> Self {
        let calm = needs.quiet.then(|| crate::gate_calm::CalmResult::ungated(&host, needs.waited_s));
        Self::selected(host, fit, max_cores, None, calm)
    }
}

/// The reason an attempt the executor stopped past its timeout ends with (`JobEngine::try_overrun_requeue`, `moved_off`).
pub const OVERRUN_REASON: &str = "overrun_timeout";
/// `JobEngine::recover_orphans`: why a job the last process left reads as it does after a restart.
pub const RESTART_GEN3_ATTEMPT_REASON: &str = "restart_prior_attempt_unseen: a prior daemon placed this job and fabd can neither read nor stop its attempt; job.reconcile requeues it once that process is gone";
pub const RESTART_GEN3_STOPPED_REASON: &str = "restart_prior_attempt_stopped: a prior daemon placed this job and fabd stopped its attempt at startup; claim freed for job.reconcile";
pub const RESTART_STOP_UNCONFIRMED_REASON: &str = "restart_stop_unconfirmed: fabd could not confirm the previous attempt stopped on its node; claim kept until job.cancel or job.reconcile";
pub const RESTART_WITHDRAWN_REASON: &str = "restart_withdrawn: fabd restarted before this attempt launched; back in the queue";
pub const RESTART_REQUEUED_REASON: &str = "restart_requeued: fabd restarted and its attempt ended with it (job.restart_requeue)";
pub const RESTART_UNKNOWN_REASON: &str = "restart_unknown: fabd restarted and its attempt ended with it; job.restart_requeue is off, so job.reconcile requeues it";
pub const RESTART_CANCELLED_REASON: &str = "restart_cancelled: fabd restarted while its cancel was asked; its attempt ended with that process";
/// The attempt record's count of restarts that re-adopted it (`JobEngine::recover_orphans`, `Executor::adopt_attempt`).
pub const RESTART_ADOPTED_KEY: &str = "restart_adopted";

/// A job a restart asks its node about before it ends anything (`JobEngine::recover_orphans`): RUNNING on an attempt gen5
/// placed. One gen3 placed (`gen3_effect_key`) is never re-adopted.
pub fn restart_may_adopt(job: &JobRecord) -> bool {
    job.state == JobState::Running && job.current_attempt_id.is_some() && !job.extra.contains_key("gen3_effect_key")
}

/// A job a restart costs nothing: one it may adopt (`restart_may_adopt`) whose attempt runs under a node executor, which
/// keeps a lost session's attempt node.lifeline_adopt_grace_s for the restarted fabd to re-adopt on the same attempt. A
/// local attempt ends with fabd's own unit (`probe_persisted_attempt` answers Unsupported for it), and a record with no
/// executor is not counted as kept. A fabd-node pass holds a restart only for the jobs this is false for (12-12 22:49Z:
/// it held a release 2330 s and paused dispatch 301 s for 9 node jobs, a staging resident among them, that the
/// restart then re-adopted, every one).
pub fn restart_keeps(job: &JobRecord) -> bool {
    restart_may_adopt(job)
        && job.extra.get("executor").and_then(Value::as_str).is_some_and(|e| !e.is_empty() && !matches!(e, "local" | "local-process"))
}
/// `JobEngine::recover_orphans`: the reason on an attempt record a restart wrote back for an attempt it re-adopted from its
/// node with no record in the store (the releases before c34c783b7e, 12-10 09:00 to 12-11 10:29 PST, kept attempts in
/// memory only and wrote no gen3 attempts row: 12-11 job_5bf00c93 read `"attempts": []` while it ran on the node).
pub const RESTART_REGAINED_REASON: &str = "restart_regained: fabd re-adopted this attempt from its node with no record in its store; the actual start is unknown, so started_ms is the first recovery time";
/// A job's ended attempts, oldest first (`JobEngine::record_attempt_end`): `{attempt, node, reason, exit_code, ended_ms}` each,
/// on the job record `job.get` answers, so why an earlier attempt ended (a restart, a lost lifeline, its exit) stays
/// readable after the job moved on to another; an attempt record need not outlive a restart.
pub const ATTEMPT_HISTORY_KEY: &str = "attempt_history";
/// `job.attempt_history_max`: the newest ended attempts a job keeps in its history.
pub const DEFAULT_ATTEMPT_HISTORY_MAX: usize = 20;

const NO_SPACE_PHRASE: &[u8] = b"No space left on device";

fn is_word_byte(b: u8) -> bool { b.is_ascii_alphanumeric() || b == b'_' }

fn find_word_token(line: &[u8], start: usize, token: &[u8]) -> Option<usize> {
    if token.is_empty() || start + token.len() > line.len() { return None; }
    (start..=line.len() - token.len()).find(|&i| {
        &line[i..i + token.len()] == token
            && (i == 0 || !is_word_byte(line[i - 1]))
            && (i + token.len() == line.len() || !is_word_byte(line[i + token.len()]))
    }).map(|i| i + token.len())
}

fn find_linker_token_end(line: &[u8]) -> Option<usize> {
    let mut best = [&b"ld"[..], b"lld", b"mold", b"collect2", b"rust-lld", b"linking with"]
        .into_iter().filter_map(|tok| find_word_token(line, 0, tok)).min();
    for i in 0..line.len().saturating_sub(3) {
        if &line[i..i + 3] == b"ld." && (i == 0 || !is_word_byte(line[i - 1])) && is_word_byte(line[i + 3]) {
            let mut j = i + 3;
            while j < line.len() && is_word_byte(line[j]) { j += 1; }
            best = Some(best.map_or(j, |b| b.min(j)));
            break;
        }
    }
    best
}

fn line_is_disk_full(line: &[u8]) -> bool {
    line.windows(NO_SPACE_PHRASE.len()).any(|w| w == NO_SPACE_PHRASE)
        || find_word_token(line, 0, b"ENOSPC").is_some()
        || find_linker_token_end(line).is_some_and(|from| {
            [&b"Bus error"[..], b"signal 7", b"signal: 7", b"SIGBUS"].iter().any(|tok| find_word_token(line, from, tok).is_some())
        })
}

/// Last line of `log` indicating ENOSPC or a linker killed by SIGBUS (`fabd/engine.py` `disk_full_line`,
/// gen3 121450ad2453 + 1f2338d1e943), trimmed and capped at 200 characters.
pub fn disk_full_line(log: &[u8]) -> Option<String> {
    log.split(|&b| b == b'\n').rev().find(|raw| line_is_disk_full(raw))
        .map(|raw| String::from_utf8_lossy(raw).trim().chars().take(200).collect())
}

fn read_log_tail(path: &str, max_bytes: usize) -> Vec<u8> {
    // fail-open-allow: reading own attempt log tail to inspect for ENOSPC/SIGBUS
    let Ok(mut f) = File::open(path) else { return Vec::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len > max_bytes as u64 { let _ = f.seek(SeekFrom::Start(len - max_bytes as u64)); }
    let mut buf = Vec::new();
    let _ = f.take(max_bytes as u64).read_to_end(&mut buf);
    buf
}

/// What a dispatched attempt's launch registration decided (`JobEngine::register_launch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Launch {
    /// Run the command (or record the failed prepare as the attempt's failure).
    Run,
    /// No launch: the attempt ended unlaunched and nothing runs.
    Withdrawn,
}

// ---------------------------------------------------------------------------
// Executor trait + LocalProcessExecutor
// ---------------------------------------------------------------------------

/// A declared core speed in thousandths as gen3 writes FAB_CORE_SPEED ("%g": 280 -> "0.28", 1000 -> "1").
pub fn core_speed_env(milli: u32) -> String {
    format!("{}", f64::from(milli) / 1000.0)
}

#[derive(Debug, Clone)]
pub struct ExecutionRequest {
    pub job_id: String,
    pub attempt_id: String,
    pub host: String,
    pub cores: u32,
    pub command: Vec<String>,
    pub workdir: Option<String>,
    pub source_bare_dir: Option<PathBuf>,
    pub tip: Option<String>,
    pub env: BTreeMap<String, String>,
    pub timeout_secs: Option<u64>,
    pub memory_props: Vec<String>,
    /// What the scope's CPU share follows (gen3 engine._weight_class, nodejob.cpu_weight): its class and, for an elastic
    /// grant, the least admission guarantees it. Its class also says whether it is a gate (CpuClaim::gate).
    pub cpu_claim: CpuClaim,
    /// Where a node job's Cargo target lives (gen3 nodejob.lease_target / target_dir).
    pub cargo_target: CargoTarget,
    /// Staged job input `(project, sha256)` for remote `$FAB_INPUT_DIR` materialization.
    pub input: Option<(String, String)>,
    /// Requested artifact selectors (gen3 `job.submit` `artifacts`), collected before worktree cleanup.
    pub artifacts: Vec<String>,
}

/// The engine's committed absolute wall for this attempt, including raises since dispatch.
pub type WallLookup = Arc<dyn Fn(&ExecutionRequest) -> Option<u64> + Send + Sync>;

impl ExecutionRequest {
    /// Read the exact deadline at launch and when it would expire, not on every poll. Never call
    /// under an active-child lock: a combined resize takes the store lock before the child lock.
    pub(crate) fn wall_expired<'a>(&'a self, lookup: Option<&'a WallLookup>, default_s: u64) -> impl FnMut() -> bool + 'a {
        let read = move || lookup.and_then(|f| f(self));
        let mut by = read().unwrap_or_else(|| now_ms().saturating_add(self.timeout_secs.unwrap_or(default_s).max(1).saturating_mul(1000)));
        move || {
            if now_ms() < by { return false; }
            if let Some(raised) = read() { by = raised; }
            now_ms() >= by
        }
    }
}

/// The classes a gate runs as (gen3 nodejob.outweighs_normal under the shipped job.cpu_weight_class_factor): the land
/// work JobEngine::job_class_of names, and priority p0.
pub const GATE_WEIGHT_CLASSES: [&str; 5] = ["land", "gate-authority", "keeper", "push-proof", "p0"];

/// What a node job's scope is weighed by on its node (node_runner job.cpu_weight_by_claim, job.cpu_weight_class_factor).
/// Admission counts a running job's guaranteed claim (JobEngine::guaranteed_of), not its grant: an elastic grant is a
/// ceiling it may burst to while its node has idle cores, and only its least is held for it. A CPUWeight from the grant
/// gave a 1..64 elastic job at its 64-core ceiling 6400 beside a 40-core p0 exact gate's 4000, so on a node bursting
/// past its threads the gate lost its granted cores to work admitted on its least (12-14, a build node's gate
/// job_448595a230b66467b43545f6: four timing tests red at load 84 on 40 threads; green on the same tip and node quiet).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CpuClaim {
    /// gen3 weight_class: the job's land class (land, gate-authority, keeper, push-proof) when it has one, else its
    /// priority (p0, normal, background). Empty: a request with no class, weighed as normal.
    pub class: String,
    /// An elastic grant's guaranteed least (JobEngine::elastic_least): its scope's weight follows this, not the grant.
    /// None: the grant is held whole (a gate, quiet work, an exact or fixed ask), so the weight follows the grant.
    pub least: Option<u32>,
}

impl CpuClaim {
    /// A gate: a class weighted above normal (land, keeper, gate-authority, push-proof, or priority p0; gen3
    /// nodejob.outweighs_normal). Under job.gate_isolation its grant is a reservation ordinary jobs leave free.
    pub fn gate(&self) -> bool {
        GATE_WEIGHT_CLASSES.contains(&self.class.as_str())
    }

    /// A claim of `class` held whole (no elastic least), for callers that build a request by hand.
    pub fn of_class(class: &str) -> Self {
        Self { class: class.to_owned(), least: None }
    }
}

/// What a node's fab jobs give back of its CPU reading (JobEngine::burst_given_back).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct BurstBack {
    /// Cores they run past their grants.
    cores: f64,
    /// Of those, at most what a shrink took from a grant (its placed width less its width now): a waiter's reclaim credit
    /// (JobEngine::reclaimed_for) already holds these.
    shrunk: f64,
}

/// gen3 fabd/defaults.json `placement.leased_slot_fresh_s`: a node's last leased-slot run older than this never nets
/// its scratch need (JobEngine::scratch_by_host).
const DEFAULT_LEASED_SLOT_FRESH_S: u64 = 3600;
/// gen3 fabd/defaults.json `node.gc_timeout_s`: how long a gc pass a stop cut may still run on a node.
const DEFAULT_NODE_GC_TIMEOUT_S: u64 = 1800;
/// `placement.scratch_seed_file`: gen3's resource book the scratch book is seeded from at engine start (JobEngine::boot_book),
/// relative to the state root, as gen3 kept it there (fleet-rebuild 5d093d22 fabd/resourceuse.py Book: `<root>/resource-use.json`).
/// An absolute path names another; "" seeds nothing.
pub const SCRATCH_SEED_FILE: &str = "placement.scratch_seed_file";
/// A job record's scratch book key (kind_identity::kind_of's id), stamped at submit and by rebook_queued.
pub const KIND_ID_KEY: &str = "kind_id";

/// A job's scratch need as the book reads it (JobEngine::scratch_need_for).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScratchNeed { need: u64, family: Option<String>, unseen: bool }

/// What `fab.land_disk_reserve_gb` holds on one node (JobEngine::land_disk_reserve_on): `bytes` held, the setting's
/// `ceiling`, half the disk above the floor, and the scratch book's land-class figure with its kind, when it has one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct LandDiskReserve { bytes: u64, ceiling: u64, half_above_floor: u64, book: Option<(u64, String)> }

impl LandDiskReserve {
    /// Where the figure came from, as a land_disk_reserve refusal names it.
    fn words(&self) -> String {
        let gib = |b: u64| b.div_ceil(crate::BYTES_PER_GIB);
        let ceiling = gib(self.ceiling);
        let mut words = match &self.book {
            Some((b, kind)) if *b <= self.ceiling => format!("land kind `{kind}`'s {} GiB scratch need in the scratch book, under fab.land_disk_reserve_gb {ceiling}", gib(*b)),
            Some((b, kind)) => format!("fab.land_disk_reserve_gb {ceiling}, under land kind `{kind}`'s {} GiB scratch need in the scratch book", gib(*b)),
            None => format!("fab.land_disk_reserve_gb {ceiling}: the scratch book has no land-class figure"),
        };
        let want = self.book.as_ref().map_or(self.ceiling, |(b, _)| (*b).min(self.ceiling));
        if self.bytes < want { words.push_str(&format!(", capped at half the disk above the floor, {} GiB", gib(self.half_above_floor))); }
        words
    }
}
pub const DEFAULT_SCRATCH_SEED_FILE: &str = "resource-use.json";
/// `placement.scratch_unseen_floor` (default on): a kind the scratch book has no figure for is charged
/// node.expected_disk_gb when its ask is less (ScratchBook::knows_scratch); off charges its ask.
pub const SCRATCH_UNSEEN_FLOOR: &str = "placement.scratch_unseen_floor";
pub const DEFAULT_SCRATCH_UNSEEN_FLOOR: bool = true;
/// `placement.scratch_ask_stands` (default on): a scratch ask the submitter stated (`--scratch-gb`, a request's raw
/// resources.scratch_bytes; gen3 server.py `scratch_explicit`) stands over its program family's p90 prior and the unseen
/// floor, both guesses for a job that states nothing; its own kind's measured end use still raises it. A suite's default
/// ask states nothing (12-04: 23 gates on the 10 GiB suite default filled two disks). Off: every prior raises any ask.
pub const SCRATCH_ASK_STANDS: &str = "placement.scratch_ask_stands";
pub const DEFAULT_SCRATCH_ASK_STANDS: bool = true;

// Disabled until the measured-claim review. Each switch is independent of the claims and custody fences.
pub(crate) const MEASURED_CLAIM: &str = "placement.disk_claim_measured";
pub(crate) const CLAIM_SETTLE: &str = "placement.disk_claim_settle_s";
pub(crate) const CLAIM_GROWTH: &str = "placement.disk_claim_growth";
pub(crate) const WRAPPED_FAMILY: &str = "placement.scratch_wrapped_compiler";
const DEFAULT_CLAIM_SETTLE_S: u64 = 120;
const DEFAULT_CLAIM_GROWTH: f64 = 2.0;

/// gen3 placement.learned_claims and its keys (fabd/defaults.json: false, 1, 0, 21600), read live by
/// JobEngine::learned_width: the switch, the cores over a kind's p90 use it places within, the least runs of its program
/// family that stand for a kind with too few of its own (0: none do), and how old a run may be to count.
pub(crate) const LEARNED_CLAIMS: &str = "placement.learned_claims";
pub(crate) const LEARNED_CLAIM_MARGIN_CORES: &str = "placement.learned_claim_margin_cores";
pub(crate) const LEARNED_CLAIM_PRIOR_RUNS: &str = "placement.learned_claim_prior_runs";
pub(crate) const LEARNED_CLAIM_PRIOR_FRESH_S: &str = "placement.learned_claim_prior_fresh_s";
const DEFAULT_LEARNED_CLAIMS: bool = false;
const DEFAULT_LEARNED_CLAIM_MARGIN_CORES: u64 = 1;
const DEFAULT_LEARNED_CLAIM_PRIOR_RUNS: u64 = 0;
const DEFAULT_LEARNED_CLAIM_PRIOR_FRESH_S: u64 = 21_600;

/// The learned-width keys' shapes (gen3 policy.py validate): a switch, and whole numbers (the freshness at least 1 s).
pub(crate) fn validate_learned_claim_setting(key: &str, v: &Value) -> Result<(), String> {
    let expected = match key {
        LEARNED_CLAIMS if !v.is_boolean() => "true or false",
        LEARNED_CLAIM_MARGIN_CORES | LEARNED_CLAIM_PRIOR_RUNS if v.as_u64().is_none() => "a whole number >= 0",
        LEARNED_CLAIM_PRIOR_FRESH_S if v.as_u64().is_none_or(|n| n == 0) => "a whole number of seconds >= 1",
        _ => return Ok(()),
    };
    Err(format!("policy.{key} must be {expected}"))
}

pub(crate) fn validate_claim_setting(key: &str, v: &Value) -> Result<(), String> {
    let expected = match key {
        MEASURED_CLAIM | WRAPPED_FAMILY if !v.is_boolean() => "true or false",
        CLAIM_SETTLE if v.as_u64().is_none_or(|n| n == 0) => "positive whole seconds",
        CLAIM_GROWTH if !v.as_f64().is_some_and(|n| n.is_finite() && n >= 1.0) => "a finite number >= 1",
        _ => return Ok(()),
    };
    Err(format!("policy.{key} must be {expected}"))
}
/// A job record's mark that its scratch need is that floor: what a disk refusal names as its need (need_words).
const SCRATCH_UNSEEN_KEY: &str = "scratch_unseen_floor";

/// Where a node job's Cargo target lives, decided at dispatch from the job's effective `compiler_use` (gen3
/// fleet-rebuild 5d093d22 fabd/nodejob.py `target_dir`, `lease_target`): a Rust job leases one of its repo's warm
/// slots under `<node root>/hot/target` for its whole life, so a second job of the repo builds warm instead of cold in
/// its own room; a Rust job with secrets builds in its own room, never the repo's shared estate; anything else gets
/// no `CARGO_TARGET_DIR`. A submitter that set `CARGO_TARGET_DIR` itself keeps it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CargoTarget {
    /// Not a Rust job (or a record from before `compiler_use`): no `CARGO_TARGET_DIR`; its disk is its room.
    #[default]
    NoTarget,
    /// A Rust job with secrets, an unsandboxed one, or one whose repo key cannot name a slot: `<room>/target`.
    Room,
    /// A Rust job: lease one of `repo_key`'s warm slots; `slot_max_gb` (0: never emptied) bounds what a slot keeps
    /// at exit, named by `slot_max_setting` (`ci.target_slot_max_gb` or `job.target_slot_max_gb`).
    Warm { repo_key: String, slot_max_gb: u64, slot_max_setting: String },
    /// The submitter's env sets `CARGO_TARGET_DIR`: left alone, and its disk custody is unknown.
    Own,
}

impl CargoTarget {
    /// The target placement for `job` (its `compiler_use`, `has_secrets`, env, and `target_slot_max_gb` as
    /// resolved at submit). A slot's name is gen3's mirror key `<project>-<repo>`, so a node's gen3 warm slots are this
    /// job's too; a key that is not a plain file name builds in the room.
    pub fn for_job(job: &JobRecord) -> Self { Self::of(&job.project, &job.repo, &job.env, &job.extra) }

    /// for_job's decision from a job's parts, so a submit judges a lease before its record exists (scratch_by_host).
    pub fn of(project: &str, repo: &str, env: &BTreeMap<String, String>, extra: &BTreeMap<String, Value>) -> Self {
        if env.contains_key("CARGO_TARGET_DIR") { return Self::Own; }
        if extra.get("compiler_use").and_then(Value::as_str) != Some("rust") { return Self::NoTarget; }
        if extra.get("has_secrets").and_then(Value::as_bool).unwrap_or(false) { return Self::Room; }
        // Only the sandbox keeps another tree this job builds out of the slot (SANDBOX_SH's two cargo configs).
        if requirements::effective_unsandboxed(extra) { return Self::Room; }
        let repo_key = format!("{project}-{repo}");
        let plain = !repo_key.starts_with(['.', '-']) && repo_key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        // Slot zero of repo.1 would share repo's slot 1 directory under a different lock. Match GC's slot_repo:
        // _ct_lease appends only positive, unpadded decimal indices. Judge this at admission as well as dispatch.
        let numbered = repo_key.rsplit_once('.').is_some_and(|(_, n)| {
            !n.is_empty() && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit())
        });
        if !plain || repo_key.contains("..") || numbered { return Self::Room; }
        let slot_max_gb = extra.get("target_slot_max_gb").and_then(Value::as_u64).unwrap_or(0);
        let slot_max_setting = extra.get("target_slot_max_setting").and_then(Value::as_str).unwrap_or("job.target_slot_max_gb").to_owned();
        Self::Warm { repo_key, slot_max_gb, slot_max_setting }
    }
}

#[derive(Debug, Clone)]
pub struct ExecutionOutput {
    pub exit_code: i32,
    pub log_path: String,
    pub cancelled: bool,
    pub overrun: bool,
    pub reserved_cpus: Vec<u32>,
    /// The CPU-seconds the attempt's command ran (its cgroup's `cpu.stat` usage, else its process's own and reaped
    /// children's times), or None when nothing said: an unread cost is UNKNOWN, never 0 (gen3 fabd/engine.py records each
    /// job's `cpu_s`; the land meter's rung-CPU stage reads it).
    pub cpu_s: Option<f64>,
}

/// A dispatch pause as a lease (`JobEngine::pause_dispatch_lease`; a rollback's, or the fabd-node pass's drain before a
/// restart): the hold in force, and the ids a resume cancelled, each until its own deadline. Every read lapses what is
/// past due first, so no lost reply or ordering leaves dispatch paused past a deadline.
#[derive(Default)]
pub struct DispatchLease {
    held: Option<DispatchHold>,
    cancelled: BTreeMap<String, u64>,
}

/// `<state root>/<this>`: a dispatch fence fabd boots under (fabd_node's restart writes it first). A fabd that starts with
/// it holds dispatch paused under the id it names, with no deadline, until a resume under that id
/// (`admin.dispatch resume`): the pass lifts it only once the restarted fabd reports the disk policy it must run
/// (`effective_disk_policy`), so a release never admits work before its policy is proven. Fail closed: a fence that
/// does not read still fences, under BOOT_FENCE_ID.
pub const DISPATCH_FENCE_REL: &str = "run/dispatch-fence";
pub const BOOT_FENCE_ID: &str = "boot-fence";

/// The pause in force: the id holding it, its lease deadline (renewed up to `not_after`), the deadline its client set,
/// and the reason the client gave, so a queued job's reason names who paused dispatch and why, never a guessed cause.
struct DispatchHold {
    id: String,
    until: u64,
    not_after: u64,
    reason: Option<String>,
}

impl DispatchLease {
    /// The lease a fabd starts with: the boot fence its state root holds (DISPATCH_FENCE_REL), else none.
    pub fn at_boot(state_root: &std::path::Path) -> Self {
        let path = state_root.join(DISPATCH_FENCE_REL);
        // fail-open-allow: fails closed; a fence that does not read still fences, under BOOT_FENCE_ID (arm below).
        let id = match fs::read_to_string(&path) {
            Ok(text) => text.lines().next().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(BOOT_FENCE_ID).to_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(e) => { eprintln!("fabd: the boot fence {} did not read ({e}): dispatch starts fenced under {BOOT_FENCE_ID}", path.display()); BOOT_FENCE_ID.to_owned() }
        };
        eprintln!("fabd: dispatch starts fenced under {id} ({}): admin.dispatch resume {id} lifts it", path.display());
        let reason = Some(format!("the boot fence {}: the fabd-node pass lifts it once the restarted fabd runs the disk policy fabd.json states", path.display()));
        Self { held: Some(DispatchHold { id, until: u64::MAX, not_after: u64::MAX, reason }), cancelled: BTreeMap::new() }
    }

    fn lapse(&mut self, now: u64) {
        if self.held.as_ref().is_some_and(|h| h.until <= now) {
            self.held = None;
        }
        self.cancelled.retain(|_, until| *until > now);
    }

    fn in_force(lease: &Mutex<DispatchLease>) -> bool {
        let mut lease = lease.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        lease.lapse(now_ms());
        lease.held.is_some()
    }

    /// A queued job's reason under the pause in force: its id, the reason its client gave, and the time left until the
    /// client's own deadline ("dispatch paused by fabd-node-drain-5a01fc46f244 (fabd-node drain before restart onto
    /// 5a01fc46f244), up to 240 s more"). None when no pause is in force.
    fn words(lease: &Mutex<DispatchLease>) -> Option<String> {
        let now = now_ms();
        let mut lease = lease.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        lease.lapse(now);
        lease.held.as_ref().map(|h| {
            let why = h.reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default();
            format!("dispatch paused by {}{why}, up to {} s more", h.id, h.not_after.saturating_sub(now).div_ceil(1000))
        })
    }
}

pub trait Executor: Send + Sync {
    /// Bind the engine's wall reader once, before dispatch. Executors without a timer need none.
    fn bind_wall_lookup(&self, _lookup: WallLookup) {}
    /// The node's own work before a command can start (its checkout, reaching the node): THE PAUSE POINT between dispatch
    /// and launch (DECISIONS 12-04, duty 3 dispatch design call B). The attempt thread runs it outside the store lock, after
    /// dispatch committed the job DISPATCHED, and launches (`execute`) only after it; a cancel or a drain in this window
    /// must leave no launch to make (blackbox/03-fab/gap-fab-dispatch-cancel-before-launch.json,
    /// gap-fab-drain-stops-in-flight-dispatch.json).
    fn prepare(&self, _req: &ExecutionRequest) -> Result<(), FabError> {
        Ok(())
    }
    fn execute(&self, req: &ExecutionRequest) -> Result<ExecutionOutput, FabError>;
    fn cancel_attempt(&self, attempt_id: &str) -> Result<bool, FabError>;
    /// Stop a persisted attempt on `host` after a daemon restart or gen3 cutover (outside this process's active map).
    /// Returns `Ok(true)` if stopped, `Ok(false)` if confirmed absent, or `Err` if stop could not be confirmed.
    fn cancel_persisted_attempt(&self, _host: &str, _key: &str, _executor_hint: Option<&str>) -> Result<bool, FabError> {
        Ok(false)
    }
    /// What `host` holds of a persisted attempt a restart found RUNNING (`JobEngine::recover_orphans`), without stopping
    /// it. `Err` when the host cannot be read.
    fn probe_persisted_attempt(&self, _host: &str, _key: &str, _executor_hint: Option<&str>) -> Result<PersistedAttempt, FabError> {
        Ok(PersistedAttempt::Unsupported)
    }
    /// Re-adopt an attempt `probe_persisted_attempt` found `Alive` or `Exited`: follow it to its end as `execute` does,
    /// on the same attempt, and answer its output (gen3: fleet-rebuild fabd/engine.py:3530 `_watch_exits` published the
    /// exits of node jobs a restarted fabd found, fabd/executors.py:6728 `lookup`).
    /// Call `confirmed` once when the node acknowledges the attachment or returns a saved exit, not on a local spawn.
    fn adopt_attempt(&self, req: &ExecutionRequest, _confirmed: &mut dyn FnMut()) -> Result<ExecutionOutput, FabError> {
        Err(FabError::new(ErrorCode::Unavailable, format!("this executor keeps no attempt past its process: {} cannot be adopted", req.attempt_id)))
    }
    fn resize_attempt(&self, attempt_id: &str, new_cores: u32) -> Result<u32, FabError>;
    /// The ask a running attempt's resize door (`$FAB_RESIZE`) holds unanswered, as this executor's last
    /// `observe_attempt` of it read; taking it clears it here. None when there is none or this executor has no door.
    fn door_ask(&self, _attempt_id: &str) -> Option<DoorAsk> { None }
    /// The engine's answer to a door ask (`JobEngine::answer_door_ask`): the executor hands `line` back to the job (gen3
    /// nodejob.resize_door: its log and `$FAB_RESIZE.said`) and marks `ask` answered, so the next look skips it.
    fn answer_door(&self, _attempt_id: &str, _ask: &DoorAsk, _line: &str) {}
    fn handles_node(&self, _node: &NodeRecord) -> bool {
        true
    }
    /// Node root on `host` when this executor launches remote node jobs (and therefore runs under fabd's bwrap
    /// sandbox when `job.sandbox = bwrap`), or `None` for local-process executors.
    fn sandbox_node_root(&self, _host: &str) -> Option<String> { None }
    /// The engine registered this attempt's launch (`JobEngine::register_launch`, under the store lock): a cancel from now
    /// until `execute` spawns its command must find it, so the command never starts. An executor that has no such window
    /// keeps nothing.
    fn expect_launch(&self, _attempt_id: &str) {}
    /// The attempt is over for the engine (its execute returned, or it never ran): whatever this executor kept for its
    /// launch window goes, so what it keeps is bounded by the attempts in flight.
    fn settled(&self, _attempt_id: &str) {}
    /// Whether `attempt_id` currently has a live process on this executor (`None` when unknown).
    fn is_attempt_alive(&self, _attempt_id: &str) -> Option<bool> { None }
    /// What the silence watchdog can read of a RUNNING attempt now (`AttemptSight`). An attempt still in its launch window
    /// (`expect_launch` seen, the command not spawned) is `Launching`, never `Unread`: the watchdog owes it a look once it starts.
    fn observe_attempt(&self, _attempt_id: &str) -> AttemptSight { AttemptSight::Unread }
    /// Capture a Gen3 `nodejob.py:process_snapshot` of the running attempt BEFORE signalling it.
    fn capture_attempt_snapshot(&self, _attempt_id: &str, _cap: usize, _why: &str) -> Option<Vec<u8>> { None }
    /// Stream a finished attempt's collected artifact tar (`./.fabd-artifacts.json` + `./tree/...`)
    /// from `host` for `attempt_key` (up to `max_bytes`). Returns `Ok(None)` when absent or unsupported.
    fn fetch_artifacts_tar(
        &self,
        _host: &str,
        _attempt_key: &str,
        _max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, FabError> {
        Ok(None)
    }
    /// Read a byte window `[offset, offset + limit)` of a remote attempt's log on `host`
    /// for `remote_key` (gen3 `job.log node=true` SSH fallback). Returns `Ok(None)` when
    /// absent or unsupported by this executor.
    /// The node's terminal record of an ended attempt (LOOKUP_SH: its `.resources` end occupancy, its `.hops` scratch
    /// custody, its `.slot` warm-slot reading, its `.hotdisk`), read once its `execute` or `adopt_attempt` returned and
    /// before `settled` (gen3 fabd/engine.py `_watch_exits` read each exit through executors.py `lookup`). None when this
    /// executor keeps no such record or the node cannot be read; the scratch book then learns nothing from the run.
    fn terminal_resources(&self, _host: &str, _attempt_id: &str) -> Option<TerminalResources> { None }
    fn read_remote_log(
        &self,
        _host: &str,
        _remote_key: &str,
        _offset: u64,
        _limit: usize,
    ) -> Result<Option<RemoteLogSlice>, FabError> {
        Ok(None)
    }
}

/// One page read from a remote node's attempt log (`Executor::read_remote_log`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteLogSlice {
    pub bytes: Vec<u8>,
    pub total_size: u64,
    pub offset: u64,
}

/// One ask a running job made through its own resize door, `$FAB_RESIZE` (gen3 fleet-rebuild fabd/nodejob.py:932
/// resize_door): a FIFO in the job's room it writes a core count to, `N` or `release N`. The engine moves the grant
/// through the same regrant `fab job resize` takes (`JobEngine::resize_job`), so the ask is bounded the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DoorAsk {
    /// The door's count of asks this attempt made: an answer names the one it answers.
    pub seq: u64,
    pub cores: u32,
    /// `release N`: N is also the attempt's ceiling from now on (gen3 `.release`), so no later resize widens past it.
    pub release: bool,
}

/// What an executor's host holds of an attempt the last fabd process ran (`Executor::probe_persisted_attempt`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistedAttempt {
    /// Its run still runs: `adopt_attempt` takes it over.
    Alive,
    /// It ended on its own while no fabd held it, with this exit code: `adopt_attempt` finishes it with that.
    Exited(i32),
    /// Gone, or a stop (a lost lifeline's, a cancel's) ended it: nothing to adopt.
    Ended,
    /// This executor keeps no attempt past its process.
    Unsupported,
}

#[derive(Debug, Clone, Default)]
pub struct AttemptObservation {
    pub log_bytes: u64,
    pub cpu_usec: u64,
    pub expect_min: Option<u64>,
    pub waiting_on: Option<String>,
    /// Why its CPU reading misses work it did (gen3 resourceuse.UNMETERED_WHY): `docker` when its room holds the job-local
    /// docker producer's launch witness (node_runner DOCKER_WITNESS); empty for a metered attempt.
    pub unmetered: Vec<String>,
    /// Its hot-disk reading (node_runner WRITTEN_SH), recorded on its job as an observation. None when the probe read none.
    pub disk: Option<DiskObservation>,
    /// Kernel writes charged to this attempt, independent of the directory walk.
    pub write_io: Option<Box<crate::write_rate::AttemptSample>>,
}

/// A running attempt's hot-disk reading as the observe probe sent it (node_runner WRITTEN_SH): its room, the cargo target
/// it writes, how long ago the node sampled them (the node's own clock, so no skew), the target's kind (`room`: none
/// outside the room; `slot`: a leased warm slot, with its bytes as leased; `other`) and path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskObservation {
    pub room_bytes: u64,
    #[serde(default)] pub target_bytes: Option<u64>,
    pub age_s: u64,
    pub target_kind: String,
    #[serde(default)] pub lease_bytes: Option<u64>,
    #[serde(default)] pub target: Option<String>,
}

impl DiskObservation {
    /// The probe's six words: room KiB, target KiB, age s, kind, lease bytes, target path (`-` for none); None when the
    /// room or age does not read.
    pub fn parse<'a>(parts: &mut impl Iterator<Item = &'a str>) -> Option<Self> {
        let (room, tgt, age, kind, lease, target) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        let kib = |s: &str| s.parse::<u64>().ok().and_then(|k| k.checked_mul(1024));
        let some = |s: &'a str| (s != "-").then_some(s);
        Some(Self {
            room_bytes: kib(room)?, target_bytes: some(tgt).and_then(kib), age_s: age.parse().ok()?,
            target_kind: kind.to_owned(), lease_bytes: some(lease).and_then(|b| b.parse().ok()), target: some(target).map(str::to_owned),
        })
    }

    /// Room plus the whole target, the units a terminal reading (and the scratch book) counts in.
    pub fn total(&self) -> u64 { self.room_bytes.saturating_add(self.target_bytes.unwrap_or(0)) }
}

/// A reading as a job record keeps it (`disk_reading`): the attempt it is of and when the node sampled it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskReading { pub attempt: String, pub at_ms: u64, #[serde(flatten)] pub obs: DiskObservation }

/// The most a job's current attempt has been read to hold (`disk_hw`): its room, its leased slot's growth over the bytes
/// as leased, and room plus target. A sampled peak, so a lower bound on its real one; an observation, never netted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskHighWater { pub attempt: String, pub room: u64, #[serde(default)] pub growth: Option<u64>, pub total: u64 }

/// One job's hot-disk claim on its node, as `disk_claim_of` judges it for placement, refusals and gc alike: the bytes
/// it claims, and the most its current attempt was read to hold (an observation, never netted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskClaim { pub claim: u64, pub high_water: Option<u64>, pub slot_now: Option<u64> }

/// A running attempt's warm-slot lease as the sweep read it (`JobEngine::record_slot_lease`), the terms its claim is
/// judged on at each admission (`disk_claim_of`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotLease { pub attempt: String, pub lease_bytes: u64, pub terms: crate::compiler_use::SlotTerms, pub cold: u64, pub ask: u64 }

/// The job record key a `SlotLease` rides under.
pub const SLOT_LEASE_KEY: &str = "slot_lease";

/// The index of the warm slot at `path` (node_runner _ct_lease: `<repo key>` is slot 0, `<repo key>.N` slot N).
fn slot_index(path: &str, repo_key: &str) -> Option<u64> {
    let rest = path.rsplit('/').next()?.strip_prefix(repo_key)?;
    if rest.is_empty() { Some(0) } else { rest.strip_prefix('.')?.parse().ok() }
}

/// A refusal's words for the slot a need was judged over.
fn slot_words(w: WarmNeed) -> String {
    format!("its repo's warm slot {}, which held {} MB at its last exit, placement.leased_slot_net_of_existing", w.slot, w.held / compiler_use::MIB)
}

/// What the silence watchdog learns of one RUNNING attempt (`Executor::observe_attempt`).
#[derive(Debug, Clone)]
pub enum AttemptSight {
    /// The engine registered its launch and the executor has not spawned its command yet. The record reads RUNNING from
    /// `register_launch` on, so a sweep can land in this window; it owes the attempt a look the round after it starts.
    Launching,
    /// Started: its log and CPU as read now.
    Seen(AttemptObservation),
    /// Not readable now: a host in its probe cooldown, a probe that failed, or an attempt this executor does not hold.
    Unread,
}

/// The silence watchdog's clock (`JobEngine::silence_watchdog_round`): when the last full sweep ran, and the attempts a
/// look found still launching, which each later round looks at until they start.
#[derive(Default)]
struct SilenceClock {
    last_sweep_ms: u64,
    owed: BTreeSet<String>,
}

struct RunningChild {
    child: Child,
    pgid: u32,
    job_cgroup: Option<PathBuf>,
    log_path: PathBuf,
    job_dir: PathBuf,
    scratch_dir: PathBuf,
    cancelled: bool,
    cores: u32,
}

/// The clock ticks per second procfs reports process times in (Linux's USER_HZ, fixed at 100 for every userspace reader:
/// sysconf(_SC_CLK_TCK)); the kernel's ABI, not a policy.
const PROC_TICKS_PER_S: f64 = 100.0;

/// A job cgroup's CPU-seconds: its `cpu.stat` usage_usec (every process that ran in it, reaped or orphaned), or None.
fn cgroup_cpu_s(cgroup: &std::path::Path) -> Option<f64> {
    // fail-open-allow: a cgroup stat that does not read is an UNKNOWN cost (None), never a 0 (task/12179's rule).
    let text = fs::read_to_string(cgroup.join("cpu.stat")).ok()?;
    let usec: u64 = text.lines().find_map(|l| l.strip_prefix("usage_usec "))?.trim().parse().ok()?;
    Some(round3(usec as f64 / 1e6))
}

/// A process's CPU-seconds from procfs: its own user and system time and that of the children it has waited for
/// (`/proc/<pid>/stat` fields 14-17), or None when it does not read.
fn process_cpu_s(pid: u32) -> Option<f64> {
    // fail-open-allow: a process stat that does not read keeps the last read (or None, UNKNOWN), never a 0.
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the command's closing parenthesis start at field 3 (state); utime is field 14.
    let rest: Vec<&str> = text.rsplit_once(") ")?.1.split_whitespace().collect();
    let ticks: Option<u64> = rest.get(11..15)?.iter().map(|t| t.parse::<u64>().ok()).sum();
    Some(round3(ticks? as f64 / PROC_TICKS_PER_S))
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn cgroup_cpu_usec(cgroup: &Path) -> Option<u64> {
    // fail-open-allow: missing or unreadable cgroup cpu.stat means CPU observation is UNKNOWN, never 0.
    let text = fs::read_to_string(cgroup.join("cpu.stat")).ok()?;
    let usec: u64 = text.lines().find_map(|l| l.strip_prefix("usage_usec "))?.trim().parse().ok()?;
    Some(usec)
}

fn pgid_member_pids(pgid: u32, cgroup: Option<&Path>) -> Vec<u32> {
    if let Some(cg) = cgroup {
        // fail-open-allow: a tearing-down cgroup's cgroup.procs may vanish mid-snapshot; fall back to /proc scan.
        if let Ok(text) = fs::read_to_string(cg.join("cgroup.procs")) {
            let mut pids: Vec<u32> = text.split_whitespace().filter_map(|w| w.parse::<u32>().ok()).collect();
            pids.sort_unstable();
            pids.dedup();
            return pids;
        }
    }
    let mut pids = Vec::new();
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
            if pid == pgid { pids.push(pid); continue; }
            // fail-open-allow: /proc/<pid>/stat vanishes when a short-lived process exits mid-scan.
            if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
                if let Some((_, rest)) = stat.rsplit_once(") ") {
                    let mut parts = rest.split_whitespace();
                    let _state = parts.next();
                    let ppid = parts.next().and_then(|s| s.parse::<u32>().ok());
                    let pgrp = parts.next().and_then(|s| s.parse::<u32>().ok());
                    if pgrp == Some(pgid) || ppid == Some(pgid) { pids.push(pid); }
                }
            }
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

fn process_tree_cpu_usec(pgid: u32, cgroup: Option<&Path>) -> Option<u64> {
    if let Some(cg) = cgroup {
        if let Some(usec) = cgroup_cpu_usec(cg) { return Some(usec); }
    }
    let pids = pgid_member_pids(pgid, None);
    let mut total_ticks = 0u64;
    let mut any = false;
    for pid in pids {
        // fail-open-allow: /proc/<pid>/stat may vanish between listing and reading; skip gone processes.
        if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/stat")) {
            if let Some((_, rest)) = text.rsplit_once(") ") {
                let fields: Vec<&str> = rest.split_whitespace().collect();
                if let Some(slice) = fields.get(11..15) {
                    if let Some(sum) = slice.iter().map(|t| t.parse::<u64>().ok()).sum::<Option<u64>>() {
                        total_ticks = total_ticks.saturating_add(sum);
                        any = true;
                    }
                }
            }
        }
    }
    any.then(|| total_ticks.saturating_mul((1_000_000.0 / PROC_TICKS_PER_S) as u64))
}

fn read_expect_min(scratch_dir: &Path) -> Option<u64> {
    // fail-open-allow: $FAB_JOB_SCRATCH/expect is an optional user-written quiet declaration; absent/unreadable means no extension.
    let mut fh = File::open(scratch_dir.join("expect")).ok()?;
    let mut buf = [0u8; 9];
    let n = std::io::Read::read(&mut fh, &mut buf).ok()?;
    let raw = std::str::from_utf8(&buf[..n]).ok()?;
    let word = raw.lines().next().unwrap_or("").trim();
    if word.is_empty() || word.len() > 8 || !word.bytes().all(|b| b.is_ascii_digit()) { return None; }
    word.parse::<u64>().ok().filter(|&m| m >= 1)
}

fn proc_text_lossy(pid: u32, name: &str) -> Option<String> {
    // fail-open-allow: /proc/<pid>/* (especially stack) may be EACCES/ENOENT during process snapshot; snapshot records 'gone'/'unreadable'.
    let raw = fs::read(format!("/proc/{pid}/{name}")).ok()?;
    Some(String::from_utf8_lossy(&raw[..raw.len().min(65_536)]).into_owned())
}

fn proc_argv(pid: u32) -> String {
    proc_text_lossy(pid, "cmdline")
        .map(|s| s.trim_end_matches('\0').split('\0').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "?".to_owned())
}

fn collect_lock_files(roots: &[PathBuf], cap: usize) -> HashMap<(u64, u64, u64), String> {
    use std::os::unix::fs::MetadataExt;
    let mut found = HashMap::new();
    let mut level: Vec<PathBuf> = roots.iter().filter(|r| r.is_dir()).cloned().collect();
    while !level.is_empty() && found.len() < cap {
        let mut deeper = Vec::new();
        for top in level {
            let Ok(entries) = fs::read_dir(&top) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else { continue };
                if meta.is_dir() { deeper.push(path); } else {
                    let dev = meta.dev();
                    let maj = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
                    let min = (dev & 0xff) | ((dev >> 12) & !0xff);
                    found.entry((maj, min, meta.ino())).or_insert_with(|| path.to_string_lossy().into_owned());
                }
                if found.len() >= cap { break; }
            }
        }
        level = deeper;
    }
    found
}

/// Gen3 `fabd/nodejob.py:process_snapshot` (957-1008): read pid/ppid/state/wchan/argv/stack
/// and `/proc/locks` entries under `roots` BEFORE signalling a silent job.
pub fn capture_process_snapshot(pids: &[u32], roots: &[PathBuf], cap: usize, why: &str) -> Vec<u8> {
    let mut sorted: Vec<u32> = pids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut lines = vec![format!("fab-node: process snapshot of {} processes{}, {}ms", sorted.len(), why, now_ms())];
    for pid in &sorted {
        let Some(stat) = proc_text_lossy(*pid, "stat") else {
            lines.push(format!("pid {pid}: gone"));
            continue;
        };
        let rest: Vec<&str> = stat.rsplit_once(')').map(|(_, r)| r).unwrap_or("").split_whitespace().collect();
        let state = rest.first().copied().unwrap_or("?");
        let ppid = rest.get(1).copied().unwrap_or("?");
        let wchan = proc_text_lossy(*pid, "wchan").map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).unwrap_or_else(|| "-".to_owned());
        lines.push(format!("pid {pid} ppid {ppid} state {state} wchan {wchan} argv {}", proc_argv(*pid)));
        let stack = match proc_text_lossy(*pid, "stack") {
            None => "unreadable".to_owned(),
            Some(s) => {
                let joined = s.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" | ");
                if joined.is_empty() { "empty".to_owned() } else { joined }
            }
        };
        lines.push(format!("  stack: {stack}"));
    }
    let files = collect_lock_files(roots, 20_000);
    let mut held = Vec::new();
    // fail-open-allow: /proc/locks is best-effort diagnostic context in silence snapshot; cancel must never block on it.
    if let Ok(table) = fs::read_to_string("/proc/locks") {
        for line in table.lines() {
            let mut words: Vec<&str> = line.split_whitespace().collect();
            let waiting = words.get(1) == Some(&"->");
            if waiting { words.remove(1); }
            if words.len() < 6 { continue; }
            let Ok(pid) = words[4].parse::<i64>() else { continue };
            let mut dev_ino = words[5].split(':');
            let (Some(mj), Some(mn), Some(ino)) = (dev_ino.next(), dev_ino.next(), dev_ino.next()) else { continue };
            let (Ok(maj), Ok(min), Ok(inode)) = (u64::from_str_radix(mj, 16), u64::from_str_radix(mn, 16), ino.parse::<u64>()) else { continue };
            let Some(path) = files.get(&(maj, min, inode)) else { continue };
            let in_job = u32::try_from(pid).ok().is_some_and(|p| sorted.contains(&p));
            let argv = u32::try_from(pid).ok().map(proc_argv).unwrap_or_else(|| "?".to_owned());
            held.push(format!("  {} {} {} by pid {}{} ({}) on {}", words[1], words[3], if waiting { "WAITED FOR" } else { "HELD" }, pid, if in_job { "" } else { ", not this job's" }, argv, path));
        }
    }
    let root_names = roots.iter().map(|r| r.to_string_lossy().into_owned()).collect::<Vec<_>>().join(", ");
    lines.push(format!("locks on files under {}: {}", if root_names.is_empty() { "-" } else { &root_names }, if held.is_empty() { "none".to_owned() } else { held.len().to_string() }));
    lines.extend(held);
    let mut raw = format!("{}\n", lines.join("\n")).into_bytes();
    if raw.len() <= cap { return raw; }
    let mark = b"\n[fab-node: snapshot cut at job.silent_snapshot_bytes]\n";
    let keep = cap.saturating_sub(mark.len());
    raw.truncate(keep);
    raw.extend_from_slice(mark);
    raw
}

pub fn silence_limit_s(base_s: u64, declared_max_s: u64, expect_min: Option<u64>) -> u64 {
    if base_s == 0 { return 0; }
    match expect_min.filter(|&m| m > 0) {
        Some(m) if declared_max_s > 0 => base_s.max(m.saturating_mul(60).min(declared_max_s)),
        _ => base_s,
    }
}

pub fn silent_reason_text(base_s: u64, declared_max_s: u64, expect_min: Option<u64>) -> String {
    let limit = silence_limit_s(base_s, declared_max_s, expect_min);
    let suffix = match expect_min.filter(|&m| m > 0 && base_s > 0) {
        Some(m) => format!(" (it declared {m} min)"),
        None => String::new(),
    };
    format!("{}: no output and no CPU for {limit}s{suffix}; its log's last line is in the job's log", crate::SILENT_REASON_PREFIX)
}

struct CoreReservation {
    pool: Arc<Mutex<BTreeSet<u32>>>,
    cores: Vec<u32>,
}

impl CoreReservation {
    /// Reserve `count` disjoint CPUs strictly from `effective_cpus`. Refuses cleanly with zero
    /// partial reservation if fewer than `count` effective CPUs are free.
    fn acquire(pool: Arc<Mutex<BTreeSet<u32>>>, effective_cpus: &[u32], count: u32) -> Result<Self, FabError> {
        let need = count.max(1) as usize;
        let mut guard = pool.lock().map_err(|_| FabError::internal("core reservation lock poisoned"))?;
        static NEXT_CPU_CURSOR: AtomicUsize = AtomicUsize::new(0);
        let len = effective_cpus.len();
        let start = if len == 0 { 0 } else { (std::process::id() as usize).wrapping_add(NEXT_CPU_CURSOR.fetch_add(need, Ordering::Relaxed)) % len };
        let chosen: Vec<u32> = effective_cpus.iter().cycle().skip(start).take(len).copied().filter(|c| !guard.contains(c)).take(need).collect();
        if chosen.len() < need {
            return Err(FabError::new(ErrorCode::QueueBlocked, format!("insufficient effective CPUs for reservation: need {need}, free {} of {len}", chosen.len())));
        }
        guard.extend(&chosen);
        Ok(Self { pool: Arc::clone(&pool), cores: chosen })
    }

    fn csv(&self) -> String {
        self.cores.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
    }
}

impl Drop for CoreReservation {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.pool.lock() {
            for cid in &self.cores {
                guard.remove(cid);
            }
        }
    }
}

fn own_pgid() -> u32 {
    let pid = std::process::id();
    fleetd_infra::fs::read_regular(&PathBuf::from(format!("/proc/{pid}/stat"))).ok()
        .and_then(|b| String::from_utf8_lossy(&b).rsplit_once(") ").and_then(|(_, r)| r.split_whitespace().nth(2)).and_then(|v| v.parse().ok()))
        .unwrap_or(pid)
}

pub struct LocalProcessExecutor {
    walls: std::sync::OnceLock<WallLookup>,
    results_dir: PathBuf,
    timeout_secs: u64,
    poll: Duration,
    env_allowlist: Vec<String>,
    local_cpu_weight: u32,
    local_cgroup_root: Option<PathBuf>,
    local_host_only: Option<String>,
    artifact_error_exit: i32,
    reserved_cores: Arc<Mutex<BTreeSet<u32>>>,
    active: Arc<Mutex<HashMap<String, RunningChild>>>,
    /// The attempts in their launch window (`expect_launch` until `execute` spawns, or `settled`), each with whether a
    /// cancel came in it: `execute` takes its attempt out and, cancelled, starts nothing. A cancel for an attempt not here
    /// (already ended, or never launched on this executor) keeps nothing, so the map holds only attempts in flight.
    launching: Arc<Mutex<BTreeMap<String, bool>>>,
}

impl LocalProcessExecutor {
    pub fn new(results_dir: PathBuf, timeout_secs: u64) -> Self {
        Self {
            results_dir,
            walls: Default::default(),
            timeout_secs,
            poll: Duration::from_millis(crate::DEFAULT_EXECUTOR_POLL_MS),
            env_allowlist: crate::DEFAULT_CHILD_ENV_ALLOWLIST
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            local_cpu_weight: crate::DEFAULT_LOCAL_CPU_WEIGHT,
            local_cgroup_root: None,
            local_host_only: None,
            artifact_error_exit: crate::DEFAULT_ARTIFACT_ERROR_EXIT,
            reserved_cores: Arc::new(Mutex::new(BTreeSet::new())),
            active: Arc::new(Mutex::new(HashMap::new())),
            launching: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// How many attempts this executor holds in their launch window (bounded by the attempts in flight).
    pub fn launching_len(&self) -> usize {
        self.launching.lock().map(|l| l.len()).unwrap_or(0)
    }

    /// The step between looks at a running attempt (`FabConfig::executor_poll_ms`).
    pub fn with_poll(mut self, poll: Duration) -> Self {
        self.poll = poll;
        self
    }

    /// Override the daemon environment variable allowlist forwarded into child processes
    /// (`FabConfig::child_env_allowlist`).
    pub fn with_env_allowlist(mut self, allowlist: Vec<String>) -> Self {
        self.env_allowlist = allowlist;
        self
    }

    /// Equal-user CPU weight applied to local jobs (`FabConfig::local_cpu_weight`).
    pub fn with_local_cpu_weight(mut self, weight: u32) -> Self {
        if weight > 0 {
            self.local_cpu_weight = weight;
        }
        self
    }

    /// Optional delegated cgroup v2 root where per-job `cpu.weight`, `cpuset.cpus`, and
    /// `cgroup.procs` are written (fail-closed on any controller write or attach error).
    pub fn with_local_cgroup_root(mut self, root: Option<PathBuf>) -> Self {
        self.local_cgroup_root = root;
        self
    }

    /// Restrict `LocalProcessExecutor` to serve only `host` (plus nodes explicitly marked `executor: "local"`).
    pub fn with_local_host_only(mut self, host: Option<String>) -> Self {
        self.local_host_only = host;
        self
    }

    /// Exit code assigned when a zero-exit payload fails required artifact collection (`artifact.error_exit`).
    pub fn with_artifact_error_exit(mut self, code: i32) -> Self {
        if (1..=254).contains(&code) {
            self.artifact_error_exit = code;
        }
        self
    }

    fn effective_cpu_set(&self) -> Result<Vec<u32>, FabError> {
        if let Some(cg_root) = &self.local_cgroup_root {
            let eff_path = cg_root.join("cpuset.cpus.effective");
            match fleetd_infra::fs::read_regular(&eff_path) {
                Ok(bytes) => {
                    let raw = String::from_utf8(bytes).map_err(|e| {
                        FabError::internal(format!("read {}: {e}", eff_path.display()))
                    })?;
                    return fleetd_infra::isolation::parse_cpu_list(&raw).map_err(|msg| {
                        FabError::internal(format!("parse {}: {msg}", eff_path.display()))
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(FabError::internal(format!("read {}: {e}", eff_path.display())));
                }
            }
        }
        fleetd_infra::isolation::effective_cpus()
            .map_err(|e| FabError::internal(format!("read effective CPUs: {e}")))
    }

    /// -> the job cgroup's CPU-seconds (`cpu.stat` usage_usec, read once every process in it is gone and before it is
    /// removed), or None with no cgroup or none read.
    fn terminate_and_drain_group(&self, pgid: u32, job_cgroup: Option<&PathBuf>) -> Option<f64> {
        if let Some(cg) = job_cgroup {
            let kill_file = cg.join("cgroup.kill");
            if kill_file.exists() {
                let _ = fs::write(&kill_file, "1\n");
            }
        }
        let _ = fleetd_infra::isolation::kill_process_group(pgid);
        let deadline = Instant::now() + Duration::from_secs(5);
        while fleetd_infra::isolation::process_group_alive(pgid) && Instant::now() < deadline {
            let _ = fleetd_infra::isolation::kill_process_group(pgid);
            thread::sleep(self.poll);
        }
        let cpu = job_cgroup.and_then(|cg| cgroup_cpu_s(cg));
        if let Some(cg) = job_cgroup {
            let _ = fs::remove_dir(cg);
        }
        cpu
    }

    fn prepare_with_git(&self, req: &ExecutionRequest, git_exe: &str) -> Result<(), FabError> {
        if req.workdir.is_some() {
            return Ok(());
        }
        let Some(ref tip) = req.tip else {
            return Ok(());
        };
        if tip.is_empty() || tip.starts_with('-') || tip.contains('\0') {
            return Err(FabError::bad_request(format!("invalid source tip '{tip}'")));
        }
        let job_dir = self.results_dir.join(&req.job_id);
        let bare = req.source_bare_dir.as_ref().ok_or_else(|| {
            FabError::not_found(format!("source bare repository missing for requested tip '{tip}'"))
        })?;
        if !bare.join("HEAD").exists() {
            return Err(FabError::not_found(format!(
                "source bare repository '{}' is absent for requested tip '{tip}'",
                bare.display()
            )));
        }
        let wt_dir = job_dir.join("wt");
        if wt_dir.exists() {
            fs::remove_dir_all(&wt_dir)?;
        }
        fs::create_dir_all(&wt_dir)?;
        fs::create_dir_all(job_dir.join("scratch"))?;
        let git_timeout = Duration::from_secs(
            req.timeout_secs.unwrap_or(self.timeout_secs).clamp(1, 300),
        );
        const PREPARE_GIT_MAX_BYTES: usize = 16 << 20;
        let run_git = |label: &str, mut cmd: Command| -> Result<(), FabError> {
            for var in [
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_INDEX_FILE",
                "GIT_COMMON_DIR",
                "GIT_OBJECT_DIRECTORY",
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            ] {
                cmd.env_remove(var);
            }
            cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_TERMINAL_PROMPT", "0");
            let res = fleetd_infra::child::capped(&mut cmd, None, git_timeout, PREPARE_GIT_MAX_BYTES)?;
            if !res.finished() {
                return Err(FabError::internal(format!(
                    "git {label} {tip} timed out after {}s",
                    git_timeout.as_secs()
                )));
            }
            if !res.ok() {
                return Err(FabError::internal(format!(
                    "git {label} {tip} failed: {}",
                    res.err_text().trim()
                )));
            }
            Ok(())
        };
        let mut init_cmd = Command::new(git_exe);
        init_cmd.args(["init", "-q", "--template="]).arg(&wt_dir);
        run_git("init", init_cmd)?;
        let objects = fs::canonicalize(bare)
            .unwrap_or_else(|_| bare.to_path_buf())
            .join("objects");
        let info_dir = wt_dir.join(".git").join("objects").join("info");
        fs::create_dir_all(&info_dir)?;
        fs::write(info_dir.join("alternates"), format!("{}\n", objects.display()))?;
        let mut checkout_cmd = Command::new(git_exe);
        checkout_cmd
            .arg("-C")
            .arg(&wt_dir)
            .args(["checkout", "-q", "--detach", tip]);
        run_git("checkout", checkout_cmd)?;
        Ok(())
    }
}

impl Executor for LocalProcessExecutor {
    fn bind_wall_lookup(&self, lookup: WallLookup) { let _ = self.walls.set(lookup); }

    fn handles_node(&self, node: &NodeRecord) -> bool {
        if let Some(driver) = node.executor.as_deref() {
            if driver != "local" && driver != "local-process" {
                return false;
            }
        }
        if let Some(ref local_host) = self.local_host_only {
            if node.host != *local_host
                && !matches!(node.executor.as_deref(), Some("local" | "local-process"))
            {
                return false;
            }
        }
        true
    }
    /// The tip's checkout into the job's own work tree (`<results>/<job>/wt`), before the command can start: the pause
    /// point between dispatch and launch (DECISIONS 12-04, design call B), so a cancel or a drain while it runs finds no
    /// launch to make.
    fn prepare(&self, req: &ExecutionRequest) -> Result<(), FabError> {
        self.prepare_with_git(req, "git")
    }

    fn execute(&self, req: &ExecutionRequest) -> Result<ExecutionOutput, FabError> {
        if req.command.is_empty() {
            return Err(FabError::bad_request("job command cannot be empty"));
        }
        let job_dir = self.results_dir.join(&req.job_id);
        fs::create_dir_all(&job_dir)?;
        let log_path = job_dir.join(format!("{}.log", req.attempt_id));
        let log_file = File::create(&log_path)?;
        let err_file = log_file.try_clone()?;

        // `prepare` checked the tip out into the job's work tree; ensure scratch exists for FAB_JOB_SCRATCH (`expect`).
        let scratch_dir = job_dir.join("scratch");
        let _ = fs::create_dir_all(&scratch_dir);
        let effective_workdir = match (&req.workdir, &req.tip) {
            (Some(dir), _) => Some(PathBuf::from(dir)),
            (None, Some(_)) => Some(job_dir.join("wt")),
            (None, None) => None,
        };

        let mut cmd = Command::new(&req.command[0]);
        cmd.env_clear();
        for key in &self.env_allowlist {
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }
        if req.command.len() > 1 {
            cmd.args(&req.command[1..]);
        }
        if let Some(dir) = &effective_workdir {
            cmd.current_dir(dir);
        }
        let art_err_exit = req
            .env
            .get(node_runner::INTERNAL_ARTIFACT_ERROR_EXIT_ENV)
            .and_then(|raw| raw.parse::<i32>().ok())
            .filter(|code| (1..=254).contains(code))
            .unwrap_or(self.artifact_error_exit);
        for (k, v) in &req.env {
            if k.as_str() != node_runner::INTERNAL_SECRETS_ENV
                && k.as_str() != node_runner::INTERNAL_ARTIFACT_ERROR_EXIT_ENV
            {
                cmd.env(k, v);
            }
        }
        let effective_cpus = self.effective_cpu_set()?;
        let core_guard =
            CoreReservation::acquire(Arc::clone(&self.reserved_cores), &effective_cpus, req.cores)?;
        let reserved_csv = core_guard.csv();
        let cores_str = req.cores.max(1).to_string();
        let weight_str = self.local_cpu_weight.to_string();

        let mut cgroup_procs: Option<File> = None;
        let job_cgroup = if let Some(cg_root) = &self.local_cgroup_root {
            // A root that is not on a mounted cgroup v2 filesystem fails closed: writes into a plain directory
            // would "succeed" and the job would run unconfined while its record says it is confined.
            if !fleetd_infra::isolation::is_cgroup2_dir(cg_root).unwrap_or(false) {
                return Err(FabError::internal(format!(
                    "local_cgroup_root {} is not on a mounted cgroup v2 filesystem",
                    cg_root.display()
                )));
            }
            let job_cg = cg_root.join(&req.attempt_id);
            fs::create_dir(&job_cg).map_err(|e| {
                FabError::internal(format!(
                    "isolation cgroup mkdir {} failed: {e}",
                    job_cg.display()
                ))
            })?;
            fs::write(job_cg.join("cpu.weight"), format!("{weight_str}\n")).map_err(|e| {
                let _ = fs::remove_dir(&job_cg);
                FabError::internal(format!(
                    "isolation cgroup cpu.weight write failed in {}: {e}",
                    job_cg.display()
                ))
            })?;
            fs::write(job_cg.join("cpuset.cpus"), format!("{reserved_csv}\n")).map_err(|e| {
                let _ = fs::remove_dir(&job_cg);
                FabError::internal(format!(
                    "isolation cgroup cpuset.cpus write failed in {}: {e}",
                    job_cg.display()
                ))
            })?;
            // Opened here, written by the child itself before exec (fleetd_infra::isolation), so nothing the
            // job forks can start outside the cgroup the way a post-spawn pid write lets it.
            cgroup_procs = Some(
                fleetd_infra::fs::open_no_follow(&job_cg.join("cgroup.procs"), fs::OpenOptions::new().write(true), false)
                    .map_err(|e| {
                        let _ = fs::remove_dir(&job_cg);
                        FabError::internal(format!(
                            "isolation cgroup.procs open failed in {}: {e}",
                            job_cg.display()
                        ))
                    })?,
            );
            Some(job_cg)
        } else {
            None
        };

        cmd.env("FAB_JOB_ID", &req.job_id);
        cmd.env("FAB_ATTEMPT_ID", &req.attempt_id);
        cmd.env("FAB_CORES", &cores_str);
        cmd.env("FAB_RESERVED_CORES", &reserved_csv);
        cmd.env("FAB_CPU_WEIGHT", &weight_str);
        cmd.env("OMP_NUM_THREADS", &cores_str);
        cmd.env("RAYON_NUM_THREADS", &cores_str);
        cmd.env("GOMAXPROCS", &cores_str);
        cmd.env("FABD_JOB_DIR", &job_dir);
        if scratch_dir.exists() {
            cmd.env("FAB_JOB_SCRATCH", &scratch_dir);
        }
        if !req.memory_props.is_empty() {
            cmd.env("FAB_MEMORY_PROPS", req.memory_props.join(","));
        }
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::from(log_file));
        cmd.stderr(Stdio::from(err_file));

        fleetd_infra::isolation::configure_child_isolation(&mut cmd, &core_guard.cores, cgroup_procs)
            .map_err(|e| {
                if let Some(ref cg) = job_cgroup {
                    let _ = fs::remove_dir(cg);
                }
                FabError::internal(format!("configure child isolation failed: {e}"))
            })?;

        // Spawn and register under the executor's lock, the one `cancel_attempt` takes: a cancel that came after the
        // engine registered this launch and before the spawn left its attempt in `unspawned_cancels`, and the command
        // never starts; one that comes later finds the child registered and kills it.
        let pgid = {
            let mut guard = self
                .active
                .lock()
                .map_err(|_| FabError::internal("executor lock poisoned"))?;
            let cancelled_first = self
                .launching
                .lock()
                .map_err(|_| FabError::internal("executor lock poisoned"))?
                .remove(&req.attempt_id)
                .unwrap_or(false);
            if cancelled_first {
                if let Some(ref cg) = job_cgroup {
                    let _ = fs::remove_dir(cg);
                }
                return Ok(ExecutionOutput {
                    exit_code: -1,
                    log_path: log_path.to_string_lossy().into_owned(),
                    cancelled: true,
                    overrun: false,
                    reserved_cpus: Vec::new(),
                    cpu_s: None,
                });
            }
            let child = cmd.spawn().map_err(|e| {
                if let Some(ref cg) = job_cgroup {
                    let _ = fs::remove_dir(cg);
                }
                FabError::internal(format!("failed to spawn '{}': {e}", req.command[0]))
            })?;
            let pgid = child.id();
            guard.insert(
                req.attempt_id.clone(),
                RunningChild {
                    child,
                    pgid,
                    job_cgroup: job_cgroup.clone(),
                    log_path: log_path.clone(),
                    job_dir: job_dir.clone(),
                    scratch_dir: scratch_dir.clone(),
                    cancelled: false,
                    cores: req.cores,
                },
            );
            pgid
        };

        let mut wall_expired = req.wall_expired(self.walls.get(), self.timeout_secs);
        let mut exit_code = -1;
        let mut cancelled = false;
        let mut overrun = false;
        // The command's own CPU, read each look before the look that reaps it: an exited child is a zombie until then, so
        // the last read holds its final times and those of the children it waited for.
        let mut process_cpu = None;

        loop {
            if let Some(read) = process_cpu_s(pgid) {
                process_cpu = Some(read);
            }
            let expired = wall_expired();
            let poll_res = {
                let mut guard = self
                    .active
                    .lock()
                    .map_err(|_| FabError::internal("executor lock poisoned"))?;
                let Some(entry) = guard.get_mut(&req.attempt_id) else {
                    break;
                };
                if entry.cancelled {
                    cancelled = true;
                }
                match entry.child.try_wait()? {
                    Some(status) => {
                        exit_code = status.code().unwrap_or(-1);
                        guard.remove(&req.attempt_id);
                        Some(())
                    }
                    None => {
                        if expired {
                            let _ = fleetd_infra::isolation::kill_process_group(entry.pgid);
                            let _ = entry.child.kill();
                            let _ = entry.child.wait();
                            overrun = true;
                            guard.remove(&req.attempt_id);
                            Some(())
                        } else {
                            None
                        }
                    }
                }
            };
            if poll_res.is_some() {
                break;
            }
            thread::sleep(self.poll);
        }

        // Wait for EVERY descendant in the job's process group / cgroup to exit BEFORE
        // releasing `core_guard` (`CoreReservation`) and returning control to the engine.
        let cgroup_cpu = self.terminate_and_drain_group(pgid, job_cgroup.as_ref());

        if overrun {
            if let Ok(mut f) = fleetd_infra::fs::open_no_follow(&log_path, fs::OpenOptions::new().append(true), false) {
                let _ = writeln!(f, "\n[fab] attempt {} exceeded timeout", req.attempt_id);
            }
        }
        if !req.artifacts.is_empty() {
            if let Some(data_dir) = self.results_dir.parent() {
                let art_dir = data_dir.join("artifacts").join(&req.job_id);
                let art_cap = usize::try_from(crate::FabConfig::default().pack_max_bytes)
                    .unwrap_or(crate::DEFAULT_MAX_RAW_STREAM_BYTES)
                    .max(crate::DEFAULT_MAX_RAW_STREAM_BYTES);
                let art_failed = collect_local_artifacts(req, effective_workdir.as_deref(), &art_dir, art_cap)
                    .unwrap_or(true);
                if art_failed && exit_code == 0 {
                    exit_code = art_err_exit;
                }
            }
        }
        let _ = crate::land_bridge::finish_audits_into_log(&job_dir, &log_path);

        let reserved_cpus = core_guard.cores.clone();
        Ok(ExecutionOutput {
            exit_code,
            log_path: log_path.to_string_lossy().into_owned(),
            cancelled,
            overrun,
            reserved_cpus,
            cpu_s: cgroup_cpu.or(process_cpu),
        })
    }

    fn cancel_attempt(&self, attempt_id: &str) -> Result<bool, FabError> {
        let mut guard = self
            .active
            .lock()
            .map_err(|_| FabError::internal("executor lock poisoned"))?;
        if let Some(entry) = guard.get_mut(attempt_id) {
            entry.cancelled = true;
            if let Some(ref cg) = entry.job_cgroup {
                let kill_file = cg.join("cgroup.kill");
                if kill_file.exists() {
                    let _ = fs::write(&kill_file, "1\n");
                }
            }
            let _ = fleetd_infra::isolation::kill_process_group(entry.pgid);
            let _ = entry.child.kill();
            return Ok(true);
        }
        // Not spawned: in its launch window (the engine registered the launch and `execute` has not reached its spawn), the
        // spawn still to come reads the mark and starts nothing; ended, or never launched here, there is nothing to kill
        // and nothing is kept.
        if let Some(cancelled) = self
            .launching
            .lock()
            .map_err(|_| FabError::internal("executor lock poisoned"))?
            .get_mut(attempt_id)
        {
            *cancelled = true;
        }
        Ok(false)
    }

    fn cancel_persisted_attempt(&self, host: &str, key: &str, executor_hint: Option<&str>) -> Result<bool, FabError> {
        let hint = executor_hint.filter(|s| !s.is_empty());
        if let Some(ex) = hint {
            if !matches!(ex, "local" | "local-process") {
                return Err(FabError::new(ErrorCode::Unavailable, format!("local executor cannot reach remote executor '{ex}' on host '{host}'")));
            }
        }
        let (exec_id, key_seg) = (crate::path_segment(hint.unwrap_or("local"))?, crate::path_segment(key)?);
        let Some(data_dir) = self.results_dir.parent() else { return Ok(false); };
        let dir = data_dir.join("exec").join(exec_id).join(key_seg);
        if dir.join("exit").exists() { return Ok(false); }
        let pgid_path = dir.join("pgid");
        let raw = match fleetd_infra::fs::read_regular(&pgid_path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(FabError::internal(format!("read {}: {e}", pgid_path.display()))),
        };
        let Ok(pgid) = String::from_utf8_lossy(&raw).trim().parse::<u32>() else { return Ok(false); };
        if pgid <= 1 || pgid == own_pgid() || pgid == std::process::id() || !fleetd_infra::isolation::process_group_alive(pgid) {
            return Ok(false);
        }
        let _ = Command::new("kill").args(["-TERM", &format!("-{pgid}")]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
        let deadline = Instant::now() + Duration::from_millis(500);
        while fleetd_infra::isolation::process_group_alive(pgid) && Instant::now() < deadline { thread::sleep(Duration::from_millis(25)); }
        if fleetd_infra::isolation::process_group_alive(pgid) { let _ = fleetd_infra::isolation::kill_process_group(pgid); }
        Ok(true)
    }

    fn expect_launch(&self, attempt_id: &str) {
        if let Ok(mut launching) = self.launching.lock() {
            launching.insert(attempt_id.to_owned(), false);
        }
    }

    fn settled(&self, attempt_id: &str) {
        if let Ok(mut launching) = self.launching.lock() {
            launching.remove(attempt_id);
        }
    }

    fn is_attempt_alive(&self, attempt_id: &str) -> Option<bool> {
        if self.launching.lock().ok().is_some_and(|l| l.contains_key(attempt_id)) {
            return Some(true);
        }
        let guard = self.active.lock().ok()?;
        match guard.get(attempt_id) {
            Some(rc) => Some(fleetd_infra::isolation::process_group_alive(rc.pgid)),
            None => Some(false),
        }
    }

    fn observe_attempt(&self, attempt_id: &str) -> AttemptSight {
        // The launch window first: `execute` leaves it under the `active` lock it inserts under, so an attempt not in it
        // is in `active` by the time that lock is ours, or ended.
        if self.launching.lock().is_ok_and(|l| l.contains_key(attempt_id)) {
            return AttemptSight::Launching;
        }
        let Some((pgid, cg, log_path, scratch_dir)) = self.active.lock().ok().and_then(|guard| {
            guard.get(attempt_id).map(|rc| (rc.pgid, rc.job_cgroup.clone(), rc.log_path.clone(), rc.scratch_dir.clone()))
        }) else { return AttemptSight::Unread };
        let log_bytes = fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
        let Some(cpu_usec) = process_tree_cpu_usec(pgid, cg.as_deref()) else { return AttemptSight::Unread };
        let expect_min = read_expect_min(&scratch_dir);
        let unmetered = if scratch_dir.join(crate::node_runner::DOCKER_WITNESS).exists() { vec!["docker".to_owned()] } else { Vec::new() };
        AttemptSight::Seen(AttemptObservation { log_bytes, cpu_usec, expect_min, waiting_on: None, unmetered, disk: None, write_io: None })
    }

    fn capture_attempt_snapshot(&self, attempt_id: &str, cap: usize, why: &str) -> Option<Vec<u8>> {
        let (pgid, cg, job_dir) = {
            let guard = self.active.lock().ok()?;
            let rc = guard.get(attempt_id)?;
            (rc.pgid, rc.job_cgroup.clone(), rc.job_dir.clone())
        };
        let pids = pgid_member_pids(pgid, cg.as_deref());
        Some(capture_process_snapshot(&pids, &[job_dir], cap, why))
    }

    fn resize_attempt(&self, attempt_id: &str, new_cores: u32) -> Result<u32, FabError> {
        let mut guard = self
            .active
            .lock()
            .map_err(|_| FabError::internal("executor lock poisoned"))?;
        if let Some(entry) = guard.get_mut(attempt_id) {
            entry.cores = new_cores;
            return Ok(new_cores);
        }
        Ok(new_cores)
    }
}

fn rel_path_escapes(rel: &str) -> bool {
    let mut depth: i32 = 0;
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            _ => depth += 1,
        }
    }
    false
}

fn copy_local_artifact_entry(
    real_root: &Path,
    src: &Path,
    dst: &Path,
    rel_under_tree: &str,
    files: &mut BTreeMap<String, String>,
    total_bytes: &mut usize,
    max_bytes: usize,
) -> Result<(), String> {
    let meta = fs::symlink_metadata(src).map_err(|e| format!("stat failed: {e}"))?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src).map_err(|e| format!("readlink failed: {e}"))?;
        if target.is_absolute() {
            return Err("symlink leaves its root".to_owned());
        }
        let resolved = fs::canonicalize(src).map_err(|e| format!("symlink resolve failed: {e}"))?;
        if !resolved.starts_with(real_root) {
            return Err("symlink leaves its root".to_owned());
        }
        let parent_rel = rel_under_tree.rsplit_once('/').map_or("", |(p, _)| p);
        let joined = if parent_rel.is_empty() {
            target.to_string_lossy().into_owned()
        } else {
            format!("{parent_rel}/{}", target.to_string_lossy())
        };
        if rel_path_escapes(&joined) {
            return Err("symlink leaves artifact tree".to_owned());
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir failed: {e}"))?;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, dst).map_err(|e| format!("symlink failed: {e}"))?;
        return Ok(());
    }
    if meta.file_type().is_dir() {
        fs::create_dir_all(dst).map_err(|e| format!("mkdir failed: {e}"))?;
        let mut entries: Vec<_> = fs::read_dir(src)
            .map_err(|e| format!("readdir failed: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("readdir entry failed: {e}"))?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let child_rel = format!("{rel_under_tree}/{name}");
            copy_local_artifact_entry(
                real_root,
                &entry.path(),
                &dst.join(&name),
                &child_rel,
                files,
                total_bytes,
                max_bytes,
            )?;
        }
        return Ok(());
    }
    if !meta.file_type().is_file() {
        return Err("not a regular file or directory".to_owned());
    }
    let bytes = fleetd_infra::fs::read_regular(src).map_err(|e| format!("read failed: {e}"))?;
    let next_total = total_bytes.saturating_add(bytes.len());
    if next_total > max_bytes {
        return Err("artifact exceeds size cap".to_owned());
    }
    *total_bytes = next_total;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir failed: {e}"))?;
    }
    fs::write(dst, &bytes).map_err(|e| format!("write failed: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = (meta.permissions().mode() & 0o777) | 0o600;
        let _ = fs::set_permissions(dst, fs::Permissions::from_mode(mode));
    }
    files.insert(rel_under_tree.to_owned(), sha256_hex(&bytes));
    Ok(())
}

fn collect_local_artifacts(
    req: &ExecutionRequest,
    effective_workdir: Option<&Path>,
    art_dir: &Path,
    max_bytes: usize,
) -> Result<bool, FabError> {
    fs::create_dir_all(art_dir)?;
    let tree_dir = art_dir.join("tree");
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    let mut failed: BTreeMap<String, String> = BTreeMap::new();
    let has_secrets = req.env.get(node_runner::INTERNAL_SECRETS_ENV).map(String::as_str) == Some("1");
    if has_secrets {
        failed.insert("artifact_export".to_owned(), "artifact_export_secret_scan_refused".to_owned());
    } else {
        let base_wdir = match effective_workdir {
            Some(p) => p.to_path_buf(),
            None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        };
        let mut total_bytes: usize = 0;
        for selector in &req.artifacts {
            if let Err(err) = validate_artifact_selectors(std::slice::from_ref(selector)) {
                failed.insert(selector.clone(), err.message);
                continue;
            }
            let (root, rest): (PathBuf, &str) = if let Some(r) = selector.strip_prefix("target/") {
                if let Some(ct) = req.env.get("CARGO_TARGET_DIR").filter(|s| !s.is_empty()) {
                    (PathBuf::from(ct), r)
                } else {
                    (base_wdir.clone(), selector.as_str())
                }
            } else if let Some(r) = selector.strip_prefix("worktree/") {
                (base_wdir.clone(), r)
            } else {
                (base_wdir.clone(), selector.as_str())
            };
            let Ok(real_root) = fs::canonicalize(&root) else {
                failed.insert(selector.clone(), "FileNotFoundError: artifact root missing".to_owned());
                continue;
            };
            let candidate = root.join(rest);
            let Ok(real_src) = fs::canonicalize(&candidate) else {
                failed.insert(selector.clone(), "FileNotFoundError: not found".to_owned());
                continue;
            };
            if !real_src.starts_with(&real_root) {
                failed.insert(selector.clone(), format!("ValueError: {selector} leaves its root"));
                continue;
            }
            let dst = tree_dir.join(selector);
            if let Err(why) = copy_local_artifact_entry(
                &real_root,
                &real_src,
                &dst,
                selector,
                &mut files,
                &mut total_bytes,
                max_bytes,
            ) {
                let _ = fs::remove_dir_all(&dst);
                let _ = fs::remove_file(&dst);
                files.retain(|k, _| k != selector && !k.starts_with(&format!("{selector}/")));
                failed.insert(selector.clone(), why);
            }
        }
    }
    let manifest = json!({
        "v": 1,
        "job_id": req.job_id,
        "attempt_id": req.attempt_id,
        "files": files,
        "failed": failed,
        "build_host_libc": { "status": "unknown" },
    });
    let encoded = serde_json::to_vec(&manifest)?;
    let tmp = art_dir.join(".fabd-artifacts.json.tmp");
    fs::write(&tmp, &encoded)?;
    fs::rename(&tmp, art_dir.join(".fabd-artifacts.json"))?;
    Ok(!failed.is_empty())
}

// ---------------------------------------------------------------------------
// JobEngine
// ---------------------------------------------------------------------------

/// gen3's dispatch wake (fabd/engine.py `dispatch_wake`): rung when capacity may have come free, waited on by the
/// dispatch round between polls.
#[derive(Default)]
struct DispatchWake {
    /// (rung since the last round, stopped)
    state: Mutex<(bool, bool)>,
    cv: Condvar,
}

impl DispatchWake {
    fn ring(&self) {
        if let Ok(mut s) = self.state.lock() {
            s.0 = true;
            self.cv.notify_all();
        }
    }

    fn stop(&self) {
        if let Ok(mut s) = self.state.lock() {
            s.1 = true;
            self.cv.notify_all();
        }
    }

    /// Wait for a ring or `poll`, whichever comes first; false once stopped.
    fn wait(&self, poll: Duration) -> bool {
        let Ok(mut s) = self.state.lock() else {
            return false;
        };
        if !s.0 && !s.1 {
            s = match self.cv.wait_timeout(s, poll) {
                Ok((s, _)) => s,
                Err(_) => return false,
            };
        }
        s.0 = false;
        !s.1
    }
}

type QuietTracker = Arc<Mutex<BTreeMap<String, (u64, u64, u64)>>>;
type PersistedStopTarget = (String, Vec<String>, Option<String>);
type StopPlan = (String, Option<PersistedStopTarget>);
pub type CancelAuthorizer<'a> = &'a dyn Fn(&dyn FabStore, &str, &str) -> Result<(), FabError>;

/// The last marker projection: the directory, the lines by host, and when (ms).
type MarkerProjection = (String, BTreeMap<String, String>, u64);

pub struct JobEngine {
    /// When this engine started: a slot reading before `node.gc_timeout_s` past it never nets (scratch_by_host).
    started_ms: u64,
    config: FabConfig,
    store: Arc<Mutex<Box<dyn FabStore>>>,
    executor: Arc<dyn Executor>,
    wait_wake: (Mutex<bool>, Condvar),
    dispatch_wake: Arc<DispatchWake>,
    watchdog_wake: Arc<DispatchWake>,
    /// Updated under the same store lock as placement, after a successful demand write.
    wants: Mutex<crate::node_lifecycle::WantIndex>,
    /// Per-node failure-isolation quarantine (`host -> unreachable_until_ms`).
    quarantined_nodes: Arc<Mutex<HashMap<String, u64>>>,
    /// Slice A (`node_runner`): live per-job memory claim accounting.
    memory_claims: Arc<Mutex<NodeRunnerClaims>>,
    /// Live hot-disk placement policy toggles (`placement.disk_claims`, `learned_scratch`, `disk_claims_written`).
    disk_policy: Arc<Mutex<compiler_use::DiskClaimPolicy>>,
    /// Slice B (`compiler_use`): per-custody scratch/memory end-use book & classifier catalog.
    scratch_book: Arc<Mutex<ScratchBook>>,
    compiler_catalog: CompilerUseCatalog,
    /// Slice C (`grant_release`): elastic grant-release round state and CPU usage samples.
    grant_tracker: Arc<Mutex<GrantRoundTracker>>,
    grant_states: Arc<Mutex<BTreeMap<String, RunningJobGrantState>>>,
    cpu_samples: Arc<Mutex<BTreeMap<String, Vec<CpuSample>>>>,
    /// Which scopes burst past their grants, as the node runner starts them (fabd's loaded policy).
    cpu_share: node_runner::CpuShare,
    /// Set once by `begin_drain`, before it takes the store lock; read under that lock by each placement of a dispatch
    /// round and by each attempt before it registers its launch (DECISIONS 12-04, duty 3 dispatch design call B; gen3
    /// fabd/engine.py _dispatch_loop:2068 and _launch_guard:2542 read stop_flag before each round and each launch).
    draining: Arc<AtomicBool>,
    /// A rollback's dispatch pause, a lease (`pause_dispatch_lease`): read at the drain fence's two points, each
    /// placement of a round and each launch registration, under the same store lock; lifted by its resume or its deadline.
    dispatch_lease: Arc<Mutex<DispatchLease>>,
    /// Live `placement.job_tmp_min_mb` floor (default 4096 MiB; 0 disables `node_runner::tmp_short`).
    job_tmp_min_mb: AtomicU64,
    /// Gen3 `job.disk_full_requeue` toggle (default true); updated live by `config.set`.
    disk_full_requeue: Arc<AtomicBool>,
    /// Bounded worker pool for attempt execution (`fleetd/jobmeter.py`, gen3 410fb1d9949b).
    attempt_pool: Arc<Pool>,
    /// Start timestamp and per-job active follower counts (`job_id -> (active_waits, last_wait_ms)`).
    started_at_ms: u64,
    followers: Mutex<BTreeMap<String, (usize, Option<u64>)>>,
    /// Silence watchdog tracker: `attempt_id -> (log_bytes, cpu_usec, quiet_since_ms)`.
    job_quiet: QuietTracker,
    silence_clock: Mutex<SilenceClock>,
    /// Duty 3 placement-health sensor state (latch + 15-min duration tracking + schedule clock).
    placement_health: Arc<Mutex<crate::placement_health::PlacementHealthState>>,
    /// The maintenance markers last projected (`node.maint_marker_dir`, the lines by host, when): a round rereads the
    /// disk only on a change or past `node.maint_marker_check_s`.
    maint_markers: Mutex<Option<MarkerProjection>>,
    /// Job id -> what each queued job its nodes' claims refused waits for (`ClaimWait`), set by each dispatch round's
    /// placement and read by the one resize round (`run_grant_release_round`).
    claim_waits: Mutex<BTreeMap<String, ClaimWait>>,
    /// (waiter job id, host) -> each continuing wait's `ClaimWait::reclaim_asks` as the current placement pass began (the
    /// pass rebuilds claim_waits). Admission credits it to an exact ask short by the reading (`reclaimed_for`): an
    /// elastic scope weighs its least (job.weight_by_claim, 8ccaac9aa5), so a shrink toward it moves neither the reading nor
    /// the guaranteed claims, and before this every resize round asked the same shortfall again and never seated the waiter
    /// (12-14 17:58Z, a p0 exact 12 short 2 on one node: 24 shrinks in 4 s, four jobs cut to 1-5 cores). Dropped when the
    /// waiter starts, leaves the queue or is no longer short on that host, or its short there is fresh grant debt.
    wait_credit: Mutex<BTreeMap<(String, String), u32>>,
    unplaced: Arc<Mutex<unplaced::Book>>,
    booking_notice_busy: Arc<AtomicBool>,
    expiry_notices: Arc<Mutex<booking_notice::Attempts>>,
    /// Every placement refusal, bounded (`crate::pass_overs`): read by `status.read` `pass_overs`.
    pass_overs: Mutex<crate::pass_overs::Table>,
    /// Attempts whose attempt thread will still write their end: entered when the thread registers the launch and left
    /// when it commits the attempt's end, both under the store lock (a thread that unwinds leaves it too). A RUNNING job
    /// whose attempt is here is owned, even in the moment its process has exited and its end is not yet written, so the
    /// placement-health `stuck` sensor judges only RUNNING jobs no thread will finish.
    attempts_in_flight: Arc<Mutex<BTreeSet<String>>>,
}

/// Holds one attempt in `JobEngine::attempts_in_flight` for its attempt thread; dropping it (the thread's end, or an
/// unwind) lets the attempt go.
struct InFlight(Arc<Mutex<BTreeSet<String>>>, String);

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Ok(mut set) = self.0.lock() { set.remove(&self.1); }
    }
}

struct FollowerGuard<'a> {
    followers: &'a Mutex<BTreeMap<String, (usize, Option<u64>)>>,
    job_id: String,
    terminal: bool,
}

impl Drop for FollowerGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut map) = self.followers.lock() {
            if let Some(entry) = map.get_mut(&self.job_id) {
                entry.0 = entry.0.saturating_sub(1);
                entry.1 = Some(now_ms());
                if self.terminal && entry.0 == 0 {
                    map.remove(&self.job_id);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct JobTmpAsk { scratch_ask_bytes: u64, unsandboxed: bool, user_manager: bool }

fn tmp_ask_from_extra(extra: &BTreeMap<String, Value>, scratch_ask_bytes: u64) -> JobTmpAsk {
    JobTmpAsk {
        scratch_ask_bytes,
        unsandboxed: requirements::effective_unsandboxed(extra),
        user_manager: requirements::effective_user_manager(extra),
    }
}

impl JobEngine {
    pub fn new(
        config: FabConfig,
        store: Arc<Mutex<Box<dyn FabStore>>>,
        executor: Arc<dyn Executor>,
    ) -> Self {
        let source = Arc::downgrade(&store);
        executor.bind_wall_lookup(Arc::new(move |req| {
            let store = source.upgrade()?;
            let guard = store.lock().ok()?;
            let job = guard.snapshot().jobs.get(&req.job_id)?;
            if job.current_attempt_id.as_deref() != Some(&req.attempt_id) { return None; }
            job.extra.get(WALL_BY_KEY)?.as_u64()
        }));
        let mem_policy = config.memory_policy.clone();
        let boot_lease = DispatchLease::at_boot(&config.data_dir);
        let mut dp = config.disk_policy.clone();
        dp.disk_claims = config.disk_claims;
        dp.learned_scratch = config.learned_scratch;
        let mut book_policy = config.book_policy.clone();
        book_policy.learned_scratch &= dp.learned_scratch;
        let job_tmp_min_mb = config.job_tmp_min_mb;
        let disk_full_requeue = Arc::new(AtomicBool::new(config.disk_full_requeue));
        // One thread holds each attempt for its whole run (launch, execute, record its end), so this pool's size is a cap on
        // RUNNING jobs, never on launches. It has none: cores and placement bound what runs, and dispatch.launch_workers
        // bounds what is still launching (grant_release::classify_pass_over, at dispatch). 12-11 12:51Z on the hub the pool
        // was sized by dispatch.launch_workers (12, clamped at 64): 12 RUNNING, 12+ more sat DISPATCHED with no process.
        let attempt_pool = Arc::new(Pool::new(PoolConfig {
            max_workers: usize::MAX,
            thread_name_prefix: "fab-attempt".to_owned(),
            queue: None,
            queue_age_s: None,
        }));
        Self {
            started_ms: now_ms(),
            scratch_book: Arc::new(Mutex::new(Self::boot_book(&config, &store, book_policy))),
            wants: Mutex::new(crate::node_lifecycle::WantIndex::at_boot(
                &config.data_dir.join("demand"), (now_ms() / 1000) as i64, config.node_lifecycle.demand_ttl_s,
            )),
            cpu_share: node_runner::CpuShare::read(&config),
            config, store, executor,
            wait_wake: (Mutex::new(false), Condvar::new()),
            dispatch_wake: Arc::new(DispatchWake::default()),
            watchdog_wake: Arc::new(DispatchWake::default()),
            quarantined_nodes: Arc::new(Mutex::new(HashMap::new())),
            memory_claims: Arc::new(Mutex::new(NodeRunnerClaims::new(mem_policy))),
            disk_policy: Arc::new(Mutex::new(dp)),
            compiler_catalog: CompilerUseCatalog::default(),
            grant_tracker: Arc::new(Mutex::new(GrantRoundTracker::new())),
            grant_states: Arc::new(Mutex::new(BTreeMap::new())),
            cpu_samples: Arc::new(Mutex::new(BTreeMap::new())),
            draining: Arc::new(AtomicBool::new(false)),
            dispatch_lease: Arc::new(Mutex::new(boot_lease)),
            job_tmp_min_mb: AtomicU64::new(job_tmp_min_mb),
            disk_full_requeue,
            attempt_pool,
            started_at_ms: now_ms(),
            followers: Mutex::new(BTreeMap::new()),
            job_quiet: Arc::new(Mutex::new(BTreeMap::new())),
            silence_clock: Mutex::new(SilenceClock::default()),
            placement_health: Arc::new(Mutex::new(crate::placement_health::PlacementHealthState::new(now_ms()))),
            attempts_in_flight: Arc::new(Mutex::new(BTreeSet::new())),
            claim_waits: Mutex::new(BTreeMap::new()),
            wait_credit: Mutex::new(BTreeMap::new()),
            maint_markers: Mutex::new(None),
            unplaced: Arc::default(),
            booking_notice_busy: Arc::default(),
            expiry_notices: Arc::default(),
            pass_overs: Mutex::default(),
        }
    }

    /// The scratch book a fabd starts with, never an empty one (12-09; gen3 never started empty, its Book._load read
    /// resource-use.json): every finished job the store kept, its terminal reading folded as the attempt thread folded it
    /// (book_sample), and gen3's resource book (placement.scratch_seed_file, compiler_use::gen3_samples), folded as one
    /// history oldest first: gen3 and gen5 key a kind alike (kind_identity), so a kind and a node keep their newest runs
    /// whichever fabd measured them, as gen3's own book kept them (placement.meter_runs per node, meter_max_rows rows).
    /// The store keeps the newest finished jobs that fit store.finished_jobs_load_bytes, so that bounds what is rebuilt. A
    /// missing or unreadable seed file seeds nothing: gen3's file stops changing at cutover, so every start reads the
    /// same seed, and gen5's own runs displace its samples as they would have displaced gen3's.
    fn boot_book(config: &FabConfig, store: &Arc<Mutex<Box<dyn FabStore>>>, policy: compiler_use::BookPolicy) -> ScratchBook {
        let mut book = ScratchBook::new(policy);
        let mut runs: Vec<(u64, KindKey, Sample, bool)> = Vec::new();
        let mut seed = config.extra.get(SCRATCH_SEED_FILE).cloned();
        if let Ok(mut guard) = store.lock() {
            crate::write_rate::Policy::read(config, guard.snapshot()).restore(guard.snapshot_mut(), now_ms());
            // As the other live keys are read: the store's settings (config.set) over the config.
            if let Some(live) = guard.snapshot().settings.get(SCRATCH_SEED_FILE) { seed = Some(live.clone()); }
            runs = guard.snapshot().jobs.values()
                .filter(|j| matches!(j.state, JobState::Succeeded | JobState::Failed))
                .filter_map(|j| Self::book_sample(config, j).map(|(key, sample, terminal)| (j.finished_ms.unwrap_or(0), key, sample, terminal)))
                .collect();
        }
        let seed = seed.as_ref().and_then(Value::as_str).unwrap_or(DEFAULT_SCRATCH_SEED_FILE);
        if !seed.is_empty() {
            // gen5's own resource meter writes its finished runs into the same file (resource_meter, placement.meter_file):
            // a job the store already folded is read once, from the store.
            let folded: BTreeSet<String> = runs.iter().map(|r| r.2.job_id.clone()).filter(|id| !id.is_empty()).collect();
            // fail-open-allow: gen3's file is optional history; with none, an unseen kind still pays placement.scratch_unseen_floor
            if let Some(doc) = fs::read(config.data_dir.join(seed)).ok().and_then(|raw| serde_json::from_slice::<Value>(&raw).ok()) {
                runs.extend(compiler_use::gen3_samples(&doc).into_iter().filter(|(_, _, sample)| !folded.contains(&sample.job_id))
                    .map(|(at, key, sample)| (at, key, sample, true)));
            }
        }
        // One history in the order it happened: a kind and a node keep their newest runs whichever fabd measured them.
        runs.sort_by_key(|r| r.0);
        for (_, key, sample, terminal) in runs {
            if terminal { book.learn_terminal(key, sample); } else { book.learn(key, sample); }
        }
        book
    }

    pub(crate) fn store_ref(&self) -> &Arc<Mutex<Box<dyn FabStore>>> { &self.store }
    pub(crate) fn config_ref(&self) -> &FabConfig { &self.config }
    pub(crate) fn placement_health_state(&self) -> &Arc<Mutex<crate::placement_health::PlacementHealthState>> { &self.placement_health }
    /// Read under the store lock, beside the snapshot it qualifies (see the field).
    pub(crate) fn attempts_in_flight(&self) -> &Arc<Mutex<BTreeSet<String>>> { &self.attempts_in_flight }
    pub(crate) fn executor_attempt_alive(&self, attempt_id: &str) -> Option<bool> { self.executor.is_attempt_alive(attempt_id) }
    pub(crate) fn clear_job_claims(&self, job_id: &str) {
        if let Ok(mut c) = self.memory_claims.lock() { c.unplace(job_id); }
        if let Ok(mut g) = self.grant_states.lock() { g.remove(job_id); }
        if let Ok(mut s) = self.cpu_samples.lock() { s.remove(job_id); }
    }
    pub fn run_placement_health_at(&self, ts_ms: u64) -> Result<crate::placement_health::PlacementHealthReport, FabError> {
        crate::placement_health::run_sweep(self, ts_ms)
    }
    pub(crate) fn maybe_run_placement_health(&self, ts_ms: u64) -> Result<Option<crate::placement_health::PlacementHealthReport>, FabError> {
        crate::placement_health::maybe_run_scheduled(self, ts_ms)
    }

    fn lock_store(&self) -> Result<std::sync::MutexGuard<'_, Box<dyn FabStore>>, FabError> {
        self.store.lock().map_err(|_| FabError::internal("store lock poisoned"))
    }

    /// Fence dispatch for a service drain: once this returns, no dispatch round places a job and no dispatched attempt
    /// registers a launch. The flag is set before the store lock is taken, so a round or an attempt holding the lock now
    /// reads it at its next placement or registration, and one that takes the lock later reads it too. Jobs already
    /// launched run on; a dispatched job whose attempt had not launched goes back to the queue (`withdraw_launch`).
    pub fn begin_drain(&self) {
        self.draining.store(true, Ordering::SeqCst);
        self.stop_dispatch();
        // The fence: wait out whichever round or launch registration holds the store now.
        drop(self.store.lock());
    }

    /// Whether `begin_drain` has been called.
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// The drain fence, reversible and leased, for a rollback (scripts/fabd-cutover) or the fabd-node pass's drain before
    /// a restart (fabd_node.rs drain_for_restart); `reason` says which, in each queued job's reason. Once this returns no round places a
    /// job and no dispatched attempt registers a launch (one that had not launched goes back to the queue), as
    /// `begin_drain`, but only until the lease's deadline: `now + ttl_ms`, never past `not_after_ms`, the deadline the
    /// client set when it issued this request. Pausing again under the held id renews it. Refused: a request past its own
    /// deadline, an id a resume already cancelled (until that cancel lapses), and another id's lease in force. Nothing is
    /// written: no hold, no booking moves. -> the lease's deadline (ms).
    pub fn pause_dispatch_lease(&self, id: &str, reason: Option<&str>, not_after_ms: u64, ttl_ms: u64) -> Result<u64, String> {
        let now = now_ms();
        {
            let mut lease = self.dispatch_lease.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            lease.lapse(now);
            if now >= not_after_ms {
                return Err(format!("pause {id} arrived past its own deadline ({not_after_ms}, now {now})"));
            }
            if lease.cancelled.contains_key(id) {
                return Err(format!("pause {id} was cancelled by its resume"));
            }
            if let Some(held) = lease.held.as_ref().filter(|h| h.id != id) {
                return Err(format!("dispatch is paused under another lease, {}", held.id));
            }
            let until = now.saturating_add(ttl_ms).min(not_after_ms);
            // Pausing again under the held id renews it and keeps the reason it was given unless this one says another.
            let reason = reason.filter(|r| !r.trim().is_empty()).map(str::to_owned)
                .or_else(|| lease.held.as_mut().and_then(|h| h.reason.take()));
            lease.held = Some(DispatchHold { id: id.to_owned(), until, not_after: not_after_ms, reason });
        }
        // The fence: wait out whichever round or launch registration holds the store now.
        drop(self.store.lock());
        Ok(self.dispatch_lease().map_or(now, |(_, until)| until))
    }

    /// Extend the lease `id` holds now to `now + ttl_ms`, never past `not_after_ms`. Only a lease in force under `id` is
    /// renewed: once it has lapsed (its holder stalled past the TTL, and a round may have placed work since) the renew is
    /// refused and nothing is paused, so a lapsed lease is never taken again. -> the lease's deadline (ms).
    pub fn renew_dispatch_lease(&self, id: &str, not_after_ms: u64, ttl_ms: u64) -> Result<u64, String> {
        let now = now_ms();
        let mut lease = self.dispatch_lease.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        lease.lapse(now);
        if now >= not_after_ms {
            return Err(format!("renew {id} arrived past its own deadline ({not_after_ms}, now {now})"));
        }
        match lease.held.as_mut() {
            Some(h) if h.id == id => {
                h.until = now.saturating_add(ttl_ms).min(not_after_ms);
                h.not_after = not_after_ms;
                Ok(h.until)
            }
            Some(h) => Err(format!("dispatch is paused under another lease, {}", h.id)),
            None => Err(format!("renew {id}: the lease is not held (lapsed, resumed, or never taken)")),
        }
    }

    /// End the lease `id` names, in one transition: a held lease under it is released, another id's lease in force is
    /// refused, and either way `id` is cancelled, so a pause under it that arrives late (an independent connection, a
    /// renewal whose reply was lost) is refused rather than pausing anew. The cancel lasts as long as such a request can
    /// still be accepted: until `cancel_until_ms`, the latest deadline its client issued under `id`, and never less
    /// than `ttl_ms` (a TTL set shorter than the client's deadlines must not forget the cancel first).
    pub fn resume_dispatch_lease(&self, id: &str, ttl_ms: u64, cancel_until_ms: Option<u64>) -> Result<(), String> {
        let now = now_ms();
        {
            let mut lease = self.dispatch_lease.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            lease.lapse(now);
            if let Some(held) = lease.held.as_ref().filter(|h| h.id != id) {
                return Err(format!("dispatch is paused under another lease, {}", held.id));
            }
            lease.held = None;
            let until = now.saturating_add(ttl_ms).max(cancel_until_ms.unwrap_or(0));
            // A second resume never shortens a cancel an earlier one set.
            let cancel = lease.cancelled.entry(id.to_owned()).or_insert(0);
            *cancel = (*cancel).max(until);
        }
        self.ring_dispatch();
        Ok(())
    }

    /// The lease in force: its id and deadline (ms).
    pub fn dispatch_lease(&self) -> Option<(String, u64)> {
        let mut lease = self.dispatch_lease.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        lease.lapse(now_ms());
        lease.held.as_ref().map(|h| (h.id.clone(), h.until))
    }

    /// The pause in force as a queued job's reason (`DispatchLease::words`): who holds it, why, and for how long more.
    pub fn dispatch_pause_words(&self) -> Option<String> {
        DispatchLease::words(&self.dispatch_lease)
    }

    pub fn is_dispatch_paused(&self) -> bool {
        DispatchLease::in_force(&self.dispatch_lease)
    }

    fn is_node_quarantined(&self, host: &str, now: u64) -> bool {
        let Ok(mut guard) = self.quarantined_nodes.lock() else {
            return false;
        };
        if let Some(&until) = guard.get(host) {
            if until > now {
                return true;
            }
            guard.remove(host);
        }
        false
    }

    /// Quarantine `host` in the shared engine quarantine map until `until_ms`.
    pub fn quarantine_node(&self, host: &str, until_ms: u64) {
        if let Ok(mut guard) = self.quarantined_nodes.lock() {
            guard.insert(host.to_owned(), until_ms);
        }
    }

    /// Clear `host` from the shared engine quarantine map (e.g. on healthy probe recovery).
    pub fn unquarantine_node(&self, host: &str) {
        if let Ok(mut guard) = self.quarantined_nodes.lock() {
            guard.remove(host);
        }
    }

    /// Return whether `host` is currently quarantined at `now_ms()`.
    pub fn is_quarantined(&self, host: &str) -> bool {
        self.is_node_quarantined(host, now_ms())
    }

    /// Record a completed attempt's wall time, keeping the newest `max_samples` (placement.wall_ratio_max_samples, as
    /// gen3's book kept placement.meter_max_rows), and refresh each node's `measured_wall_ratio` (measured_speed).
    pub fn record_wall_sample(snap: &mut StoreSnapshot, sample: WallSample, max_samples: usize, policy: &crate::measured_speed::SpeedPolicy) {
        let finished_ms = sample.finished_ms;
        snap.wall_samples.push(WallSample { actual_ms: sample.actual_ms.max(1), ..sample });
        if max_samples > 0 && snap.wall_samples.len() > max_samples {
            let drain = snap.wall_samples.len() - max_samples;
            snap.wall_samples.drain(0..drain);
        }
        let speeds = crate::measured_speed::measured_speeds(snap, finished_ms, policy);
        for (h, node) in &mut snap.nodes {
            // Display only. Placement reads the speed live (measured_speed_now), so a job finishing never stamps
            // measured_at_ms: a node no probe refreshes would read "stale" one reading_max_age_ms later and be held
            // from new work forever (no job can refresh it).
            node.measured_wall_ratio = speeds.get(h).map(crate::measured_speed::MeasuredSpeed::wall_ratio);
        }
    }

    /// The node's measured speed at `now` (measured_speed), or None (Unknown: no comparison, or the half-life is 0).
    pub(crate) fn measured_speed_now(&self, snap: &StoreSnapshot, host: &str, now: u64) -> Option<crate::measured_speed::MeasuredSpeed> {
        crate::measured_speed::measured_speed(snap, host, now, &crate::measured_speed::SpeedPolicy::of(&self.config))
    }

    /// Synthesize a virtual `local` node when a one-machine fleet has zero remote nodes.
    fn synthetic_local_node(&self) -> NodeRecord {
        let min_cores = self
            .config
            .land_reserve_cores_for("local")
            .saturating_add(2);
        let total_cores = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(4)
            .max(min_cores);
        NodeRecord {
            host: "local".to_owned(),
            total_cores,
            status: NodeStatus::Online,
            pinned_project: None,
            maintenance_reason: None,
            down_reason: None,
            labels: BTreeMap::new(),
            last_seen_ms: now_ms(),
            disk_total_bytes: 0,
            disk_used_bytes: 0,
            memory_total_bytes: 0,
            memory_available_bytes: 0,
            memory_slice_max_bytes: None,
            tmp_tmpfs_mb: None,
            gc_runs: 0,
            measured_load_1m: None,
            measured_speed_milli: None,
            catalog_speed_milli: Some(1000),
            measured_idle_pct: None,
            cpu_pressure_some_pct: None,
            measured_wall_ratio: None,
            measured_at_ms: None,
            sibling_max_cpu_weight: None,
            fab_slice_cpu_weight: None,
            executor: Some("local".to_owned()),
            io_pressure_full_pct: None,
            memory_pressure_full_pct: None,
            stall_source: None,
            extra: BTreeMap::new(),
        }
    }

    /// Wake every parked `wait_job` caller immediately on service drain (gen3 `fabd/server.py:336, :2181`).
    pub fn notify_drain(&self) {
        if let Ok(mut guard) = self.wait_wake.0.lock() {
            *guard = true;
            self.wait_wake.1.notify_all();
        }
    }

    fn new_id(prefix: &str) -> Result<String, FabError> {
        let bytes = random_bytes::<12>()?;
        Ok(format!("{prefix}_{}", hex_encode(&bytes)))
    }

    /// Return a node's reading age in ms if fresh, or a reason why it is Unknown (never read or stale).
    fn reading_age(config: &FabConfig, node: &NodeRecord, now: u64) -> Result<u64, String> {
        let Some(at) = node.measured_at_ms else {
            return Err("never read".to_owned());
        };
        let age = now.saturating_sub(at);
        if config.reading_max_age_ms > 0 && age > config.reading_max_age_ms {
            return Err(format!(
                "stale age={age}ms (>{}ms)",
                config.reading_max_age_ms
            ));
        }
        Ok(age)
    }

    pub(crate) fn note_want(&self, label: &str, cores: u32, now_s: i64) {
        self.wants.lock().unwrap_or_else(|e| e.into_inner()).update(label, cores, now_s, self.config.node_lifecycle.demand_ttl_s);
    }

    pub(crate) fn wanted_cores(&self, host: &str, now: u64) -> u32 {
        self.wants.lock().unwrap_or_else(|e| e.into_inner()).cores(host, (now / 1000) as i64)
    }

    /// Compute cores currently in use by live jobs on `host`.
    pub fn used_cores_on_host(store: &dyn FabStore, host: &str) -> (u32, Vec<String>) {
        let mut used = 0u32;
        let mut blocking = Vec::new();
        for job in store.snapshot().jobs.values() {
            if job.state.is_live() && job.assigned_host.as_deref() == Some(host) {
                used = used.saturating_add(job.allocated_cores);
                blocking.push(job.job_id.clone());
            }
        }
        (used, blocking)
    }

    /// Compute live hot-disk scratch claims `(total_claims, reserve_claims)` on `host`.
    /// Sum the same effective charges as placement and refusals.
    pub fn disk_claims_on_host(&self, store: &dyn FabStore, host: &str) -> (u64, u64) {
        let (total, reserve, _) = self.disk_claims_summary(store, host, "", now_ms());
        (total, reserve)
    }

    fn disk_claims_summary(&self, store: &dyn FabStore, host: &str, exclude_key: &str, now: u64) -> (u64, u64, usize) {
        let dp = self.disk_policy.lock().map(|g| g.clone()).unwrap_or_else(|_| self.config.disk_policy.clone());
        if !dp.disk_claims {
            return (0, 0, 0);
        }
        let (mut total, mut reserve, mut claimers) = (0u64, 0u64, 0usize);
        let slot_now = self.slot_now_on(store.snapshot(), host);
        for job in store.snapshot().jobs.values() {
            if job.state.is_live() && job.assigned_host.as_deref() == Some(host) && job.job_id != exclude_key {
                let claim = self.charged_disk(store.snapshot(), job, slot_now.as_ref(), now).claim;
                if claim > 0 {
                    claimers += 1;
                }
                total = total.saturating_add(claim);
                if self.job_takes_land_reserve(job) {
                    reserve = reserve.saturating_add(claim);
                }
            }
        }
        (total, reserve, claimers)
    }

    /// The hot disk `fab.land_disk_reserve_gb` keeps on `host` for land work, against which work that does not take the
    /// land reserve is admitted (gen3 lane 23d2b33f49 standing_disk_reserve_bytes, reshaped). The setting names a
    /// ceiling (lib.rs land_disk_reserve_gb_for: `<host>=<gb>`, or `*` on a node with a core land reserve; 0 holds
    /// nothing). Under it the reserve is what land work needs: the largest end use the scratch book measured of a
    /// land-class kind (ScratchBook::land_need), the setting itself when the book has none. Both are capped at half the
    /// disk above the floor (`disk_keep`), so a small node still runs bulk work on the other half. A warm slot a land
    /// would lease is not netted from it: work of the repo may take or empty that slot before the land comes.
    ///
    /// 12-04 e3d13f95bc fixed it at 48 GiB, sized to one 42 GiB test gate, uncapped, on top of every other margin; on 12-14
    /// a reserve node refused bulk work at 131 GB free against 137 GB required while its land kinds wrote about 15 GB,
    /// and its warm slots were deleted by hand to clear it; on 12-15 one refused a 1 GiB job with 102 GiB free.
    fn land_disk_reserve_on(&self, host: &str, disk_total: u64, disk_keep: u64) -> LandDiskReserve {
        let ceiling = self.config.land_disk_reserve_gb_for(host).saturating_mul(crate::BYTES_PER_GIB);
        let half_above_floor = disk_total.saturating_sub(disk_keep) / 2;
        if ceiling == 0 { return LandDiskReserve { ceiling, half_above_floor, ..LandDiskReserve::default() }; }
        let book = self.scratch_book.lock().ok().and_then(|book| book.land_need().map(|(bytes, kind)| (bytes, kind.to_owned())));
        let bytes = book.as_ref().map_or(ceiling, |(b, _)| (*b).min(ceiling)).min(half_above_floor);
        LandDiskReserve { bytes, ceiling, half_above_floor, book }
    }

    /// Compute available cores for a job on `node`, respecting `land_reserve`, `land_disk_reserve_gb`,
    /// bookings, holds, status, and live `node_runner::NodeRunnerClaims` memory admission.
    // The blocker is the queue's answer, built once per placement pass; boxing it buys nothing here.
    #[allow(clippy::too_many_arguments)]
    fn build_disk_refusal(&self, store: &dyn FabStore, host: &str, free_bytes: u64, needs: &PlacementNeeds<'_>, keep_bytes: u64, min_free_gb: u64, dp: &compiler_use::DiskClaimPolicy, now: u64) -> (Value, String) {
        let cap = self.config.disk_refusal_claims_max;
        let (mut gross, mut read, mut unread) = (0u64, 0u64, 0u64);
        let mut sources: BTreeMap<String, u64> = BTreeMap::new();
        let mut claims: Vec<Value> = Vec::new();
        let slot_now = self.slot_now_on(store.snapshot(), host);
        for job in store.snapshot().jobs.values() {
            if !job.state.is_live() || job.assigned_host.as_deref() != Some(host) || job.job_id == needs.exclude_key { continue; }
            let c = self.charged_disk(store.snapshot(), job, slot_now.as_ref(), now);
            let g = c.claim;
            gross = gross.saturating_add(g);
            // What it was last read to hold: an observation beside its claim, never netted from it (disk_claim_of).
            let reading = job.extra.get("disk_reading").and_then(|v| serde_json::from_value::<DiskReading>(v.clone()).ok())
                .filter(|r| job.current_attempt_id.as_deref() == Some(r.attempt.as_str()));
            let written = reading.as_ref().map(|r| r.obs.total());
            let age_s = reading.as_ref().map(|r| now.saturating_sub(r.at_ms) / 1000);
            if written.is_some() { read += 1 } else { unread += 1 }
            let src = if c.slot_now.is_some() { "warm slot as leased, held now" } else if g != job.scratch_bytes && !job.extra.contains_key(SLOT_LEASE_KEY) { "measured attempt peak" } else { job.extra.get("disk_claim_source").and_then(Value::as_str).unwrap_or("ask (not placed by this fabd)") }.to_owned();
            *sources.entry(src.clone()).or_insert(0) += 1;
            let kind = job.extra.get("kind").and_then(Value::as_str).unwrap_or("default");
            let cmd = job.command.join(" ");
            let cmd_trim: String = cmd.chars().take(120).collect();
            claims.push(json!({ "key": job.job_id, "job_id": job.job_id, "kind": kind, "command": cmd_trim, "source": src, "claim_bytes": g, "prior_bytes": job.scratch_bytes, "family_p50_bytes": job.extra.get("disk_family_p50_bytes"), "written_bytes": written, "written_age_s": age_s, "high_water_bytes": c.high_water, "slot_now_bytes": c.slot_now }));
        }
        let held = claims.len();
        let claims_cut = held.saturating_sub(cap);
        claims.truncate(cap);
        let need_source = if let Some(fam) = needs.scratch_family { format!("family p90 {fam}") } else if needs.scratch_need > needs.scratch_ask { "kind end use".to_owned() } else { "ask".to_owned() };
        let src_note = if sources.is_empty() { String::new() } else {
            let s: Vec<String> = sources.iter().map(|(k, v)| format!("{v} {k}")).collect();
            format!("; claimed on {}", s.join(", "))
        };
        // What must be free for the job to start here; the land reserve's refusal, whose bar is higher, writes its own.
        let floor_bytes = min_free_gb.saturating_add(dp.expected_disk_gb).saturating_mul(crate::BYTES_PER_GIB);
        let required = needs.scratch_need.saturating_add(keep_bytes).saturating_add(gross).max(floor_bytes);
        let rec = json!({
            "host": host, "free_bytes": free_bytes, "required_bytes": required, "need_bytes": needs.scratch_need, "ask_bytes": needs.scratch_ask,
            "need_source": need_source, "warm_slot": needs.warm_on(host).map(|w| json!({ "slot": w.slot, "held_bytes": w.held })), "keep_bytes": keep_bytes, "min_free_gb": min_free_gb,
            "admission_reserve_bytes": dp.admission_reserve_bytes, "claimed_gross_bytes": gross,
            // claims_written: the loaded setting, which the release fence reads; written_credit: what placement nets of
            // a written reading, nothing in this slice whatever the setting says (disk_claim_of; codex 54381f78).
            "claimed_unpaid_bytes": gross, "claims_written": dp.disk_claims_written, "written_credit": false,
            "held": held, "readings": { "read": read, "unread": unread },
            "sources": sources, "claims": claims, "claims_cut": claims_cut,
        });
        (rec, src_note)
    }

    /// The cores of the live jobs on `host` a CPU reading taken at `measured_at_ms` does not show yet (gen3 executors.py
    /// _pending_cpu): a job dispatched with no attempt yet, or whose attempt started at or after the reading, counts its
    /// whole grant on the measured side. One the reading already saw counts nothing there (its claim still holds it), and
    /// so does a running job with no attempt on record: no start is known to postdate the reading. gen3 also decays an
    /// older start the job monitor never read (UNSAMPLED_START_TAU_S); gen5 counts it as seen.
    fn uncovered_cores(snap: &StoreSnapshot, host: &str, measured_at_ms: Option<u64>, exclude_key: &str) -> f64 {
        let Some(at) = measured_at_ms else { return 0.0 };
        snap.jobs.values()
            .filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != exclude_key
                && matches!(j.state, JobState::Dispatched | JobState::Running))
            .filter(|j| Self::uncovered_start(snap, j, at))
            .map(|j| f64::from(j.allocated_cores)).sum::<f64>() + 0.0 // an empty f64 sum is -0.0, and a refusal printed it
    }

    /// The cores of `busy` (the node's reading taken at `at`) fab's own jobs on `host` use past their grants. A scope that
    /// bursts (node_runner::CpuShare::bursts: no quota, a weight no class lifts) runs there only while its neighbours leave
    /// the cores idle, so its CPUWeight gives them back once other work runs: borrowed, not occupied. gen3 85ae43bbb1b5
    /// (NodeRunner._lent_cores, placement.grant_lent_load) counted so. Lost at wave 2 B a053853158 with the load gate it
    /// fed; 12-15 07:55Z two 4-core grants using 19 each held 16 jobs on a 40-thread node with 8 cores claimed.
    /// A job counts at the lower of its window's rate and its last (a burst that ended gives nothing back), on readings as
    /// fresh as a node's own must be (placement.reading_max_age_ms), and only when the node's reading saw its start. Never
    /// more than the reading leaves past what those jobs use within their grants; work fab does not run is in no job's
    /// readings, so it always counts.
    fn burst_given_back(&self, snap: &StoreSnapshot, host: &str, at: Option<u64>, busy: f64, exclude_key: &str, now: u64) -> BurstBack {
        let Some(at) = at else { return BurstBack::default() };
        let (Ok(states), Ok(samples)) = (self.grant_states.lock(), self.cpu_samples.lock()) else { return BurstBack::default() };
        let fresh = |s: &[CpuSample]| s.last().is_some_and(|last| {
            let age_ms = now as f64 - last.when_s * 1000.0;
            age_ms.is_finite() && (self.config.reading_max_age_ms == 0 || age_ms <= self.config.reading_max_age_ms as f64)
        });
        let (mut back, mut within) = (BurstBack::default(), 0.0f64);
        for job in snap.jobs.values().filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != exclude_key
            && matches!(j.state, JobState::Dispatched | JobState::Running) && !Self::uncovered_start(snap, j, at))
        {
            let Some(s) = samples.get(&job.job_id).filter(|s| fresh(s)) else { continue };
            let Some(rate) = grant_release::window_rate(s).zip(grant_release::latest_rate(s)).map(|(w, l)| w.min(l)) else { continue };
            if !self.cpu_share.bursts(&self.cpu_claim(job)) { continue; }
            let grant = f64::from(job.allocated_cores);
            let past = (rate - grant).max(0.0);
            let taken = states.get(&job.job_id).map_or(0, |st| grant_release::placed_cores(st).saturating_sub(job.allocated_cores));
            back.cores += past;
            back.shrunk += past.min(f64::from(taken));
            within += rate.min(grant);
        }
        back.cores = back.cores.min((busy - within).max(0.0));
        back.shrunk = back.shrunk.min(back.cores);
        back
    }

    fn uncovered_start(snap: &StoreSnapshot, job: &JobRecord, at: u64) -> bool {
        match job.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)) {
            Some(a) => a.started_ms >= at,
            None => job.state == JobState::Dispatched,
        }
    }

    fn declared_gate(&self, extra: &BTreeMap<String, Value>) -> bool {
        extra.get("is_gate").and_then(Value::as_bool).unwrap_or(false) || extra.get("gate").is_some_and(Value::is_object)
            || extra.get("job_class").and_then(Value::as_str).is_some_and(|c| self.config.grant_policy.is_reserve_class(c))
    }

    /// A running job's guaranteed claim (wave 2 B). A land gate (land work, land_priority or a declared gate) is
    /// guaranteed placement.gate_min_cores of its grant (12, scripts/land's least; its grant's width to keep it whole): its
    /// grant stays its own (the grant round keeps a gate's
    /// width), but land gates use about 45% of it (1,240 metered land rungs, 12-14 03:34Z), so the rest of a running
    /// gate's grant is the node's to admit by what is free. Quiet work and a grant that cannot shrink (an exact ask, a
    /// width the grant round keeps: JobEngine::shrinkable) hold the whole grant. Every other job is guaranteed its least
    /// (its min_cores, at least job.grant_release_floor_cores). Never past the grant.
    fn guaranteed_of(&self, job: &JobRecord, gate_min: u32) -> u32 {
        let held = if self.land_gate(job) {
            gate_min.max(self.config.grant_policy.grant_release_floor_cores)
        } else {
            self.elastic_least(job).unwrap_or(job.allocated_cores)
        };
        held.min(job.allocated_cores)
    }

    /// guaranteed_of's first arm: land work, land_priority or a declared gate.
    fn land_gate(&self, job: &JobRecord) -> bool {
        job.land_priority || self.job_class(job) != "bulk" || self.declared_gate(&job.extra)
    }

    /// guaranteed_of's last arm: the least an elastic grant is guaranteed (its min_cores, at least
    /// job.grant_release_floor_cores). None when the grant is held whole or as a land gate's: quiet work, a grant that
    /// cannot shrink (an exact ask, a width the grant round keeps: JobEngine::shrinkable), land work or a gate.
    fn elastic_least(&self, job: &JobRecord) -> Option<u32> {
        let whole = self.land_gate(job) || crate::gate_calm::asks_quiet(&job.extra)
            || !self.shrinkable(job.land_priority, job.min_cores, job.max_cores, job.strict, &job.extra);
        (!whole).then(|| job.min_cores.max(self.config.grant_policy.grant_release_floor_cores))
    }

    /// The CPU claim a job's scope is weighed by (CpuClaim): gen3 engine._weight_class (its land class, else its
    /// priority) and, for an elastic grant, the least admission holds for it (elastic_least, guaranteed_of's own arm).
    fn cpu_claim(&self, job: &JobRecord) -> CpuClaim {
        match self.job_class(job) {
            // core_range can infer a smaller minimum from the bulk share even for equal submit bounds.
            // Classify by the guaranteed least vs the ceiling, not a temporarily reduced grant.
            "bulk" => CpuClaim { class: job.priority.clone(), least: self.elastic_least(job).filter(|&least| least < job.max_cores) },
            // Land work is a land gate (guaranteed_of's first arm), so its grant is held whole.
            land => CpuClaim::of_class(land),
        }
    }

    fn gate_minimum(&self, snap: &StoreSnapshot) -> u32 {
        snap.settings.get("placement.gate_min_cores").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n >= 1).unwrap_or(self.config.gate_min_cores)
    }

    /// The guaranteed claims of the live jobs on `host` but `exclude_key` (JobEngine::guaranteed_of).
    fn guaranteed_on_host(&self, snap: &StoreSnapshot, host: &str, exclude_key: &str) -> u32 {
        let gate_min = self.gate_minimum(snap);
        snap.jobs.values()
            .filter(|j| j.state.is_live() && j.assigned_host.as_deref() == Some(host) && j.job_id != exclude_key)
            .map(|j| self.guaranteed_of(j, gate_min))
            .fold(0u32, u32::saturating_add)
    }

    /// placement.preferred_pin_respects_calm, live from the settings store over the fabd policy (default true).
    fn preferred_pin_respects_calm(&self, snap: &StoreSnapshot) -> bool {
        const KEY: &str = "placement.preferred_pin_respects_calm";
        snap.settings.get(KEY).or_else(|| self.config.extra.get(KEY)).and_then(Value::as_bool).unwrap_or(true)
    }

    /// placement.pack_first, live from the settings store over the fabd policy (wave 3: a near-tie packs, see place_among).
    fn pack_first(&self, snap: &StoreSnapshot) -> bool {
        snap.settings.get("placement.pack_first").and_then(Value::as_bool).unwrap_or(self.config.pack_first)
    }

    /// placement.pack_sleepable_last, live from the settings store over the fabd policy (see place_among).
    fn pack_sleepable_last(&self, snap: &StoreSnapshot) -> bool {
        snap.settings.get("placement.pack_sleepable_last").and_then(Value::as_bool).unwrap_or(self.config.pack_sleepable_last)
    }

    /// placement.rank_by_finish_all, live from the settings store over the fabd policy.
    fn rank_by_finish_all(&self, snap: &StoreSnapshot) -> bool {
        snap.settings.get("placement.rank_by_finish_all").and_then(Value::as_bool).unwrap_or(self.config.rank_by_finish_all)
    }

    /// How a job's wall answers more cores: a release follow build is fast (a777a3a853: it links, and a wide grant does not
    /// shorten a link); else its family's placement.family.<family>.prefer, live over the fabd policy's seeded table.
    fn family_lean(&self, snap: &StoreSnapshot, f: &FinishOf<'_>, rank_all: bool) -> FamilyLean {
        if f.follow { return FamilyLean::Fast; }
        let Some(family) = f.family.filter(|_| rank_all) else { return FamilyLean::Any };
        snap.settings.get(&format!("{}{family}{}", crate::FAMILY_PREFER_PREFIX, crate::FAMILY_PREFER_SUFFIX))
            .and_then(Value::as_str).and_then(FamilyLean::parse)
            .or_else(|| self.config.family_prefer.get(family).copied())
            .unwrap_or(FamilyLean::Any)
    }

    /// The width an elastic seat ask of kind `key` places within (placement.learned_claims, gen3 resourceuse.Book.claim_why
    /// and prior_share; gen5's admission-side port, 279e52be5f, retired at wave 2 B d1c404200c): the p90 (nearest rank) of
    /// the cores its runs used (store wall_samples' `used_cores`, CPU over wall), rounded up, plus
    /// placement.learned_claim_margin_cores, never under job.grant_release_floor_cores; None when it comes to `max_cores`
    /// or more, or with too few runs. Its runs pool across nodes: gen3 keyed a kind's figure per node, and 12-14 22:00Z
    /// a kind's argv variants on ~30 (kind, node) rows of 1-3 runs each never reached placement.learned_claim_runs, so
    /// claims stayed at the ask (15.9% used of claimed). A run's use is not scaled by its node's core speed: CPU-seconds
    /// and wall both stretch on a slower node, so their ratio, the parallelism, holds (the live meter, 57 kinds on two
    /// or more nodes: the slower node's use 1.1x the faster's at 0.45x its speed). A kind with under
    /// placement.learned_claim_runs runs of its own reads its program family's in its project and repo once they are
    /// placement.learned_claim_prior_runs (0: never). A run counts when finished within placement.learned_claim_prior_fresh_s.
    pub(crate) fn learned_width(&self, snap: &StoreSnapshot, key: &KindKey, max_cores: u32, now: u64) -> Option<(u32, String)> {
        if !self.live_setting(snap, LEARNED_CLAIMS).and_then(Value::as_bool).unwrap_or(DEFAULT_LEARNED_CLAIMS) { return None; }
        let num = |k: &str, d: u64| self.live_setting(snap, k).and_then(Value::as_u64).unwrap_or(d);
        let kind_least = snap.settings.get("placement.learned_claim_runs").and_then(Value::as_u64)
            .unwrap_or(self.config.book_policy.learned_claim_runs as u64).max(1) as usize;
        let prior_least = num(LEARNED_CLAIM_PRIOR_RUNS, DEFAULT_LEARNED_CLAIM_PRIOR_RUNS) as usize;
        let fresh_ms = num(LEARNED_CLAIM_PRIOR_FRESH_S, DEFAULT_LEARNED_CLAIM_PRIOR_FRESH_S).max(1).saturating_mul(1000);
        let runs: Vec<(&WallSample, f64)> = snap.wall_samples.iter()
            .filter(|s| s.project == key.project && s.repo == key.repo && now.saturating_sub(s.finished_ms) <= fresh_ms)
            .filter_map(|s| Some((s, s.used_cores.filter(|u| u.is_finite() && *u >= 0.0)?))).collect();
        let own: Vec<f64> = runs.iter().filter(|(s, _)| s.kind.as_deref() == Some(key.kind.as_str())).map(|r| r.1).collect();
        let (mut used, from) = if own.len() >= kind_least {
            (own, "its kind".to_owned())
        } else {
            let family = key.family.as_deref().filter(|_| prior_least >= 1)?;
            let pool: Vec<f64> = runs.iter().filter(|(s, _)| s.family.as_deref() == Some(family)).map(|r| r.1).collect();
            if pool.len() < prior_least { return None; }
            (pool, format!("its program family `{family}`, its kind having {} of placement.learned_claim_runs {kind_least}", runs.iter().filter(|(s, _)| s.kind.as_deref() == Some(key.kind.as_str())).count()))
        };
        used.sort_by(f64::total_cmp);
        let p90 = used[((0.9 * used.len() as f64).ceil() as usize).saturating_sub(1)];
        let margin = u32::try_from(num(LEARNED_CLAIM_MARGIN_CORES, DEFAULT_LEARNED_CLAIM_MARGIN_CORES)).unwrap_or(u32::MAX);
        let width = ((p90 - 1e-9).ceil().max(0.0) as u32).saturating_add(margin).max(self.config.grant_policy.grant_release_floor_cores).max(1);
        (width < max_cores).then(|| (width, format!("p90 {p90:.2} cores used over {} runs of {from}, + placement.learned_claim_margin_cores {margin}", used.len())))
    }

    /// placement.finish_runs_min, live from the settings store over the fabd policy.
    fn finish_runs_min(&self, snap: &StoreSnapshot) -> usize {
        snap.settings.get("placement.finish_runs_min").and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok()).filter(|n| *n >= 1).unwrap_or(self.config.finish_runs_min.max(1))
    }

    /// Whose walls a job's expected finish reads, and how many runs its kind has: its kind's in its project and repo (store
    /// wall_samples with the cores they ran on) once there are placement.finish_runs_min of them on any node, else its
    /// program family's (12-15 03:39Z: one `bash` pool held a 10 s script and a 450 s land gate, so the gate read 73 s and
    /// ran 452). gen3 read a command's own walls (resourceuse.Book.work_runs, kinduse.command_key) and never a family's.
    fn finish_pool<'f>(&self, snap: &StoreSnapshot, f: &FinishOf<'f>) -> Option<(WallPool<'f>, usize)> {
        let kind_runs = f.kind.map_or(0, |kind| snap.wall_samples.iter()
            .filter(|s| s.project == f.project && s.repo == f.repo && s.kind.as_deref() == Some(kind) && s.actual_ms > 0
                && s.cores.is_some_and(|c| c > 0))
            .count());
        match f.kind.filter(|_| kind_runs >= self.finish_runs_min(snap)) {
            Some(kind) => Some((WallPool::Kind(kind), kind_runs)),
            None => f.family.map(|family| (WallPool::Family(family), kind_runs)),
        }
    }

    /// The placement note's name for the walls an expected finish read (finish_pool).
    fn finish_pool_note(&self, snap: &StoreSnapshot, f: &FinishOf<'_>) -> String {
        match self.finish_pool(snap, f) {
            Some((WallPool::Kind(_), n)) => format!("its kind ({n} runs)"),
            Some((WallPool::Family(family), n)) => format!("its family `{family}`, its kind having {n} of placement.finish_runs_min {}", self.finish_runs_min(snap)),
            None => "no pool".to_owned(),
        }
    }

    /// A job's expected wall in seconds on `host` at `cores` and `speed` (its effective core speed x pace), learned from
    /// the retained walls of its pool (finish_pool: its kind's, else its program family's) in the job's project and repo
    /// (store wall_samples, each with the cores it ran on). The node's own newest placement.finish_runs_kept runs, once
    /// there are placement.finish_runs_min, are its estimate (they override the lean's arithmetic); else every node's
    /// newest runs, each normalized to core speed 1.0 at their declared speed, over this node's speed. A wide or unnamed
    /// lean scales a wall by the cores its run was seen to use (wall_ratio); a fast one does not scale. None with too few
    /// runs: the lean ranks alone.
    fn expected_wall_s(&self, snap: &StoreSnapshot, f: &FinishOf<'_>, lean: FamilyLean, host: &str, cores: u32, speed: f64) -> Option<f64> {
        let (pool, _) = self.finish_pool(snap, f)?;
        let runs_min = self.finish_runs_min(snap);
        let kept = self.config.finish_runs_kept.max(1);
        let scaled = |wall: f64, c: u32, used: Option<f64>| if lean == FamilyLean::Fast { wall } else { wall * Self::wall_ratio(used, c, cores) };
        let median = |mut v: Vec<f64>| -> f64 {
            v.sort_by(f64::total_cmp);
            let n = v.len();
            if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 }
        };
        let runs: Vec<(&str, f64, u32, Option<f64>)> = snap.wall_samples.iter().rev()
            .filter(|s| s.project == f.project && s.repo == f.repo && s.actual_ms > 0 && match pool {
                WallPool::Kind(kind) => s.kind.as_deref() == Some(kind),
                WallPool::Family(family) => s.family.as_deref() == Some(family),
            })
            .filter_map(|s| Some((s.host.as_str(), s.actual_ms as f64 / 1000.0, s.cores.filter(|&c| c > 0)?, s.used_cores)))
            .collect();
        let own: Vec<f64> = runs.iter().filter(|r| r.0 == host).take(kept).map(|&(_, wall, c, used)| scaled(wall, c, used)).collect();
        if own.len() >= runs_min {
            return Some(median(own));
        }
        let declared = |h: &str| snap.nodes.get(h).and_then(|n| n.catalog_speed_milli).filter(|&c| c > 0).map_or(1.0, |c| f64::from(c) / 1000.0);
        let mut per_host: BTreeMap<&str, usize> = BTreeMap::new();
        let pooled: Vec<f64> = runs.iter().filter(|r| { let n = per_host.entry(r.0).or_default(); *n += 1; *n <= kept })
            .map(|&(h, wall, c, used)| scaled(wall, c, used) * declared(h)).collect();
        (pooled.len() >= runs_min && speed > 0.0).then(|| median(pooled) / speed)
    }

    /// What a wall on `from` cores becomes on `to`, from the cores the run used (its CPU over its wall). A run that kept all
    /// its cores busy shortens in proportion; one that used a few has a serial part no core shortens (Amdahl: with serial
    /// work 1 and parallel work x, used = (1 + x) / (1 + x / from)). Unmeasured reads as fully parallel, as every run did
    /// until 12-16: a land gate used 3.6 of its 12 cores, so 20 free cores on the 0.35 node read 820 s against the 1,175
    /// its work allows, and two gates went there at once. Replayed over 60 h, the median error fell from 12 to 9 % on 89
    /// gates and from 23 to 19 % (p90 115 to 68 %) on 730 other runs.
    fn wall_ratio(used: Option<f64>, from: u32, to: u32) -> f64 {
        let (from, to) = (f64::from(from.max(1)), f64::from(to.max(1)));
        // A metered zero is a wait, not a missing reading: extra cores cannot shorten it.
        match used.filter(|u| u.is_finite() && *u >= 0.0 && *u < from) {
            None => from / to,
            Some(u) if u <= 1.0 => 1.0,
            Some(u) => {
                let x = (u - 1.0) / (1.0 - u / from);
                (1.0 + x / to) / (1.0 + x / from)
            }
        }
    }

    /// When the running jobs on `host` (but `exclude`) are expected to have freed `need` cores beside the `free` ones, in
    /// seconds from `now_s`, and the cores free then: each running job's expected end is its start plus its own expected wall there
    /// (its kind's walls, else its family's) at `speed`; a job with no estimate, or already past its expected end, frees nothing (gen3
    /// 367116a7d8 _claim_ends: its estimate is wrong, and a clamp to now renewed the hold each round). None when the
    /// estimates never reach `need`.
    /// finish_hold's wait for a node full now, and outranked_room's for a node where a waiter could start only after a reclaim.
    #[allow(clippy::too_many_arguments)]
    fn release_wait_s(&self, snap: &StoreSnapshot, host: &str, free: u32, need: u32, speed: f64, exclude: &str, now_s: f64) -> Option<(f64, u32)> {
        let mut ends: Vec<(f64, u32)> = snap.jobs.values()
            .filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != exclude
                && matches!(j.state, JobState::Running | JobState::Dispatched))
            .filter_map(|j| {
                let started = j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a))?.started_ms as f64 / 1000.0;
                let key = Self::kind_key(j);
                let of = FinishOf { project: &j.project, repo: &j.repo, kind: Some(&key.kind), family: key.family.as_deref(), follow: false, wall_s: None, bound: false, retry: false };
                let wall = self.expected_wall_s(snap, &of, self.family_lean(snap, &of, true), host, j.allocated_cores, speed)?;
                let left = started + wall - now_s;
                (left > 0.0).then_some((left, j.allocated_cores))
            }).collect();
        ends.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut freed = free;
        ends.iter().find_map(|&(end, c)| { freed = freed.saturating_add(c); (freed >= need).then_some((end, freed)) })
    }

    /// gen3 367116a7d8 _finish_choice's hold: the reason a job waits for a node full now, or None. A node in `full` (host,
    /// free cores, grant cap, speed) finishes the job after its running jobs free its least (each running job's expected end: its
    /// start plus its own expected wall there (its kind's walls, else its family's); a job with no estimate, or already past its expected end, frees
    /// nothing, as gen3 _claim_ends: its estimate is wrong, and a clamp to now renewed the hold each round) plus the job's
    /// wall on what is then free. The job holds only when that is sooner than `here_s` on the pick and the wait ends inside
    /// placement.finish_wait_max_s of its queueing; past the bound it starts where it can. A caller's pin, exclusion,
    /// requirement or speed floor is its choice of node and never holds (as gen3).
    ///
    /// A release is waited for once: the cores the holders before it wait for there (promised_on) go to them, so it waits
    /// until its least is free beside them, on what is left after them (12-15 10:05Z: five jobs held for the cores of one).
    /// And a job holds once: its node and its end (`FinishHold`) are fixed when the hold is made, later rounds only keep it
    /// or give it up, and once it is spent the job starts where it can. `urgency` is the job's dispatch_urgency.
    #[allow(clippy::too_many_arguments)]
    fn finish_hold(&self, snap: &StoreSnapshot, f: &FinishOf<'_>, lean: FamilyLean, full: &[(String, u32, u32, f64)], pick: &str, here_s: f64,
        min_cores: u32, needs: PlacementNeeds<'_>, pin_host: Option<&str>, exclude_hosts: &[String], urgency: (bool, usize), now: u64) -> Option<(String, FinishHold)> {
        let bound = snap.settings.get("placement.finish_wait_max_s").and_then(Value::as_u64).unwrap_or(self.config.finish_wait_max_s);
        if bound == 0 || needs.waited_s >= bound || pin_host.is_some() || !exclude_hosts.is_empty() || !needs.requires.is_empty()
            || needs.min_core_speed_milli.is_some() {
            return None;
        }
        let prior = snap.jobs.get(needs.exclude_key).and_then(FinishHold::of);
        if prior.as_ref().is_some_and(|h| h.until_ms <= now) { return None; }
        let limit_ms = now.saturating_add((bound - needs.waited_s).saturating_mul(1000)).min(prior.as_ref().map_or(u64::MAX, |h| h.until_ms));
        let mut best: Option<(f64, f64, &str, u32, u32)> = None;
        for (host, free, cap, speed) in full.iter().filter(|(host, ..)| prior.as_ref().is_none_or(|h| h.host == *host)) {
            let promised = self.promised_on(snap, host, needs.exclude_key, urgency, now);
            let Some((wait, freed)) = self.release_wait_s(snap, host, *free, min_cores.saturating_add(promised), *speed, needs.exclude_key, now as f64 / 1000.0) else { continue };
            if now.saturating_add((wait * 1000.0).round() as u64) > limit_ms { continue; }
            let cores = (freed - promised).min(*cap);
            let Some(there) = self.expected_wall_s(snap, f, lean, host, cores, *speed).map(|w| w + wait) else { continue };
            if there < here_s && best.is_none_or(|b| there < b.0) {
                best = Some((there, wait, host.as_str(), cores, promised));
            }
        }
        best.map(|(there, wait, host, cores, promised)| (format!(
            "finish_hold: holding for {host}: expected finish there in {} s ({} s until its running jobs free {cores} cores{}) against {} s on {pick} now; waited {} s of placement.finish_wait_max_s {bound}",
            there.ceil(), wait.ceil(), if promised > 0 { format!(" beside the {promised} promised to jobs holding before it") } else { String::new() }, here_s.ceil(), needs.waited_s,
        ), prior.unwrap_or_else(|| FinishHold { host: host.to_owned(), since_ms: now, until_ms: limit_ms.min(now.saturating_add((wait.ceil() * 1000.0) as u64)) })))
    }

    /// The cores on `host` promised to queued jobs that hold for it (`FinishHold`) and go before job `id`: their leasts.
    /// Before it is dispatch order, so a p0 is never behind a normal that held first, and two holders never each yield to
    /// the other. A submit not yet recorded goes behind every holder no less urgent than it (`urgency`).
    fn promised_on(&self, snap: &StoreSnapshot, host: &str, id: &str, urgency: (bool, usize), now: u64) -> u32 {
        let now_s = now as f64 / 1000.0;
        let mine = snap.jobs.get(id).map(|j| self.dispatch_order(j, now_s));
        snap.jobs.values()
            .filter(|j| j.job_id != id && j.state == JobState::Accepted && j.assigned_host.is_none()
                && FinishHold::of(j).is_some_and(|h| h.host == host && h.until_ms > now))
            .filter(|j| match &mine {
                Some(mine) => self.dispatch_order(j, now_s) < *mine,
                None => self.dispatch_urgency(j.land_priority || Self::job_gate_class(&j.extra) == "land-authority", &j.priority) <= urgency,
            })
            .map(|j| j.min_cores).fold(0, u32::saturating_add)
    }

    /// placement.admit_by_measured, live from the settings store over the fabd policy: false counts every grant whole.
    fn admit_by_measured(&self, snap: &StoreSnapshot) -> bool {
        snap.settings.get("placement.admit_by_measured").and_then(Value::as_bool).unwrap_or(self.config.admit_by_measured)
    }

    #[allow(clippy::result_large_err, clippy::too_many_arguments)]
    pub fn evaluate_node(&self, store: &dyn FabStore, node: &NodeRecord, actor: &str, min_cores: u32, max_cores: u32, land_priority: bool, priority: &str, scratch_bytes: u64) -> Result<u32, QueueBlocker> {
        self.evaluate_node_with_needs(store, node, actor, min_cores, max_cores, land_priority, priority, PlacementNeeds::from_scratch(scratch_bytes, self.shrinkable(land_priority, min_cores, max_cores, false, &BTreeMap::new()))).map(|fit| fit.cores)
    }

    /// Why `node` can start no job of `actor`'s now, whatever its load and claims: no wired executor, not online, held or
    /// booked whole by another, or quarantined. None: usable. `evaluate_node_with_needs` refuses on these first, and a p0
    /// land gate's runq skip asks it before it names a node the gate is short on (read-after 85c32c8b P1-1).
    fn node_unusable(&self, store: &dyn FabStore, node: &NodeRecord, actor: &str, canary: Option<&str>, min_cores: u32, now: u64) -> Option<QueueBlocker> {
        if !self.executor.handles_node(node) {
            return Some(QueueBlocker::for_node(format!("no_executor_for_host: host '{}' has no matching wired executor", node.host), &node.host, min_cores, 0, Vec::new()));
        }
        if node.status != NodeStatus::Online {
            return Some(QueueBlocker::for_node(format!("node_status_{:?}", node.status).to_lowercase(), &node.host, min_cores, 0, Vec::new()));
        }
        // A plain hold spares its holder's own jobs; a drain hold (`fab node drain|maintain`) spares only its own return
        // canary, so a holder's strict pin waits like any other job (crate::node_drain::fences).
        if let Some(hold) = store.snapshot().node_holds.get(&node.host) {
            // A game hold is a reserve (crate::reserves): its node lends the player's idle threads to work fab may stop,
            // and evaluate_node_with_needs refuses the rest. With placement.reserves_lend false it fences whole, as before.
            let reserves = crate::reserves::Policy::read(&store.snapshot().settings, &self.config.extra);
            let game_reserve = reserves.lend && reserves.is_game_hold(hold);
            if !game_reserve && crate::node_drain::fences(hold, actor, canary, now) {
                let mut b = QueueBlocker::for_node("node_held", &node.host, min_cores, 0, Vec::new());
                b.hold_holder = Some(hold.holder.clone());
                return Some(b);
            }
        }
        if let Some(booking) = store.snapshot().bookings.get(&node.host) {
            if booking.is_whole() && booking.is_live_at(now) && booking.owner != actor && !booking.is_yielded() {
                let mut b = QueueBlocker::for_node("node_booked", &node.host, min_cores, 0, Vec::new());
                b.booking_owner = Some(booking.owner.clone());
                return Some(b);
            }
        }
        if self.is_node_quarantined(&node.host, now) {
            return Some(QueueBlocker::for_node("node_unreachable", &node.host, min_cores, 0, Vec::new()));
        }
        None
    }

    /// A node with fewer threads than the job's least can never take it (an unknown count, 0, is no evidence).
    fn too_small(node: &NodeRecord, min_cores: u32) -> bool {
        node.total_cores > 0 && node.total_cores < min_cores
    }

    /// Why a strict pin's node could never start this ask, by thread count alone, or None. "Never" needs evidence: a node
    /// of unknown size (total_cores 0) may fit, and reserves, bookings and load come and go, so only total_cores under the
    /// ask's least counts. An unpinned or preferred-pin ask still waits, as in gen3 (executors.py _fits leaves CPU to live
    /// admission): a node that joins or grows may take it. placement.refuse_unplaceable false (default true) queues a strict
    /// pin as before. 12-15 03:15Z job_082cc7b83998c66a3d31a791: a strict 64:64 rerun pinned to a 32-thread node waited 29
    /// min on "<node> claims 16 guaranteed ... + 64 exceed capacity 28" until fab-share-check paged it.
    fn unplaceable_cores(&self, snap: &StoreSnapshot, min_cores: u32, max_cores: u32, pin_host: Option<&str>, strict: bool) -> Option<(String, Value)> {
        let node = snap.nodes.get(pin_host.filter(|_| strict)?)?;
        if !Self::too_small(node, min_cores) || !self.live_setting(snap, REFUSE_UNPLACEABLE).and_then(Value::as_bool).unwrap_or(true) { return None; }
        let (host, threads) = (node.host.as_str(), node.total_cores);
        let words = format!("{host} has {threads} threads, under this job's least {min_cores} cores (ask {min_cores}:{max_cores}): a strict pin to it can never start. Ask at most {threads} cores (--cores N, or MIN:MAX with MIN at most {threads}) or pin another node; {REFUSE_UNPLACEABLE} false queues it instead");
        Some((words, json!({ "host": host, "total_cores": threads, "min_cores": min_cores, "max_cores": max_cores, "setting": REFUSE_UNPLACEABLE })))
    }

    /// The first requirement that keeps this ask off every node it may run on, with what each holds of that kind, or None.
    /// Gen3 placement (fabd/executors.py "--require: no node holds it"). Only a node's own inventory denies: one that says
    /// nothing about the kind may hold it, so may one that is down, asleep or held (its word is old; gen3 never counted an unprobed node as
    /// lacking), and an excluded node still counts, since an exclusion can yield.
    fn unplaceable_requires(&self, snap: &StoreSnapshot, req: &SubmitRequest, requires: &[String]) -> Option<(String, Value)> {
        if requires.is_empty() || !self.live_setting(snap, REFUSE_UNPLACEABLE).and_then(Value::as_bool).unwrap_or(true) { return None; }
        let executor = req.extra.get("executor").and_then(Value::as_str);
        let pin = req.pin_host.as_deref().filter(|_| req.strict);
        let lacks = |n: &NodeRecord| requires.iter().filter(|_| n.status == NodeStatus::Online).find(|r| requirements::evidence(n, r) == Evidence::Unsupported);
        let nodes: Vec<&NodeRecord> = snap.nodes.values()
            .filter(|n| pin.map_or_else(|| Self::node_matches_executor(&self.config, n, executor), |p| p == n.host)).collect();
        let first = lacks(nodes.first()?)?;
        if !nodes.iter().all(|n| lacks(n).is_some()) { return None; }
        let held: Vec<String> = nodes.iter().filter_map(|n| {
            let lacked = lacks(n)?;
            let kind = lacked.split_once('=').map_or(lacked.as_str(), |(k, _)| k);
            let has = requirements::held(n, kind);
            let of = if lacked == first { String::new() } else { format!(" of {kind}") };
            Some(format!("{} holds {}{of}", n.host, if has.is_empty() { "none".to_owned() } else { has.join(", ") }))
        }).collect();
        let words = format!("--require {first}: no node holds it, so this job could never start: {}. Ask for one of these, or drop the requirement if the job does not need it; {REFUSE_UNPLACEABLE} false queues it.", held.join("; "));
        Some((words, json!({ "requirement": first, "held": held, "setting": REFUSE_UNPLACEABLE })))
    }

    fn is_executor_local_cfg(config: &FabConfig, exec_id: &str) -> bool {
        if matches!(exec_id, "local" | "local-process") {
            return true;
        }
        config
            .extra
            .get("executors")
            .and_then(Value::as_object)
            .and_then(|m| m.get(exec_id))
            .and_then(|ex| ex.get("driver"))
            .and_then(Value::as_str)
            == Some("local-process")
    }

    fn has_non_local_executor_cfg(config: &FabConfig) -> bool {
        config
            .extra
            .get("executors")
            .and_then(Value::as_object)
            .is_some_and(|m| m.keys().any(|id| !Self::is_executor_local_cfg(config, id)))
    }

    fn configured_default_executor(config: &FabConfig) -> Option<&str> {
        config
            .extra
            .get("default_executor")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    fn effective_target_executor<'a>(config: &'a FabConfig, requested: Option<&'a str>) -> Option<&'a str> {
        requested
            .filter(|s| !s.is_empty())
            .or_else(|| Self::configured_default_executor(config))
    }

    fn is_local_process_node_cfg(config: &FabConfig, node: &NodeRecord) -> bool {
        let Some(execs) = config.extra.get("executors").and_then(Value::as_object) else {
            return false;
        };
        let exec_id = node
            .executor
            .as_deref()
            .or_else(|| (node.host == "local").then_some("local"));
        let Some(id) = exec_id else {
            return false;
        };
        execs
            .get(id)
            .and_then(|ex| ex.get("driver"))
            .and_then(Value::as_str)
            == Some("local-process")
    }

    fn node_is_local_cfg(config: &FabConfig, node: &NodeRecord) -> bool {
        Self::is_local_process_node_cfg(config, node)
            || node.host == "local"
            || node
                .executor
                .as_deref()
                .is_some_and(|e| Self::is_executor_local_cfg(config, e))
    }

    /// Gen3 executor isolation (`fabd/engine.py:1116` `Engine.executor_for`):
    /// a job targeting a non-local executor (e.g. `default_executor = "fab-nodes"`) may only
    /// auto-place onto nodes of that executor, never onto a hub `local` / `local-process` node,
    /// even if a legacy `local` row exists in the store or all remote nodes are held/busy.
    fn node_matches_executor(config: &FabConfig, node: &NodeRecord, requested: Option<&str>) -> bool {
        match Self::effective_target_executor(config, requested) {
            Some(target) if Self::is_executor_local_cfg(config, target) => {
                Self::node_is_local_cfg(config, node) || node.executor.as_deref() == Some(target)
            }
            Some(target) => {
                if Self::node_is_local_cfg(config, node) {
                    return false;
                }
                node.executor.as_deref().is_none_or(|e| e == target)
            }
            None => !(Self::has_non_local_executor_cfg(config) && Self::node_is_local_cfg(config, node)),
        }
    }

    /// Whether `synthetic_local_node()` fallback is permitted when `nodes` is empty.
    fn allows_local_fallback(&self, requested: Option<&str>) -> bool {
        if !self.config.local_fallback_enabled {
            return false;
        }
        match Self::effective_target_executor(&self.config, requested) {
            Some(target) => Self::is_executor_local_cfg(&self.config, target),
            None => !Self::has_non_local_executor_cfg(&self.config),
        }
    }

    /// Whether `node` runs on a configured `local-process` executor (`fabd/executors.py:7447` `LocalProcess`),
    /// which places solely on active local job claims and never gates on host-wide `/proc` idle, pressure, load,
    /// or sibling cgroup weight (gen3 `LocalProcess.place`: "A job alone here always starts, whatever it asks").
    fn is_local_process_node(&self, node: &NodeRecord) -> bool {
        Self::is_local_process_node_cfg(&self.config, node)
    }

    fn local_reserve_threads(&self) -> u32 {
        self.config.extra.get("placement.local_reserve_threads").and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok()).unwrap_or(1)
    }

    /// Whether the end of fab's own jobs on `node` could let the strict pin `job` start there. Test the pin's owner, not the
    /// movable job's, on the node as those jobs' ends would leave it: a drain frees running claims, never outside demand,
    /// another seat's booking, a missing capability or the node's exclusion. gen3 9209da55b8 held for a core or disk short
    /// only ("a known non-core refusal cannot drain the node"); 12-15 a pin short of memory that two servers outside fab
    /// held kept 34 free cores from other work (job_f01a7f452b80e85e8da49042).
    fn pin_can_drain(&self, store: &dyn FabStore, node: &NodeRecord, job: &JobRecord, now: u64) -> bool {
        if Self::too_small(node, job.min_cores) || self.node_unusable(store, node, &job.submitted_by,
            crate::node_drain::canary_of(job), job.min_cores, now).is_some() { return false; }
        if job.exclude_hosts.contains(&node.host)
            || requirements::recorded(&job.extra).iter().any(|r| requirements::evidence(node, r) != Evidence::Supported) { return false; }
        let booking = store.snapshot().bookings.get(&node.host)
            .filter(|b| b.owner != job.submitted_by && b.is_live_at(now) && !b.is_yielded());
        let wanted = self.wanted_cores(&node.host, now);
        let booked = booking.and_then(|b| b.booked_cores()).unwrap_or(0);
        if wanted > 0 || booked > 0 {
            let capacity = if self.is_local_process_node(node) {
                node.total_cores.saturating_sub(self.local_reserve_threads()).max(1)
            } else { self.unbooked_capacity(node, job, self.config.land_reserve_cores_for(&node.host)) };
            if capacity.saturating_sub(wanted).saturating_sub(u32::try_from(booked).unwrap_or(capacity)) < job.min_cores { return false; }
        }
        if node.memory_total_bytes > 0 || node.memory_available_bytes > 0 {
            // Free as the probe read it, and what each fab job there gives back: what it was read to use, else what it asked.
            let asked = |j: &JobRecord| j.extra.get("memory_need_bytes").or_else(|| j.extra.get("memory_ask_bytes")).and_then(Value::as_u64).unwrap_or(0);
            let given_back = store.snapshot().jobs.values()
                .filter(|j| j.state.is_live() && j.job_id != job.job_id && j.assigned_host.as_deref() == Some(node.host.as_str()))
                .fold(0u64, |sum, j| sum.saturating_add(j.extra.get("observed_memory_bytes").and_then(Value::as_u64).unwrap_or_else(|| asked(j))));
            let most = if node.memory_total_bytes > 0 { node.memory_total_bytes } else { u64::MAX };
            let free = if node.memory_available_bytes > 0 { node.memory_available_bytes } else { most };
            let available = free.saturating_add(given_back).min(most)
                .saturating_sub(booking.and_then(|b| b.booked_mem_gb()).unwrap_or(0).saturating_mul(crate::BYTES_PER_GIB));
            let need = asked(job);
            let empty = NodeRunnerClaims::new(self.config.memory_policy.clone());
            if empty.check_memory_admission(&node.host, &job.job_id, need, available, None).is_err() { return false; }
        }
        true
    }

    #[allow(clippy::result_large_err, clippy::too_many_arguments)]
    fn evaluate_node_with_needs(&self, store: &dyn FabStore, node: &NodeRecord, actor: &str, min_cores: u32, max_cores: u32, land_priority: bool, priority: &str, needs: PlacementNeeds<'_>) -> Result<NodeFit, QueueBlocker> {
        let (used, blocking_jobs) = Self::used_cores_on_host(store, &node.host);
        if let Some(mut b) = self.node_unusable(store, node, actor, needs.drain_canary, min_cores, now_ms()) {
            b.blocking_jobs = blocking_jobs;
            return Err(b);
        }
        let (mut booked_cores, mut booked_by_anyone) = (0u32, 0u32);
        let mut booked_mem_gb = 0u64;
        let mut booked_mem_owner = None;
        if let Some(booking) = store.snapshot().bookings.get(&node.host).filter(|b| b.is_live_at(now_ms()) && !b.is_yielded()) {
            booked_by_anyone = booking.booked_cores().map_or(0, |c| u32::try_from(c).unwrap_or(node.total_cores));
            if booking.owner != actor {
                // A whole booking (no cores, no memory) refused in node_unusable above.
                booked_cores = booked_by_anyone;
                if let Some(m) = booking.booked_mem_gb() { booked_mem_gb = m; booked_mem_owner = Some(booking.owner.clone()); }
            }
        }
        let now = now_ms();
        let pin_hold = match needs.pin { PinSide::Beside(h) => Some(h), _ => None };
        let kept = pin_hold.map_or(0, |h| h.cores);
        let (mut borrowed, mut borrowed_least) = (BTreeMap::new(), false);
        let is_reserve = self.takes_land_reserve(land_priority, priority, needs.land_work);
        let local_process = self.is_local_process_node(node);
        // Only inventory hosts hold cores. A generic wake label cannot reserve the synthetic local fallback.
        let wanted = if store.snapshot().nodes.contains_key(&node.host) { self.wanted_cores(&node.host, now) } else { 0 };
        let (free, short_reason) = if local_process {
            // Gen3 `LocalProcess.place()` (fabd/executors.py:7491-7519): only active claims on this
            // local-process executor gate admission. An outside hold, like a booking, rules out the solo exception.
            let (free, local_reserve) = if used == 0 && booked_cores == 0 && wanted == 0 && kept == 0 {
                (node.total_cores.max(min_cores), 0)
            } else {
                let local_reserve = self.local_reserve_threads();
                let capacity = node.total_cores.saturating_sub(local_reserve).max(1).saturating_sub(booked_cores);
                let avail = capacity.saturating_sub(used).saturating_sub(wanted).saturating_sub(kept);
                if avail < min_cores {
                    if let Some(h) = pin_hold { return Err(h.cores_refusal(&node.host, avail, min_cores, blocking_jobs)); }
                    if wanted > 0 {
                        return Err(QueueBlocker::for_want(&node.host, wanted, avail, min_cores, blocking_jobs));
                    }
                    let reason = if booked_cores > 0
                        && node.total_cores.saturating_sub(local_reserve).max(1).saturating_sub(used) >= min_cores
                    {
                        format!("{} booked cores leave {avail} free, under ask {min_cores}", node.host)
                    } else {
                        "insufficient_cores".to_owned()
                    };
                    let mut b = QueueBlocker::for_node(reason, &node.host, min_cores, avail, blocking_jobs);
                    b.cores_short = true;
                    b.finish_capacity = max_cores.min(if booked_cores == 0 { node.total_cores } else { capacity });
                    return Err(b);
                }
                (avail, local_reserve)
            };
            let short_reason = (free < max_cores).then(|| format!(
                "{} local-process admission left {free} cores ({used} claimed, {local_reserve} reserved, {booked_cores} booked, {wanted} wanted)", node.host,
            ));
            (free, short_reason)
        } else {
            if let (Some(fab_w), Some(sib_w)) = (node.fab_slice_cpu_weight, node.sibling_max_cpu_weight) {
                if fab_w < sib_w {
                    return Err(QueueBlocker::for_node(format!("cpu_weight_drift: fab_slice={fab_w} < sibling_max={sib_w}"), &node.host, min_cores, 0, blocking_jobs));
                }
            }
            // A remote node's idle is its probe's CPU window (probe.rs IDLE_WINDOW_KEY): it stretches and bounds claims as
            // gen3's did, and like gen3's never refuses the node outright for a busy or pressured reading (executors.py: "A
            // slow or pressured node ranks lower; it is never refused for that"); the measured gate stays the local sensors'.
            let window = node.extra.contains_key(crate::probe::IDLE_WINDOW_KEY);
            let fresh = match Self::reading_age(&self.config, node, now) {
                Ok(age) => Some(age),
                Err(why) if self.config.measured_gate_enabled && !window && node.measured_at_ms.is_some() => {
                    return Err(QueueBlocker::for_node(format!("reading_unknown: {why}"), &node.host, min_cores, 0, blocking_jobs));
                }
                Err(_) => None,
            };
            // Fab placement rebuild wave 2 B (journal 2026-12-14-fab-placement-rebuild-design.md): one admission rule on every
            // node. Claims split in two. A guaranteed claim is a job's least, or its whole grant when it holds it whole (a
            // quiet, exact or width-protected job; a land gate's least up to placement.gate_min_cores: JobEngine::guaranteed_of);
            // guaranteed claims never pass the node's capacity, whatever its idle reads. The rest of an elastic grant is
            // admitted by what is free: the node's measured free threads (its /proc/stat window less its reserve, bookings,
            // wants and the starts the window does not show yet, counted once) above placement.admit_idle_floor_pct, times
            // placement.admit_overcommit_max. A whole ask takes its cores from the guaranteed room and the measured free
            // threads. With no fresh reading, a stall past placement.admit_io_pressure_max_pct or placement.admit_by_measured
            // off, every grant counts whole against capacity. Replaced placement.stretch_exact_asks, overcommit_kinds and
            // grant_within_load, and the claim-only learned use (12-13 placement audit, D2). Free is the reading less what
            // fab's own jobs burst past their grants (burst_given_back), but for a quiet ask, whose cores must be idle and
            // not only yielding (the calm gates, busy_per_thread, read the raw load for the same reason), and for a whole
            // ask while job.weight_by_claim is off: its weight then follows no claim and need not win those cores.
            let granted = used;
            let threads = f64::from(node.total_cores);
            let whole = !needs.elastic || land_priority || needs.land_work || needs.quiet || needs.gate;
            let busy = fresh.and(node.measured_idle_pct).filter(|p| p.is_finite()).map(|idle| (100.0 - idle.clamp(0.0, 100.0)) / 100.0 * threads);
            let back = busy.filter(|_| !needs.quiet && (!whole || self.cpu_share.weight_by_claim))
                .map_or(BurstBack::default(), |b| self.burst_given_back(store.snapshot(), &node.host, node.measured_at_ms, b, needs.exclude_key, now));
            let busy_words = busy.map_or(String::new(), |b| if back.cores > 0.0 {
                format!("{b:.1} busy ({:.1} of it fab's own jobs past their grants, given back by CPUWeight)", back.cores)
            } else { format!("{b:.1} busy") });
            if let (true, false, Some(age_ms)) = (self.config.measured_gate_enabled, window, fresh) {
                if let Some(idle) = node.measured_idle_pct.filter(|&idle| idle + 100.0 * back.cores / threads.max(1.0) < self.config.min_measured_idle_pct) {
                    let given = if back.cores > 0.0 { format!(", {busy_words}") } else { String::new() };
                    return Err(QueueBlocker::for_node(format!("measured_busy: idle={idle:.1}% (<{:.1}%), age={age_ms}ms{given}", self.config.min_measured_idle_pct), &node.host, min_cores, 0, blocking_jobs));
                }
                if let Some(pressure) = node.cpu_pressure_some_pct.filter(|&p| p > self.config.max_cpu_pressure_some_pct) {
                    return Err(QueueBlocker::for_node(format!("measured_busy: cpu_pressure_some={pressure:.1}% (>{:.1}%), age={age_ms}ms", self.config.max_cpu_pressure_some_pct), &node.host, min_cores, 0, blocking_jobs));
                }
            }
            // A node whose walls read slow is never refused for it: its measured speed scales its rank (place_among's
            // `work`), as gen3 ranks it (executors.py: "A slow or pressured node ranks lower; it is never refused for that",
            // task/11918). The measured_slow refusal (placement.max_wall_ratio) kept a node it refused from ever recording
            // the wall that would clear it.
            let is_scheduler_host = self.config.effective_scheduler_host() == Some(node.host.as_str())
                || (node.host == "local" && store.snapshot().nodes.is_empty());
            let sched_reserve = if is_scheduler_host { self.config.effective_scheduler_reserve().min(node.total_cores) } else { 0 };
            // gen3 executors.py `_claim_capacity`: a node's cpus less its reserve_threads (the inventory's reserve.threads plus
            // the scheduler's own threads on its host). 12-11: gen5 dropped the inventory's part, so one node granted 128 of its
            // 128 threads against gen3's 124 and another 48 against 23.
            let node_reserve = Self::node_reserve_threads(node).min(node.total_cores);
            // What admission counts as used: the reading less the bursts given back.
            let load = busy.map(|b| b - back.cores);
            let uncovered = Self::uncovered_cores(store.snapshot(), &node.host, node.measured_at_ms, needs.exclude_key);
            let stall_bar = self.stall_bar(store.snapshot());
            let stalls: Vec<String> = [("I/O", node.io_pressure_full_pct), ("memory", node.memory_pressure_full_pct)].into_iter()
                .filter_map(|(name, pct)| pct.filter(|p| *p > stall_bar).map(|p| format!("{name} pressure {p:.3}%"))).collect();
            let snap = store.snapshot();
            let by_claims = if !self.admit_by_measured(snap) {
                Some("placement.admit_by_measured is off".to_owned())
            } else if busy.is_none() {
                Some("no fresh measured idle".to_owned())
            } else if !stalls.is_empty() {
                Some(format!("{} is past placement.admit_io_pressure_max_pct {stall_bar}", stalls.join(" and ")))
            } else { None };
            // What the land reserve holds against this job: what land and p0 work does not use of it, grown to the least of a
            // land or p0 job waiting short here (new work, so nothing running answers for it).
            let land_hold = if is_reserve { 0 } else { self.land_hold_on(&node.host, needs.exclude_key) };
            let (land_unused, land_held) = if is_reserve { (0, 0) } else { self.land_reserve_unused(snap, &node.host, needs.exclude_key, by_claims.is_some()) };
            let land_reserve = land_unused.max(land_hold).min(node.total_cores);
            // Wave 2 C (crate::reserves): every reserve on the node lends its idle part. The disk guard (the inventory's
            // reserve.threads) holds no CPU while the node's I/O reads calm, for any job. The land reserve, a core booking
            // and a game hold lend only to work that gives them back (a borrower: elastic above its least, restartable for
            // its least too), and the land reserve none while a land job waits short on this node. A game hold no longer
            // fences the node: its threads are lent, at most the game record's lend_share (placement.reserves), as the player leaves them idle.
            let policy = crate::reserves::Policy::read(&store.snapshot().settings, &self.config.extra);
            // The holder's own jobs too: the hold is the player's, whoever set it (the game-mode read 87bfae81, F4).
            let game = policy.lend && store.snapshot().node_holds.get(&node.host)
                .is_some_and(|h| crate::node_drain::live(h, now) && policy.is_game_hold(h));
            let borrower = policy.lend && !is_reserve && priority != "p0" && !needs.quiet && !needs.gate && (needs.elastic || needs.restartable);
            let disk_calm = node.io_pressure_full_pct.is_some_and(|p| p.is_finite() && p <= stall_bar);
            let threads_lent = if disk_calm { crate::reserves::lendable(node_reserve, 0.0, policy.share(crate::reserves::Kind::Threads)) } else { 0 };
            let outside = busy.map(|b| (b - self.fab_busy_on_host(store.snapshot(), &node.host, |_| false)).max(0.0));
            // What of a core booking and a want (`fab want`) the work they are for, which fab does not run, already uses: the
            // reading holds it, so the measured side keeps only the rest (gen3 afe5ba6c42 _node_headroom; the rest too, since
            // admission here goes by the reading and an elastic job is guaranteed only its least: work that has not started
            // must find its cores idle). A job the reading saw but fab has not sampled counts at its claim, so its load is
            // never taken for that work's. The booking's run comes first, whoever asks; the want gets the load past it.
            let held_busy = busy.filter(|_| booked_by_anyone > 0 || wanted > 0).map_or(0.0, |b| (b - self.fab_busy_on_host(store.snapshot(), &node.host,
                |j| node.measured_at_ms.is_none_or(|at| !Self::uncovered_start(store.snapshot(), j, at)))).max(0.0));
            let booking_busy = held_busy.min(f64::from(booked_by_anyone));
            let want_busy = (held_busy - booking_busy).min(f64::from(wanted));
            let (land_lent, booking_lent, game_lent) = if borrower {
                let land = if land_hold == 0 {
                    crate::reserves::lendable(self.config.land_reserve_cores_for(&node.host), f64::from(land_held), policy.share(crate::reserves::Kind::Land)).min(land_reserve)
                } else { 0 };
                let owner_claims = store.snapshot().bookings.get(&node.host).map_or(0, |b| Self::claims_of(store.snapshot(), &node.host, &b.owner));
                let booking = outside.map_or(0, |o| crate::reserves::lendable(booked_cores, o + f64::from(owner_claims), policy.share(crate::reserves::Kind::Booking)));
                let game_cap = if game { outside.map_or(0, |o| crate::reserves::lendable(node.total_cores, o, policy.share(crate::reserves::Kind::Game))) } else { 0 };
                (land, booking, game_cap)
            } else { (0, 0, 0) };
            // A project's floor here (placement.reserves project record) holds against every job but its owner's; it lends its idle part to
            // any work that gives it back (land work included), and nothing new while one of its owner's jobs waits here.
            let floors: Vec<crate::reserves::ProjectReserve> = policy.floors().iter()
                .filter(|r| r.host == node.host && !needs.finish.is_some_and(|f| r.owns(f.project))).cloned().collect();
            // A floor holds only what its owner does not use there (the game-mode read 3a17c977, P2; codex 749fd0da89):
            // admission already charges the owner's work. An elastic grant above its guaranteed width cannot discharge a
            // guaranteed floor.
            let mut project_cores = 0u32;
            let mut project_lent = 0u32;
            let mut floors_left: Vec<(String, u32)> = Vec::with_capacity(floors.len());
            let mut floors_lent: Vec<u32> = Vec::with_capacity(floors.len());
            for r in &floors {
                let (held, guaranteed) = self.project_claims_on_host(snap, &node.host, r, needs.exclude_key);
                let counted = if by_claims.is_some() { held } else { guaranteed };
                let left = r.cores.saturating_sub(counted);
                project_cores = project_cores.saturating_add(left).min(node.total_cores);
                floors_left.push((r.project.clone(), left));
                floors_lent.push(0);
                if policy.lend && !needs.quiet && !needs.gate && (needs.elastic || needs.restartable) && !self.project_waits_on(&node.host, r) {
                    let loan = crate::reserves::lendable(r.cores, f64::from(held), policy.floor_share(r));
                    project_lent = project_lent.saturating_add(loan).min(project_cores);
                    if let Some(lent) = floors_lent.last_mut() { *lent = loan; }
                }
            }
            let sched_and_guard = node_reserve.saturating_sub(threads_lent).saturating_add(sched_reserve).min(node.total_cores);
            let own_reserve = sched_and_guard;
            // The cores kept for waiting pins: those of a pin that starts on a reserve here are part of that reserve.
            let booking_owner = store.snapshot().bookings.get(&node.host).map(|b| (b.owner.as_str(), booked_cores));
            let pins = pin_hold.map_or_else(PinsWithin::default, |h| h.within(land_reserve, booking_owner, &floors_left));
            // A waiting strict pin may borrow nothing it starts on, so every reserve here is already out of its room, and
            // the borrowers inside those reserves are too. Charged again as claims, they would keep it out for as long as
            // new ones came (12-15: the rest of its node stays lent while it waits).
            let loan = if matches!(needs.pin, PinSide::Aged) {
                let charged = land_reserve.saturating_sub(sched_and_guard).saturating_add(booked_cores).saturating_add(project_cores);
                self.on_loan(snap, node, needs.exclude_key, charged, |k| match k {
                    crate::reserves::Kind::Land => land_reserve > 0,
                    crate::reserves::Kind::Booking => booked_cores > 0,
                    crate::reserves::Kind::Project => project_cores > 0,
                    _ => false,
                })
            } else { OnLoan::default() };
            // What is lent already is not lent to the pin again.
            let (land_lent, booking_lent, project_lent) = if loan.claimed > 0 { (0, 0, 0) } else { (land_lent, booking_lent, project_lent) };
            let granted = granted.saturating_sub(loan.claimed);
            // The node's claim capacity and free threads with (lent) or without the reserves' loans; a game hold caps every
            // claim on the node at what it lends (none, for work that cannot give it back).
            let room_of = |land_lent: u32, booking_lent: u32, project_lent: u32, game_cap: Option<u32>| {
                // A pin on a reserve finds its least there whatever the reserve lends or its owner's outside work fills; the
                // land reserve overlaps the guard, which a land pin leaves free too.
                let land_pins = if pins.land > 0 { sched_and_guard.saturating_add(pins.land) } else { 0 };
                let keep = sched_and_guard.max(land_reserve.saturating_sub(land_lent)).max(land_pins).min(node.total_cores);
                let pins_past_floors: u32 = floors_left.iter().zip(&floors_lent).zip(&pins.floors)
                    .map(|(((_, left), lent), pin)| pin.saturating_sub(left.saturating_sub(if project_lent > 0 { *lent } else { 0 }))).sum();
                let floors_hold = project_cores.saturating_sub(project_lent).saturating_add(pins_past_floors);
                let booked = booked_cores.saturating_sub(booking_lent).max(pins.booking).saturating_add(floors_hold).saturating_add(pins.rest);
                let mut schedulable = node.total_cores.saturating_sub(keep).saturating_sub(booked).saturating_sub(wanted);
                if let Some(cap) = game_cap { schedulable = schedulable.min(cap); }
                let idle_booked = (f64::from(booked_cores) - booking_busy - f64::from(booking_lent)).max(f64::from(pins.booking));
                // A borrower's load is credited only against cores this side still keeps for the reserves it borrows from.
                let on_loan_busy = loan.busy.min(f64::from(keep.saturating_sub(sched_and_guard)) + idle_booked + f64::from(floors_hold));
                let free = load.map(|b| (threads - f64::from(keep) - idle_booked - f64::from(floors_hold) - f64::from(pins.rest) - (f64::from(wanted) - want_busy) - b - uncovered + on_loan_busy).max(0.0));
                (keep, schedulable, free)
            };
            let (keep, schedulable, measured_free) = room_of(land_lent, booking_lent, project_lent, game.then_some(game_lent));
            // A want protects actual grant room, not measured idle. Refuse before the measured side, and do not turn
            // outside demand into a reclaim/preemption target: the jobs already running finish normally.
            if wanted > 0 && schedulable.saturating_sub(granted) < min_cores {
                let avail = schedulable.saturating_sub(granted);
                if let Some(h) = pin_hold { return Err(h.cores_refusal(&node.host, avail, min_cores, blocking_jobs)); }
                return Err(QueueBlocker::for_want(&node.host, wanted, avail, min_cores, blocking_jobs));
            }
            let guaranteed = self.guaranteed_on_host(store.snapshot(), &node.host, needs.exclude_key).saturating_sub(loan.least);
            // Beside a pin's hold nothing is admitted past the measured free threads: they would be the pin's.
            let overcommit = if kept > 0 { 1.0 } else { self.config.admit_overcommit_max };
            let credit = if whole { (f64::from(self.reclaimed_for(needs.exclude_key, &node.host)) - back.shrunk).max(0.0) } else { 0.0 };
            let admit = |keep: u32, schedulable: u32, measured_free: Option<f64>, game_cap: Option<u32>| -> (u32, f64) {
                match (&by_claims, measured_free) {
                    // The cores outranked grants gave back for it count as free, within what placement.admit_overcommit_max
                    // lets the reading admit (free x the bound): their scopes weigh their least, so the reading never shows them.
                    (None, Some(free)) if whole => (guaranteed, f64::from(schedulable.saturating_sub(guaranteed))
                        .min((free + credit).min(free * overcommit).max(free))),
                    (None, Some(free)) => {
                        let floor = (self.config.admit_idle_floor_pct / 100.0 * threads - f64::from(keep)).max(0.0);
                        // guaranteed_of protects min(grant, max(least, release floor)). If even that
                        // floor will not fit, only lend up to the remaining guaranteed room.
                        let left = schedulable.saturating_sub(guaranteed);
                        let cap = if left < min_cores.max(self.config.grant_policy.grant_release_floor_cores) { left } else { schedulable };
                        // Under a game hold every fab claim on the node stays within what it lends.
                        let cap = game_cap.map_or(cap, |g| cap.min(g.saturating_sub(granted)));
                        let room = ((free - floor).max(0.0) * overcommit).min(f64::from(cap));
                        (guaranteed, room)
                    }
                    _ => (granted, measured_free.map_or(f64::from(schedulable.saturating_sub(granted)), |free| free.min(f64::from(schedulable.saturating_sub(granted))))),
                }
            };
            let (counted, free_f) = admit(keep, schedulable, measured_free, game.then_some(game_lent));
            let mut avail = (free_f + 1e-9).floor().max(0.0) as u32;
            // What the loans added: the grant past what the node holds without them is borrowed. A job whose guaranteed least
            // (its least, at least job.grant_release_floor_cores: what admission counts as guaranteed, so what no shrink gives
            // back) needs a loan borrows only when fab may stop it (needs.restartable); one that may only shrink borrows above
            // it (codex b602e73e: a pinned 2:8 beside 2 free outside the reserve and a release floor of 4 took 8).
            if land_lent + booking_lent + project_lent + game_lent > 0 {
                // A game caps the entire grant, including any cores also lent by land, a project floor or a booking.
                // Measure those loans against the same game cap; they cannot hide the game loan.
                let cap = game.then_some(game_lent);
                let (keep0, schedulable0, free0) = room_of(0, 0, 0, cap);
                let base = (admit(keep0, schedulable0, free0, cap).1 + 1e-9).floor().max(0.0) as u32;
                let avail0 = if game { 0 } else { base };
                let protected = min_cores.max(self.config.grant_policy.grant_release_floor_cores);
                if avail0 < protected && !needs.restartable { avail = avail.min(avail0); }
                let cores = avail.min(max_cores);
                if avail >= min_cores && cores > avail0 {
                    borrowed = crate::reserves::attribute(cores.saturating_sub(base), &[
                        (crate::reserves::Kind::Land, land_lent), (crate::reserves::Kind::Project, project_lent),
                        (crate::reserves::Kind::Booking, booking_lent),
                    ]);
                    if game { borrowed.insert(crate::reserves::Kind::Game, cores); }
                    borrowed_least = avail0 < protected;
                }
            }
            // The cores admission counts as used by the reading, and the starts it does not show yet: the claim side's
            // measured twin, for the refusal's words.
            let measured_used = load.map_or(0, |b| ((b + uncovered).max(0.0) - 1e-9).max(0.0).ceil() as u32);
            let effective_used = counted.max(measured_used);
            if avail < min_cores {
                if let Some(h) = pin_hold { return Err(h.cores_refusal(&node.host, avail, min_cores, blocking_jobs)); }
                let project_words = || {
                    let owners: Vec<String> = floors.iter().map(|r| format!("{} {}", r.project, r.cores)).collect();
                    format!("project_reserve: {} keeps {} cores for {} (placement.reserves project record), lent {project_lent} now to work that can give them back", node.host, project_cores, owners.join(", "))
                };
                let land_words = || if !borrower {
                    format!("land_reserve: {} keeps {land_reserve} cores for land and p0 work (fab.land_reserve), lent only to work that can give them back (an elastic grant above its least, or work fab may stop)", node.host)
                } else if land_hold > 0 {
                    format!("land_reserve: {} keeps {land_reserve} cores for a land or p0 job waiting on them (crate::reserves)", node.host)
                } else {
                    format!("land_reserve: {} lends {land_lent} of its {land_reserve} land-reserve cores (land work holds the rest); this job's least is not lent to work fab may not stop", node.host)
                };
                // The cores each of the three holds here takes from this job; the land reserve's, past the guard it overlaps.
                let (booking_holds, project_holds, land_holds) = (booked_cores.saturating_sub(booking_lent), project_cores.saturating_sub(project_lent), keep.saturating_sub(own_reserve));
                let over_claims = counted.saturating_add(min_cores) > schedulable;
                let reason = if game {
                    format!("{} is in game mode (a game hold): it lends the idle part of its threads, at most the game record's lend_share (placement.reserves) {} of them ({game_lent} now), only to work fab may stop, and gives them back within the game record's yield_s (placement.reserves) {}: {avail} free for this job, under ask {min_cores}",
                        node.host, policy.share(crate::reserves::Kind::Game), policy.yield_s(crate::reserves::Kind::Game))
                } else if booked_cores > 0 && node.total_cores.saturating_sub(keep).saturating_sub(effective_used) >= min_cores {
                    // The largest hold is the limit to name: a booking of 1 core hid a land reserve of 8 (12-15).
                    if project_holds > booking_holds && project_holds >= land_holds { project_words() }
                    else if land_holds > booking_holds { land_words() }
                    else { format!("{} booked cores leave {avail} free, under ask {min_cores}", node.host) }
                } else if node_reserve > threads_lent && node.total_cores.saturating_sub(sched_reserve.max(land_reserve)).saturating_sub(effective_used) >= min_cores {
                    format!("{} keeps {} reserve threads (inventory reserve.threads, a disk-load guard held while its I/O stall reads past placement.admit_io_pressure_max_pct {stall_bar} or unread): {avail} free, under ask {min_cores}", node.host, node_reserve - threads_lent)
                } else if sched_reserve > 0 && node.total_cores.saturating_sub(effective_used) >= min_cores && node.total_cores.saturating_sub(sched_reserve).saturating_sub(effective_used) < min_cores {
                    format!("scheduler_reserve: {sched_reserve} threads reserved for scheduler on {}", node.host)
                } else if project_cores > project_lent && node.total_cores.saturating_sub(counted).saturating_sub(keep).saturating_sub(booked_cores) >= min_cores {
                    project_words()
                } else if land_reserve > land_lent && node.total_cores.saturating_sub(counted).saturating_sub(own_reserve) >= min_cores {
                    land_words()
                } else if over_claims {
                    let words = match (&by_claims, whole) {
                        (Some(why), _) => format!("{granted} claimed (every grant whole: {why})"),
                        (None, true) => format!("{guaranteed} guaranteed (an exact, quiet or land ask takes its grant from the guaranteed room)"),
                        (None, false) => format!("{guaranteed} guaranteed (each elastic grant's least, each whole one's grant)"),
                    };
                    format!("{} claims {words} + {min_cores} exceed capacity {schedulable}", node.host)
                } else if let (None, false, Some(free)) = (&by_claims, whole, measured_free) {
                    format!("node_loaded: {} reads {busy_words} and {uncovered:.1} starting of {} threads: {free:.3} free less the {}% floor, x placement.admit_overcommit_max {} leaves {avail}, under the min {min_cores} of ask {max_cores}",
                        node.host, node.total_cores, self.config.admit_idle_floor_pct, self.config.admit_overcommit_max)
                } else if let Some(free) = measured_free {
                    format!("node_loaded: {} reads {busy_words} and {uncovered:.1} starting of {} threads: {free:.3} free, under the min {min_cores} of ask {max_cores}", node.host, node.total_cores)
                } else {
                    "insufficient_cores".to_owned()
                };
                let mut b = QueueBlocker::for_node(reason, &node.host, min_cores, avail, blocking_jobs);
                b.cores_short = true;
                b.finish_capacity = max_cores.min(schedulable);
                // Shrinking claims cannot fix measured load, a reservation larger than the node, or a busy start.
                if schedulable >= min_cores && measured_free.is_none_or(|p| p + 1e-9 >= f64::from(min_cores)) && counted > schedulable - min_cores {
                    b.deficit = counted - (schedulable - min_cores);
                    if by_claims.is_some() { b.grant_debt.insert(node.host.clone()); }
                }
                // What a reclaim of outranked elastic grants makes admission accept. Counting every grant whole, the whole
                // short (a shrink lowers the claims and the starts the reading does not show yet). By the reading, only when
                // guaranteed room already fits (a shrink toward an elastic grant's least never lowers `guaranteed_of`): for
                // an exact (whole) ask whose free reading covers it within placement.admit_overcommit_max, its whole short
                // (the admit arm credits seen grants and unseen starts lower `uncovered`); otherwise only the part those
                // unshown starts hold (`reclaim_uncovered_only`, never shrinking grants the reading already saw).
                let short = min_cores.saturating_sub(avail).max(b.deficit);
                (b.reclaim, b.reclaim_uncovered_only) = match (&by_claims, measured_free) {
                    (Some(_), _) | (None, None) => (short, false),
                    (None, Some(free)) if whole && schedulable.saturating_sub(guaranteed) >= min_cores
                        && free * self.config.admit_overcommit_max + 1e-9 >= f64::from(min_cores) => (short, false),
                    (None, Some(_)) if schedulable.saturating_sub(guaranteed) >= min_cores => {
                        let unc = short.min((uncovered.max(0.0) + 1e-9).floor() as u32);
                        (unc, unc > 0)
                    }
                    (None, Some(_)) => (0, false),
                };
                return Err(b);
            }
            let short_reason = (avail < max_cores).then(|| match (&by_claims, measured_free) {
                (None, Some(free)) => format!(
                    "{} had {avail} free by what is free: {} threads, {busy_words}, {uncovered:.1} starting, {} reserved (inventory reserve.threads {node_reserve}, scheduler {sched_reserve}, land reserve {land_reserve}), {booked_cores} booked ({booking_busy:.1} of it busy already), {wanted} wanted ({want_busy:.1} of it busy already): {free:.3} free{}",
                    node.host, node.total_cores, keep,
                    if whole { format!(", {guaranteed} of capacity {schedulable} guaranteed") } else { format!(" above the {}% floor, x placement.admit_overcommit_max {}", self.config.admit_idle_floor_pct, self.config.admit_overcommit_max) },
                ),
                _ => format!(
                    "{} had {avail} free by its claims: {granted} claimed by other jobs of a claim capacity {schedulable} ({} threads less inventory reserve.threads {node_reserve}, scheduler {sched_reserve}, land reserve {land_reserve}, booked {booked_cores}, wanted {wanted}){}",
                    node.host, node.total_cores, by_claims.as_deref().map_or(String::new(), |why| format!(": {why}")),
                ),
            });
            (avail, short_reason.map(|why| pin_hold.map_or_else(|| why.clone(), |h| format!("{why}, beside {} cores {}", h.cores, h.for_whom()))))
        };
        if node.memory_total_bytes > 0 || node.memory_available_bytes > 0 {
            let reserve_ram = node.extra.get("reserve_ram_gb").and_then(Value::as_f64)
                .filter(|f| f.is_finite() && *f > 0.0).map_or(0, |gb| (gb * crate::BYTES_PER_GIB as f64) as u64);
            let slice_budget = node.memory_slice_max_bytes.or_else(|| {
                node_runner::memory_budget_bytes(node.memory_total_bytes, self.config.compute_memory_percent, reserve_ram)
            });
            let base_avail = if node.memory_available_bytes > 0 { node.memory_available_bytes } else { node.memory_total_bytes };
            // A booking is a reservation against free headroom, not just a cap against total RAM. The node
            // probe does not attribute usage to the booking holder, so keep the full reservation while it is live.
            let effective_avail = base_avail.saturating_sub(booked_mem_gb.saturating_mul(crate::BYTES_PER_GIB));
            let mem_res = self.memory_claims.lock().map_or_else(
                |_| Err("memory claims lock poisoned".to_owned()),
                |claims| if needs.mem_need > needs.mem_ask {
                    claims.check_memory_admission_with_need(&node.host, needs.exclude_key, needs.mem_ask, needs.mem_need, needs.mem_family, effective_avail, slice_budget)
                } else {
                    claims.check_memory_admission(&node.host, needs.exclude_key, needs.mem_need, effective_avail, slice_budget)
                }.map(|_| ()),
            );
            if let Err(msg) = mem_res {
                if let Some(owner) = booked_mem_owner.as_deref().filter(|_| effective_avail < base_avail) {
                    let outside_gb = effective_avail / crate::BYTES_PER_GIB;
                    return Err(QueueBlocker::for_node(
                        format!("memory_admission: {} has {outside_gb} GB outside the {booked_mem_gb} GB memory booking held by {owner}, under this job's ask ({msg})", node.host),
                        &node.host, min_cores, 0, blocking_jobs,
                    ));
                }
                return Err(QueueBlocker::for_node(format!("memory_admission: {msg}"), &node.host, min_cores, 0, blocking_jobs));
            }
        }
        let needs = needs.on_host(&node.host);
        // Fail closed: a node whose last probe answered without reading its hot disk is refused, never judged on the
        // inventory's static disk_free_gb (probe.rs DISK_UNREAD_KEY).
        if node.extra.get(crate::probe::DISK_UNREAD_KEY).and_then(Value::as_bool) == Some(true) {
            return Err(QueueBlocker::for_node(format!("disk_unread: {}'s last probe read no free space on its hot disk, so its disk is unknown", node.host), &node.host, min_cores, free, blocking_jobs));
        }
        if node.disk_total_bytes > 0 {
            let disk_free = node.disk_total_bytes.saturating_sub(node.disk_used_bytes);
            let disk_mb = disk_free / compiler_use::MIB;
            let dp = self.disk_policy.lock().map(|g| g.clone()).unwrap_or_else(|_| self.config.disk_policy.clone());
            let (min_free_gb, expected_disk_gb) = (self.config.node_min_free_gb, dp.expected_disk_gb);
            let floor_mb = min_free_gb.saturating_add(expected_disk_gb).saturating_mul(1024);
            let disk_keep = min_free_gb.saturating_mul(crate::BYTES_PER_GIB).saturating_add(dp.admission_reserve_bytes);
            let ask_mb = needs.scratch_need.saturating_add(disk_keep).div_ceil(compiler_use::MIB);
            let need_mb = needs.scratch_need.div_ceil(compiler_use::MIB);
            let words = if let Some(w) = needs.warm_on(&node.host) {
                format!("scratch need (its room and growth over {})", slot_words(w))
            } else if needs.scratch_unseen && needs.scratch_need > needs.scratch_ask {
                format!("scratch need (node.expected_disk_gb: its kind has no figure in the scratch book, {SCRATCH_UNSEEN_FLOOR})")
            } else {
                compiler_use::need_words(Metric::ScratchBytes, needs.scratch_ask, needs.scratch_need, needs.scratch_family)
            };
            if disk_mb < floor_mb || disk_mb < ask_mb {
                let bar = if disk_mb < floor_mb {
                    format!("the {floor_mb} MB placement floor (node.min_free_gb {min_free_gb} + node.expected_disk_gb {expected_disk_gb})")
                } else {
                    format!("this job's {need_mb} MB {words} + node.min_free_gb {min_free_gb} + storage.admission_reserve_bytes")
                };
                let mut b = QueueBlocker::for_node(format!("disk_blocked: {} has {disk_mb} MB free on its hot disk, under {bar}", node.host), &node.host, min_cores, free, blocking_jobs);
                b.disk_refusal = Some(self.build_disk_refusal(store, &node.host, disk_free, &needs, disk_keep, min_free_gb, &dp, now).0);
                return Err(b);
            }
            let (live_disk_claims, reserve_disk_claims, disk_claimers) = self.disk_claims_summary(store, &node.host, needs.exclude_key, now);
            // Only work that does not take the reserve is held back by it (land_disk_reserve_on sizes it).
            let land_reserve = if is_reserve { LandDiskReserve::default() } else { self.land_disk_reserve_on(&node.host, node.disk_total_bytes, disk_keep) };
            let land_disk_reserve = land_reserve.bytes;
            let effective_disk_reserve = land_disk_reserve.saturating_sub(reserve_disk_claims);
            let base_required = needs.scratch_need.saturating_add(live_disk_claims).saturating_add(disk_keep);
            if live_disk_claims > 0 && disk_free < base_required {
                let claimed_mb = live_disk_claims.div_ceil(compiler_use::MIB);
                let noun = if disk_claimers == 1 { "job" } else { "jobs" };
                let (rec, src_note) = self.build_disk_refusal(store, &node.host, disk_free, &needs, disk_keep, min_free_gb, &dp, now);
                let mut b = QueueBlocker::for_node(format!(
                    "disk_blocked: {} has {disk_mb} MB free on its hot disk, under this job's {need_mb} MB {words} + {claimed_mb} MB claimed by {disk_claimers} starting or running {noun} (placement.disk_claims) + node.min_free_gb {min_free_gb} + storage.admission_reserve_bytes{src_note}",
                    node.host
                ), &node.host, min_cores, free, blocking_jobs);
                b.disk_refusal = Some(rec);
                return Err(b);
            }
            let required = base_required.saturating_add(effective_disk_reserve);
            if disk_free < required {
                // Keep the stable blocker key via `<rule>: <host> ...` (pass_overs::rule_key). Report the exact
                // admission operands; the reserve's running jobs already count in live_disk_claims, so only the
                // unspent reserve is added to the bar.
                let (mut rec, src_note) = self.build_disk_refusal(store, &node.host, disk_free, &needs, disk_keep, min_free_gb, &dp, now);
                if let Some(obj) = rec.as_object_mut() {
                    obj.insert("land_reserve_bytes".to_owned(), json!(land_disk_reserve));
                    obj.insert("land_reserve_claimed_bytes".to_owned(), json!(reserve_disk_claims));
                    obj.insert("land_reserve_remaining_bytes".to_owned(), json!(effective_disk_reserve));
                    obj.insert("land_reserve_ceiling_bytes".to_owned(), json!(land_reserve.ceiling));
                    obj.insert("land_reserve_half_above_floor_bytes".to_owned(), json!(land_reserve.half_above_floor));
                    obj.insert("land_reserve_book_bytes".to_owned(), json!(land_reserve.book.as_ref().map(|(b, _)| *b)));
                    obj.insert("land_reserve_book_kind".to_owned(), json!(land_reserve.book.as_ref().map(|(_, k)| k)));
                    obj.insert("required_bytes".to_owned(), json!(required));
                }
                let free_gb = disk_free / crate::BYTES_PER_GIB;
                let required_gb = required.div_ceil(crate::BYTES_PER_GIB);
                let need_gb = needs.scratch_need.div_ceil(crate::BYTES_PER_GIB);
                let claimed_gb = live_disk_claims.div_ceil(crate::BYTES_PER_GIB);
                let keep_gb = disk_keep.div_ceil(crate::BYTES_PER_GIB);
                let reserve_gb = land_disk_reserve.div_ceil(crate::BYTES_PER_GIB);
                let reserve_claimed_gb = reserve_disk_claims / crate::BYTES_PER_GIB;
                let reserve_rem_gb = effective_disk_reserve.div_ceil(crate::BYTES_PER_GIB);
                let slot_note = needs.warm_on(&node.host).map(|w| format!(" over {}", slot_words(w))).unwrap_or_default();
                let mut b = QueueBlocker::for_node(format!(
                    "land_disk_reserve: {} has {free_gb} GiB free against {required_gb} required ({need_gb} need{slot_note} + {claimed_gb} claimed + {keep_gb} keep + {reserve_rem_gb} of {reserve_gb} GiB land reserve remaining after {reserve_claimed_gb} claimed, sized by {}){src_note}",
                    node.host, land_reserve.words()
                ), &node.host, min_cores, free, blocking_jobs);
                b.disk_refusal = Some(rec);
                return Err(b);
            }
            if let Some(h) = pin_hold.filter(|h| dp.disk_claims && h.disk > 0 && needs.scratch_need > 0 && disk_free < required.saturating_add(h.disk)) {
                return Err(QueueBlocker::for_node(format!(
                    "{} has {disk_mb} MB free on its hot disk, {} MB of it {}: the rest is under the {} MB this job needs beside running work",
                    node.host, h.disk.div_ceil(compiler_use::MIB), h.for_whom(), required.div_ceil(compiler_use::MIB)), &node.host, min_cores, free, blocking_jobs));
            }
        }
        let sandboxed = !needs.tmp_ask.unsandboxed && store.snapshot().settings.get("job.sandbox").and_then(Value::as_str).unwrap_or(&self.config.job_sandbox) == "bwrap";
        let declared_tmp = node.tmp_tmpfs_mb.or_else(|| node.extra.get("capabilities").and_then(|c| c.get("tmp_tmpfs_mb")).and_then(Value::as_u64));
        let ram_mb = (node.memory_total_bytes > 0).then_some(node.memory_total_bytes >> 20).or_else(|| node.extra.get("ram_gb").and_then(Value::as_u64).map(|g| g.saturating_mul(1024)));
        if let Some(reason) = node_runner::tmp_short(&node.host, declared_tmp, ram_mb, needs.tmp_ask.scratch_ask_bytes, self.job_tmp_min_mb.load(Ordering::SeqCst), sandboxed, needs.tmp_ask.user_manager) {
            return Err(QueueBlocker::for_node(reason, &node.host, min_cores, free, blocking_jobs));
        }
        let write_headroom = self.write_policy(store.snapshot())
            .fit(store.snapshot(), node, needs.write_bps, needs.exclude_key, now, self.attempts_in_flight())
            .map_err(|reason| QueueBlocker::for_node(reason, &node.host, min_cores, free, blocking_jobs))?;
        Ok(NodeFit { write_headroom, cores: free.min(max_cores), short_reason, borrowed, borrowed_least })
    }

    /// Select a node for a job according to `--host` pin, `--strict`, `exclude_hosts`, and `land_reserve`.
    #[allow(clippy::too_many_arguments)]
    pub fn plan_placement(&self, store: &dyn FabStore, actor: &str, min_cores: u32, max_cores: u32, pin_host: Option<&str>, strict: bool, exclude_hosts: &[String], land_priority: bool, priority: &str, scratch_bytes: u64) -> PlacementDecision {
        self.plan_placement_with_needs(store, actor, min_cores, max_cores, pin_host, strict, exclude_hosts, land_priority, priority, PlacementNeeds::from_scratch(scratch_bytes, self.shrinkable(land_priority, min_cores, max_cores, false, &BTreeMap::new())))
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_placement_with_needs(&self, store: &dyn FabStore, actor: &str, min_cores: u32, max_cores: u32, pin_host: Option<&str>, strict: bool, exclude_hosts: &[String], land_priority: bool, priority: &str, needs: PlacementNeeds<'_>) -> PlacementDecision {
        self.plan_placement_with_needs_note(store, actor, min_cores, max_cores, pin_host, strict, exclude_hosts, land_priority, priority, needs).decision
    }

    pub(crate) fn node_auto_place(node: &NodeRecord) -> bool {
        match node.extra.get("auto_place").or_else(|| node.extra.get("capabilities").and_then(|c| c.get("auto_place"))) {
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_u64() != Some(0) && n.as_f64() != Some(0.0),
            _ => true,
        }
    }

    /// The inventory's reserve.threads for `node` (gen3 reserve_threads), 0 when it names none.
    pub(crate) fn node_reserve_threads(node: &NodeRecord) -> u32 {
        node.extra.get("reserve_threads").or_else(|| node.extra.get("capabilities").and_then(|c| c.get("reserve_threads")))
            .and_then(Value::as_u64).and_then(|r| u32::try_from(r).ok()).unwrap_or(0)
    }

    pub(crate) fn node_spill_lpc(node: &NodeRecord) -> f64 {
        let Some(v) = node.extra.get("spill_lpc").or_else(|| node.extra.get("capabilities").and_then(|c| c.get("spill_lpc"))) else {
            return 0.0;
        };
        if let Some(n) = v.as_u64() { return n as f64; }
        if let Some(f) = v.as_f64().filter(|f| f.is_finite() && *f > 0.0) {
            return if f < 1.0 { f * 100.0 } else { f };
        }
        0.0
    }

    /// The wall a job's next attempt has, in seconds: its timeout, and once a job whose caller declared its wall has started
    /// (`WALL_BY_KEY`) no more than what is left of that from now (0 once it has passed). One law with wave 2 A's wall check:
    /// placement judges expected finish against it, and the attempt runs under it.
    pub(crate) fn wall_left_s(&self, job: &JobRecord, now: u64) -> u64 {
        let timeout = if job.timeout_secs > 0 { job.timeout_secs } else { self.config.default_job_timeout_secs };
        job.extra.get(WALL_BY_KEY).and_then(Value::as_u64).map_or(timeout, |by| timeout.min(by.saturating_sub(now) / 1000))
    }

    /// At a job's first placement, stamp when the verdict its caller declared a wall for is owed (`WALL_BY_KEY`).
    fn stamp_wall_by(job: &mut JobRecord, started_ms: u64) {
        if job.extra.contains_key(WALL_BY_KEY) { return; }
        if let Some(wall_ms) = job.extra.get(WALL_KEY).and_then(Value::as_u64) {
            job.extra.insert(WALL_BY_KEY.to_owned(), json!(started_ms.saturating_add(wall_ms)));
        }
    }

    /// node.pin_patience_s as the store's setting says, else the config's (60 s): how long a caller's soft pin, and a
    /// caller's lone FAB_EXCLUDE_HOSTS, bind before the job places by the ordinary ranking.
    fn pin_patience_ms(&self, snapshot: &StoreSnapshot) -> u64 {
        snapshot.settings.get("node.pin_patience_s").and_then(Value::as_u64)
            .map_or_else(|| self.config.pin_patience_ms(), |s| s.saturating_mul(1000))
    }

    fn pin_drain(&self, snap: &StoreSnapshot) -> Option<PinDrain> {
        self.live_setting(snap, "node.pinned_drain_enabled").and_then(Value::as_bool).unwrap_or(true).then(|| PinDrain {
            patience_ms: self.pin_patience_ms(snap),
            max_s: self.live_setting(snap, "node.pinned_drain_max_hold_s").and_then(Value::as_u64).unwrap_or(1800),
        })
    }

    /// The nodes fabd itself moved job `job_id` off (an infra:disk_full move's `replaced` attempt, an overrun's
    /// `overrun_timeout` attempt): the engine adds each to the job's `exclude_hosts`, and like gen3's `deny_hosts`
    /// (fabd/engine.py _replaced_nodes) they are no caller constraint, so patience never relaxes them.
    fn moved_off(snapshot: &StoreSnapshot, job_id: &str, exclude_hosts: &[String]) -> Vec<String> {
        if job_id.is_empty() { return Vec::new(); }
        exclude_hosts.iter().filter(|h| snapshot.attempts.values().any(|a| a.job_id == job_id && &a.host == *h
            && (a.extra.contains_key("replaced") || a.reason.as_deref() == Some(OVERRUN_REASON)))).cloned().collect()
    }

    /// A pin (even a soft one) or an explicit strict request makes caller exclusions permanent.
    fn exclusions_are_hard(pin_host: Option<&str>, strict: bool) -> bool {
        strict || pin_host.is_some()
    }

    /// Gen3 executors.NodeRunner.pin_terms, _relaxed and pin_note (f4070f44e6, db2f790504): a caller's FAB_EXCLUDE_HOSTS
    /// binds while the job has waited under node.pin_patience_s since it entered the queue. Alone, it is a preference
    /// that yields: past the patience, when no node outside it fits, the job places on the best excluded node that fits
    /// and says so on the job (`placement_note`), so one stale or habitual flag never strands a job beside idle capacity
    /// (11-11: 22 jobs stranded 31-83 min). It stays hard under --strict, and beside a --host pin (the pin names the node
    /// the caller prefers, the exclusion where it must not run: a pin's fallback reads it as the first placement did).
    /// The nodes fabd moved the job off (`moved_off`) never yield.
    ///
    /// An elastic seat ask places within its kind's learned width (`needs.learned`, placement.learned_claims), never under
    /// its least: the grant it starts on is what its kind uses, and the resize round grows it toward its ask as it uses
    /// more (grant_release::grow_ceiling). A strict, exact, quiet, p0 or land ask, and a gate, place within their ask.
    #[allow(clippy::too_many_arguments)]
    fn plan_placement_with_needs_note(&self, store: &dyn FabStore, actor: &str, min_cores: u32, max_cores: u32, pin_host: Option<&str>, strict: bool, exclude_hosts: &[String], land_priority: bool, priority: &str, needs: PlacementNeeds<'_>) -> Placement {
        let learned = needs.learned
            .filter(|_| needs.elastic && !strict && !land_priority && !needs.land_work && !needs.gate && !needs.quiet && priority != "p0")
            .map(|(w, why)| (w.max(min_cores).max(1), why)).filter(|&(w, _)| w < max_cores);
        let mut placed = self.place_relaxing_exclusions(store, actor, min_cores, learned.map_or(max_cores, |l| l.0), pin_host, strict, exclude_hosts, land_priority, priority, needs);
        if let (Some((width, why)), PlacementDecision::Selected { .. }) = (learned, &placed.decision) {
            let line = format!("placed within its kind's learned width {width} of its ask {max_cores} ({why}; placement.learned_claims); it grows toward its ask as it uses more");
            placed.note = Some(placed.note.take().map_or_else(|| line.clone(), |n| format!("{n}; {line}")));
        }
        placed
    }

    #[allow(clippy::too_many_arguments)]
    fn place_relaxing_exclusions(&self, store: &dyn FabStore, actor: &str, min_cores: u32, max_cores: u32, pin_host: Option<&str>, strict: bool, exclude_hosts: &[String], land_priority: bool, priority: &str, needs: PlacementNeeds<'_>) -> Placement {
        let bound = self.place_among(store, actor, min_cores, max_cores, pin_host, strict, exclude_hosts, land_priority, priority, needs);
        let snapshot = store.snapshot();
        let patience_ms = self.pin_patience_ms(snapshot);
        if Self::exclusions_are_hard(pin_host, strict) || exclude_hosts.is_empty() || !matches!(bound.decision, PlacementDecision::Blocked(_)) {
            return bound;
        }
        if needs.pin_waited_ms < patience_ms { return bound; }
        let denied = Self::moved_off(snapshot, needs.exclude_key, exclude_hosts);
        let avoid: Vec<&str> = exclude_hosts.iter().filter(|h| !denied.contains(h)).map(String::as_str).collect();
        if avoid.is_empty() { return bound; }
        let mut relaxed = self.place_among(store, actor, min_cores, max_cores, None, false, &denied, land_priority, priority, needs);
        let PlacementDecision::Selected { host, .. } = &relaxed.decision else { return bound };
        if avoid.contains(&host.as_str()) {
            let line = format!("ran on {host} despite FAB_EXCLUDE_HOSTS {}: no other node fits (waited {} s, node.pin_patience_s {})",
                avoid.join(", "), needs.pin_waited_ms / 1000, patience_ms / 1000);
            relaxed.note = Some(relaxed.note.take().map_or_else(|| line.clone(), |n| format!("{line}; {n}")));
        }
        relaxed
    }

    /// One placement with every exclusion in `exclude_hosts` binding (`plan_placement_with_needs_note` relaxes a lone one).
    #[allow(clippy::too_many_arguments)]
    fn place_among(&self, store: &dyn FabStore, actor: &str, min_cores: u32, max_cores: u32, pin_host: Option<&str>, strict: bool, exclude_hosts: &[String], land_priority: bool, priority: &str, needs: PlacementNeeds<'_>) -> Placement {
        let snapshot = store.snapshot();
        let nodes = &snapshot.nodes;
        let patience_ms = self.pin_patience_ms(snapshot);
        let drain = self.pin_drain(snapshot);
        let aged = drain.is_some() && strict && pin_host.is_some() && needs.pin_waited_ms >= patience_ms;
        let needs = if aged { PlacementNeeds { pin: PinSide::Aged, ..needs } } else { needs };
        let requirement_blocker = |node: &NodeRecord| {
            let req = needs.requires.iter().find(|r| requirements::evidence(node, r) != Evidence::Supported)?;
            Some(QueueBlocker::bare(format!("node_requirement_unmet: {req}"), Some(node.host.clone()), min_cores))
        };
        // Carry the measured reason into the job note: a stalled pin may have plenty of room.
        let mut pin_fallback = None;
        if let Some(host) = pin_host {
            if exclude_hosts.iter().any(|h| h == host) {
                return Placement::blocked(QueueBlocker::bare("pinned_host_excluded", Some(host.to_owned()), min_cores));
            }
            let Some(node) = nodes.get(host) else {
                return Placement::blocked(QueueBlocker::bare("pinned_host_not_found", Some(host.to_owned()), min_cores));
            };
            let pinned = if let Some(req_exec) = needs.executor.filter(|s| !s.is_empty()) {
                if !Self::node_matches_executor(&self.config, node, Some(req_exec)) {
                    Err(QueueBlocker::bare(
                        format!("pinned_host_executor_mismatch: host '{}' does not belong to executor '{req_exec}'", node.host),
                        Some(host.to_owned()),
                        min_cores,
                    ))
                } else {
                    match requirement_blocker(node) {
                        Some(blocker) => Err(blocker),
                        None => self.evaluate_node_with_needs(store, node, actor, min_cores, max_cores, land_priority, priority, needs),
                    }
                }
            } else {
                match requirement_blocker(node) {
                    Some(blocker) => Err(blocker),
                    None => self.evaluate_node_with_needs(store, node, actor, min_cores, max_cores, land_priority, priority, needs),
                }
            };
            // placement.preferred_pin_respects_calm (default true; reviewer 1f3bf611, 12-14): a pin that fits passed no
            // stall check, so jobs preferring the staging host held it at I/O full 17-42 % past placement.admit_io_pressure_max_pct while
            // it hosted the staging resident. A preferred pin is a ranking hint: on a stalled node it falls to the ranking
            // below, which takes a calm peer. A strict pin waits for its node to calm; a p0 land gate reads I/O against its own
            // placement.gate_io_pressure_max_pct, as in the ranking.
            let pin_stall = match &pinned {
                Ok(_) if self.preferred_pin_respects_calm(snapshot) && !self.is_local_process_node(node) => {
                    let stall_bar = self.stall_bar(snapshot);
                    let gcfg = crate::gate_calm::effective_config(&self.config.gate_calm, &snapshot.settings);
                    let io_bar = if priority == "p0" && needs.land_work { gcfg.gate_io_pressure_max_pct } else { stall_bar };
                    let stalls = node_stalls(node, io_bar, stall_bar);
                    (!stalls.is_empty()).then(|| format!("{host} is stalled ({}, full avg60) past {}: a {} pin {} (placement.preferred_pin_respects_calm)",
                        stalls.join(" and "),
                        if io_bar == stall_bar { format!("placement.admit_io_pressure_max_pct {stall_bar}") } else { format!("placement.gate_io_pressure_max_pct {io_bar} (memory: placement.admit_io_pressure_max_pct {stall_bar})") },
                        if strict { "strict" } else { "preferred" },
                        if strict { "waits for it to calm" } else { "ranks with the calm nodes instead" }))
                }
                _ => None,
            };
            match pinned {
                Ok(fit) if pin_stall.is_none() => return Placement::ungated(host.to_owned(), fit, max_cores, &needs),
                Ok(_) if strict => return Placement::blocked(QueueBlocker::bare(pin_stall.unwrap_or_default(), Some(host.to_owned()), min_cores)),
                Ok(_) => pin_fallback = pin_stall,
                Err(mut blocker) if strict || needs.pin_waited_ms < patience_ms => {
                    if blocker.cores_short && blocker.available_cores < min_cores {
                        blocker.claims_short.push(Short { host: host.to_owned(), cores: (min_cores - blocker.available_cores).max(blocker.deficit), reclaim: blocker.reclaim, reclaim_uncovered_only: blocker.reclaim_uncovered_only });
                    }
                    return Placement::blocked(blocker);
                }
                Err(_) => pin_fallback = Some(format!("{host} had no room")),
            }
        }

        let mut refusals: Vec<QueueBlocker> = Vec::new();
        let mut stall_blocker: Option<QueueBlocker> = None;

        if nodes.is_empty()
            && self.allows_local_fallback(needs.executor)
            && pin_host.is_none()
            && !exclude_hosts.iter().any(|h| h == "local")
        {
            let local_node = self.synthetic_local_node();
            if let Some(blocker) = requirement_blocker(&local_node) { return Placement::blocked(blocker); }
            return match self.evaluate_node_with_needs(store, &local_node, actor, min_cores, max_cores, land_priority, priority, needs) {
                Ok(fit) => Placement::ungated(local_node.host, fit, max_cores, &needs),
                Err(blocker) => Placement::blocked(blocker),
            };
        }

        let (now, stall_bar) = (now_ms(), self.stall_bar(store.snapshot()));
        // Wave 2 A (journal 2026-12-14-fab-placement-rebuild-design.md): every job with a known family ranks by its
        // expected finish (JobEngine::expected_wall_s), learned from its kind's walls, else its family's; with too few, its lean
        // (placement.family.<family>.prefer) decides. placement.rank_by_finish_all false: only a release follow build ranks
        // by finish, as before 12-14.
        let rank_all = self.rank_by_finish_all(snapshot);
        let finish = needs.finish.filter(|f| rank_all || f.follow);
        let lean = finish.map_or(FamilyLean::Any, |f| self.family_lean(snapshot, &f, rank_all));
        let learn = finish.filter(|_| rank_all);
        // Wave 2 D (crate::reserves): land work (a LAND, the keeper, a land-authority gate, a push proof; not mere p0
        // priority, whose own floor holds as any caller's does) holds one speed floor, the job's own --min-core-speed or
        // else placement.land.min_core_speed. A land gate (land work that declared its wall, below) holds it whatever its
        // finish estimate, hard at p0; other land work always holds a floor of its own, and holds the fallback only when it
        // has no finish estimate on any node it may use: with one, its wall decides (below). A soft floor relaxes after placement.land.floor_patience_s. Any other job keeps
        // its own floor and node.floor_patience_s.
        let land = needs.land_work || land_priority;
        let reserves = crate::reserves::Policy::read(&snapshot.settings, &self.config.extra);
        let own_floor = needs.min_core_speed_milli.filter(|&f| f > 0);
        let estimate = land && learn.is_some_and(|f| nodes.values()
            .filter(|n| !exclude_hosts.iter().any(|h| h == &n.host) && Self::node_auto_place(n) && !Self::too_small(n, min_cores))
            .any(|n| {
                let speed = f64::from(n.catalog_speed_milli.filter(|&c| c > 0).unwrap_or(1000)) / 1000.0;
                self.expected_wall_s(snapshot, &f, lean, &n.host, max_cores.min(n.total_cores).max(1), speed).is_some()
            }));
        // A land gate is land work whose caller declared its wall (scripts/land's --wall-min: every gate, pre-gate, push
        // proof and preflight). It holds the land floor whatever its finish estimate, as gen3's land asked GATE_FLOOR 0.5 of
        // every gate: a p0 gate (p0 or land_priority) HARD, so it waits (its pass-over naming the floor) rather than start
        // below it, as gen3's LAND_P0_FLOOR_STRICT held it; any other gate soft, relaxed after placement.land.floor_patience_s
        // as gen3's node.floor_patience_s relaxed it. Wave 3 (meta 521d5dfa, 12-14 12:12Z) dropped the floor for a declared
        // wall so a free slower node took a gate at once; the next train gate placed on a 0.35 node and every wall-budget
        // test in it went red (batch 21, 12-14), and the land lead ruled gen3's floor back. placement.land.floor_patience_s 0
        // still turns the land floor off for all land work.
        let declared_wall = needs.finish.is_some_and(|f| f.bound);
        let land_gate = land && declared_wall;
        let p0_land_gate_floor = land_gate && (land_priority || priority == "p0");
        let floor_milli = if land {
            own_floor.or((land_gate || !estimate).then_some(reserves.land_floor_milli)).filter(|&f| f > 0 && reserves.land_patience_s > 0)
        } else { own_floor };
        let (floor_hard, floor_patience_s, patience_key) = if land { (p0_land_gate_floor, reserves.land_patience_s, crate::reserves::LAND_PATIENCE_KEY) }
            else { (needs.floor_hard, self.config.node_floor_patience_s, "node.floor_patience_s") };
        let hard_floor = floor_milli.filter(|_| floor_hard || floor_patience_s == 0);
        let could_ever_take = |n: &NodeRecord| !exclude_hosts.iter().any(|h| h == &n.host) && Self::node_auto_place(n)
            && Self::node_matches_executor(&self.config, n, needs.executor)
            && hard_floor.is_none_or(|fl| n.catalog_speed_milli.unwrap_or(1000) >= fl)
            && requirements::supports(n, needs.requires) && self.executor.handles_node(n) && !Self::too_small(n, min_cores);
        let gcfg = crate::gate_calm::effective_config(&self.config.gate_calm, &snapshot.settings);
        // Placement only. A qualification's arbitrary key must not grant land custody, preemption or I/O privileges.
        let exact_p0 = gcfg.exact_p0(priority, min_cores, max_cores);
        // placement.gate_max_runq_per_core (crate::gate_calm): a land gate (land work naming a speed floor of its own)
        // skips a node past the runq bound until its patience ends, then places as any job with a note.
        let p0_land_gate = priority == "p0" && needs.land_work;
        // placement.gate_io_pressure_max_pct (crate::gate_calm): a p0 land gate reads I/O stall against its own, higher
        // bar; memory and every other job keep placement.admit_io_pressure_max_pct.
        let io_bar = if p0_land_gate { gcfg.gate_io_pressure_max_pct } else { stall_bar };
        let bar_words = if p0_land_gate {
            format!("placement.gate_io_pressure_max_pct {io_bar} (memory: placement.admit_io_pressure_max_pct {stall_bar})")
        } else {
            format!("placement.admit_io_pressure_max_pct {stall_bar}")
        };
        let io_settle_ms = self.live_setting(snapshot, "placement.io_settle_s").and_then(Value::as_u64).unwrap_or(DEFAULT_IO_SETTLE_S).saturating_mul(1000);
        let runq_set = gcfg.gate_max_runq_per_core.filter(|_| exact_p0 || (needs.land_work && (own_floor.is_some() || declared_wall)) || needs.quiet);
        let runq_lapsed = runq_set.filter(|_| needs.waited_s >= gcfg.timing_patience_s);
        let runq = runq_set.filter(|_| runq_lapsed.is_none());
        let (mut short_of, mut hold_blocker, mut runq_read) = (Vec::<Short>::new(), None::<QueueBlocker>, BTreeMap::<String, f64>::new());
        // gen3 9209da55b8 (task/12090, node.pinned_drain_enabled / node.pinned_drain_patience_s, now node.pin_patience_s), never ported to gen5: a
        // strict host pin that has waited past the patience holds what it starts on, its least cores and its hot disk, from
        // movable work of its own tier or a less urgent one, until it admits, so smaller elastic jobs stop taking the cores
        // its node frees. The rest of the node stays open (12-15 08:16Z: a pin asking 4:24, 1 core short of its 4, kept 12
        // jobs off a 48-thread node for 11 min). Before the hold (12-11 04:27Z) a
        // strict pin job_a16f6146fc12f0a668a6987f waited 21 min because claims 29 + 12 exceeded capacity 24
        // while 1-core jobs kept placing there. Pins never hold pins; running work is never touched. A tier is the land
        // class first, then the priority rank: land work (land_priority, or a class fab.land_reserve keeps cores for, the
        // push-proof pre-gate among them) outranks a bulk pin, so a bulk pin never holds its host from it (12-12 22:28Z:
        // a bulk pin on one fast node and a staging hold on the other kept gen5's normal pre-gates off both
        // for 15 min, because this tier read only the land_priority bool, which no pre-gate carries).
        let mut pin_drains: BTreeMap<String, PinHold> = BTreeMap::new();
        if let Some(drain) = drain.filter(|_| !(strict && pin_host.is_some())) {
            let tier = |land: bool, p: &str| (u8::from(!land), crate::priority_rank(p));
            let mine = tier(land_priority || needs.land_work, priority);
            for j in snapshot.jobs.values() {
                let Some(h) = j.pin_host.as_deref().filter(|_| j.strict) else { continue };
                if j.job_id == needs.exclude_key || j.state != JobState::Accepted || j.assigned_host.is_some() { continue; }
                let waited = now.saturating_sub(j.queued_ms);
                if j.queued_ms == 0 || waited < drain.patience_ms || drain.ended(waited) { continue; }
                if tier(j.land_priority || self.job_class(j) != "bulk", &j.priority) > mine { continue; }
                if !nodes.get(h).is_some_and(|n| self.pin_can_drain(store, n, j, now)) { continue; }
                let hold = pin_drains.entry(h.to_owned()).or_insert_with(|| PinHold { job: j.job_id.clone(), waited_s: waited / 1000, patience_s: drain.patience_ms / 1000, pins: 0, cores: 0, disk: 0, asks: Vec::new() });
                hold.pins += 1;
                hold.cores = hold.cores.saturating_add(j.min_cores.max(1));
                hold.asks.push(PinAsk { cores: j.min_cores.max(1), takes_land: self.job_takes_land_reserve(j), by: j.submitted_by.clone(), project: j.project.clone() });
                hold.disk = hold.disk.saturating_add(self.scratch_need_on(snapshot, j, h));
            }
        }
        let calm_hold = if land || priority == "p0" || needs.quiet || (strict && pin_host.is_some()) { None }
            else { self.calm_hold(store, nodes, &gcfg, reserves.land_floor_milli, needs.exclude_key, now) };
        // A soft speed floor (no floor_hard, a patience over 0) relaxes once the job has waited out its patience, or at once
        // when no node this job may use meets it (gen3 placement_terms FLOOR_UNMET). A node that meets it but is busy, short
        // of cores or stalled keeps the floor: a finish or a calm frees it (bb_d3 47b2c11eb0e8).
        let soft_floor = floor_milli.filter(|_| !floor_hard && floor_patience_s > 0);
        let relax_now = soft_floor.filter(|_| needs.waited_s < floor_patience_s).and_then(|fl| {
            (!nodes.values().any(|n| could_ever_take(n) && n.catalog_speed_milli.unwrap_or(1000) >= fl)).then(|| FLOOR_UNMET.to_owned())
        });
        let floor_relaxed = soft_floor.is_some() && (needs.waited_s >= floor_patience_s || relax_now.is_some());
        // gen3 executors.py `floor_rank`: a relaxed soft floor adds slower choices only when no node meeting it fits.
        let relaxed_floor = floor_milli.filter(|_| floor_relaxed);
        let active_floor = (!floor_relaxed).then_some(floor_milli).flatten();
        let floor_holds = active_floor.is_some() && !floor_hard && floor_patience_s > 0;
        let allowed_node = |n: &NodeRecord| !exclude_hosts.iter().any(|h| h == &n.host) && Self::node_auto_place(n) && Self::node_matches_executor(&self.config, n, needs.executor) && active_floor.is_none_or(|fl| n.catalog_speed_milli.unwrap_or(1000) >= fl);
        let calm_hosts: Vec<String> = nodes.values()
            .filter(|n| allowed_node(n) && n.status == NodeStatus::Online && !self.is_node_quarantined(&n.host, now)
                && requirements::supports(n, needs.requires)
                && (n.io_pressure_full_pct.is_some() || n.memory_pressure_full_pct.is_some()) && node_stalls(n, io_bar, stall_bar).is_empty())
            .map(|n| n.host.clone()).collect();

        struct Candidate { host: String, fit: NodeFit, rate: f64, work: f64, static_work: f64, load_milli: u64, spill_lpc: f64, lpc_hundredths: f64, can_sleep: bool, meets_floor: bool, finish_s: Option<f64> }
        // Nodes full now whose expected release the job may hold for (placement.finish_wait_max_s): host, free, grant cap, speed.
        let mut full = Vec::new();
        let mut eligible: Vec<Candidate> = Vec::new();
        let mut unmet = None;
        // Every node a requirement refused, for the pass-over table; the reason still leads with the first (`unmet`).
        let mut unmet_all: Vec<QueueBlocker> = Vec::new();
        for node in nodes.values() {
            if exclude_hosts.iter().any(|h| h == &node.host)
                || !Self::node_auto_place(node)
                || !Self::node_matches_executor(&self.config, node, needs.executor)
            {
                continue;
            }
            if let Some(blocker) = requirement_blocker(node) { unmet_all.push(blocker.clone()); unmet.get_or_insert(blocker); continue; }
            if let Some(fl) = active_floor {
                let spd = node.catalog_speed_milli.unwrap_or(1000);
                if spd < fl {
                    refusals.push(QueueBlocker::bare(format!("{} core speed {} is under the floor {}", node.host, spd as f64 / 1000.0, fl as f64 / 1000.0), Some(node.host.clone()), min_cores));
                    continue;
                }
            }
            let needs = pin_drains.get(&node.host).map_or(needs, |h| PlacementNeeds { pin: PinSide::Beside(h), ..needs });
            if let Some((_, words)) = calm_hold.as_ref().filter(|(h, _)| *h == node.host) {
                refusals.push(QueueBlocker::bare(words.clone(), Some(node.host.clone()), min_cores));
                continue;
            }
            // A node the gate cannot start on at all is no node it waits on, however busy it reads (read-after 85c32c8b
            // P1-1: a down busy node took the gate's hold); evaluate_node_with_needs below refuses it the same way.
            if runq.or(runq_lapsed).is_some() {
                if let Some(b) = self.node_unusable(store, node, actor, needs.drain_canary, min_cores, now) {
                    refusals.push(b);
                    continue;
                }
            }
            if let (Some(bound), Some(per_thread)) = (runq.or(runq_lapsed), Self::busy_per_thread(&self.config, node, now).filter(|_| !Self::too_small(node, min_cores))) {
                // Land work reads the node net of what its land reserve gets back (land_gives_back): the reserve's
                // borrowers yield once the gate waits short there, which it can only do once this bar lets it through.
                let giving = if needs.land_work { Self::land_gives_back(snapshot, node) } else { 0 };
                let per_thread = (per_thread - f64::from(giving) / f64::from(node.total_cores.max(1))).max(0.0);
                runq_read.insert(node.host.clone(), per_thread);
                if runq.is_some() && per_thread > bound {
                    let words = crate::gate_calm::runq_refusal(&node.host, per_thread, bound);
                    refusals.push(QueueBlocker::bare(words, Some(node.host.clone()), min_cores));
                    continue;
                }
            }
            let stalls = if self.is_local_process_node(node) { Vec::new() } else { node_stalls(node, io_bar, stall_bar) };
            if floor_holds && calm_hosts.is_empty() && !stalls.is_empty() {
                let scope_words = match node.stall_source.as_deref() { Some("fab") => "in fab's own slices", Some("host") => "node-wide, past placement.host_io_pressure_max_pct", _ => "node-wide" };
                let fl = active_floor.unwrap_or(0) as f64 / 1000.0;
                let b = QueueBlocker::bare(format!("{} is stalled ({}, full avg60 {}) past {} while the floor {} holds slower nodes out: it waits for a node to calm, at most {patience_key}", node.host, stalls.join(" and "), scope_words, bar_words, fl), Some(node.host.clone()), min_cores);
                stall_blocker.get_or_insert(b.clone());
                refusals.push(b);
                continue;
            }
            if !calm_hosts.is_empty() && !stalls.is_empty() {
                let scope_words = match node.stall_source.as_deref() { Some("fab") => "in fab's own slices", Some("host") => "node-wide, past placement.host_io_pressure_max_pct", _ => "node-wide" };
                let b = QueueBlocker::bare(format!("{} is stalled ({}, full avg60 {}) past {} while {} reads calm: work started there waits on the stall", node.host, stalls.join(" and "), scope_words, bar_words, calm_hosts.join(", ")), Some(node.host.clone()), min_cores);
                stall_blocker.get_or_insert(b.clone());
                refusals.push(b);
                continue;
            }
            // placement.io_settle_s: the stall reading is a 60 s average, so a burst of starts lands before it rises
            // (12-12 07:11-07:18Z: five workspace TESTs onto one slow SATA SSD, then I/O full 89 %). The CPU side
            // counts the starts its window does not show yet (gen3 executors.py _pending_cpu, UNSAMPLED_START_TAU_S 60);
            // the I/O side's like: a node reading past half the bar takes one start per settle window while another reads calm.
            if io_settle_ms > 0 && stalls.is_empty() && !self.is_local_process_node(node) {
                if let Some(io) = node.io_pressure_full_pct.filter(|p| p.is_finite() && *p > io_bar / 2.0) {
                    let others: Vec<&str> = calm_hosts.iter().map(String::as_str).filter(|h| *h != node.host).collect();
                    let started = Self::newest_start_ms(snapshot, &node.host, needs.exclude_key, now);
                    if let Some(at) = started.filter(|at| !others.is_empty() && now.saturating_sub(*at) < io_settle_ms) {
                        let b = QueueBlocker::bare(format!(
                            "{} reads I/O {} (past half of {bar_words}) and started a job {} s ago: one start per placement.io_settle_s {} s lets its reading show that start while {} reads calm",
                            node.host, format_stall_pct(io), now.saturating_sub(at) / 1000, io_settle_ms / 1000, others.join(", "),
                        ), Some(node.host.clone()), min_cores);
                        stall_blocker.get_or_insert(b.clone());
                        refusals.push(b);
                        continue;
                    }
                }
            }
            match self.evaluate_node_with_needs(store, node, actor, min_cores, max_cores, land_priority, priority, needs) {
                Ok(fit) => {
                    let cores = fit.cores;
                    let fresh = Self::reading_age(&self.config, node, now).is_ok();
                    // gen3 `_rank_speed`/`measured_speeds`: the measured factor scales the node's declared core speed (the
                    // declared speed is its prior), never a speed of its own: read as 1000 / ratio every node whose jobs ran
                    // to expectation read 1.0, and the most free cores won (12-09/12-10, a node rated 0.28).
                    let declared_milli = node.catalog_speed_milli.filter(|&c| c > 0).unwrap_or(1000);
                    let from_wall = self
                        .measured_speed_now(store.snapshot(), &node.host, now)
                        .map(|m| (f64::from(declared_milli) * m.factor).round().clamp(1.0, f64::from(u32::MAX)) as u32);
                    let measured = from_wall.or(node.measured_speed_milli.filter(|_| fresh));
                    let effective_milli = measured.or(node.catalog_speed_milli).unwrap_or(1000).max(1);
                    let io_pace = (1.0 - node.io_pressure_full_pct.unwrap_or(0.0).clamp(0.0, 100.0) / 100.0).max(0.01);
                    let mem_pace = (1.0 - node.memory_pressure_full_pct.unwrap_or(0.0).clamp(0.0, 100.0) / 100.0).max(0.01);
                    let pace = io_pace * mem_pace;
                    let work = f64::from(cores) * (f64::from(effective_milli) / 1000.0) * pace;
                    let static_work = node.catalog_speed_milli.filter(|&c| c > 0)
                        .map_or(0.0, |c| f64::from(cores) * (f64::from(c) / 1000.0) * pace);
                    let load_milli = node.measured_load_1m.filter(|_| fresh)
                        .map_or(u64::MAX, |l| (l.max(0.0) * 1000.0) as u64);
                    let (used, _) = Self::used_cores_on_host(store, &node.host);
                    let eff_load = f64::from(used).max(node.measured_load_1m.filter(|_| fresh).unwrap_or(0.0).max(0.0));
                    let lpc_hundredths = eff_load * 100.0 / f64::from(node.total_cores.max(1));
                    let finish_s = learn.and_then(|f| self.expected_wall_s(snapshot, &f, lean, &node.host, cores, f64::from(effective_milli) / 1000.0 * pace));
                    eligible.push(Candidate {
                        host: node.host.clone(), fit, rate: f64::from(effective_milli) * pace, work, static_work, load_milli,
                        spill_lpc: Self::node_spill_lpc(node), lpc_hundredths,
                        can_sleep: crate::node_power::can_autosleep(node, &self.config.node_lifecycle),
                        meets_floor: relaxed_floor.is_none_or(|fl| effective_milli >= fl), finish_s,
                    });
                }
                Err(blocker) => {
                    if blocker.cores_short && blocker.available_cores < min_cores && !Self::too_small(node, min_cores) {
                        let free = blocker.available_cores;
                        let declared = node.catalog_speed_milli.filter(|&c| c > 0).unwrap_or(1000);
                        let speed = self.measured_speed_now(store.snapshot(), &node.host, now).map_or(f64::from(declared), |m| f64::from(declared) * m.factor) / 1000.0;
                        if blocker.finish_capacity >= min_cores {
                            full.push((node.host.clone(), free, blocker.finish_capacity, speed));
                        }
                        short_of.push(Short { host: node.host.clone(), cores: (min_cores - free).max(blocker.deficit), reclaim: blocker.reclaim, reclaim_uncovered_only: blocker.reclaim_uncovered_only });
                    }
                    if blocker.reason.contains(KEPT_FOR_PIN) { hold_blocker.get_or_insert_with(|| blocker.clone()); }
                    refusals.push(blocker);
                }
            }
        }

        let grant_debt = || refusals.iter().flat_map(|b| b.grant_debt.iter().cloned()).collect();
        let ever_wall_hosts = |f: &FinishOf<'_>| -> Vec<(f64, &str)> {
            nodes.values().filter(|n| could_ever_take(n)).filter_map(|n| {
                let cap = max_cores.min(n.total_cores);
                let declared = n.catalog_speed_milli.filter(|&c| c > 0).unwrap_or(1000);
                let speed = self.measured_speed_now(snapshot, &n.host, now).map_or(f64::from(declared), |m| f64::from(declared) * m.factor) / 1000.0;
                self.expected_wall_s(snapshot, f, lean, &n.host, cap, speed).map(|s| (s, n.host.as_str()))
            }).collect()
        };

        if eligible.is_empty() {
            // Wave 2 E (read-after 2c3387f1725d): an impossible retry of a declared-wall job ends NO_VERDICT at once
            // even when every capable node is full, with no ClaimWait and no shrink or preemption of running work.
            if let Some((f, wall)) = learn.filter(|f| f.bound && f.retry).and_then(|f| f.wall_s.filter(|&w| w > 0).map(|w| (f, w as f64))) {
                let ever_all = ever_wall_hosts(&f);
                let fastest = ever_all.iter().copied().min_by(|a, b| a.0.total_cmp(&b.0));
                if let Some((soonest, host)) = fastest.filter(|(s, _)| *s > wall) {
                    return Placement::blocked(QueueBlocker::bare(format!(
                        "{NO_VERDICT}: a retry with {wall} s left of its declared wall; its expected finish on {host} at full capacity is {} s, and no node it may use could finish it in time",
                        soonest.ceil()),
                        None, min_cores));
                }
            }
            let mut blocker = stall_blocker.or(hold_blocker).or(refusals.last().cloned()).or(unmet)
                .unwrap_or_else(|| QueueBlocker::bare("no_eligible_nodes", pin_host.map(str::to_owned), min_cores));
            let mut pass_overs: Vec<(Option<String>, String, u32)> = refusals.iter().chain(&unmet_all).map(QueueBlocker::pass_over).collect();
            let lead = blocker.pass_over();
            if !pass_overs.iter().any(|p| p.0 == lead.0 && p.1 == lead.1) { pass_overs.insert(0, lead); }
            blocker.pass_overs = pass_overs;
            blocker.reason = every_node_reason(&blocker.reason, &refusals);
            blocker.grant_debt = grant_debt();
            blocker.claims_short = short_of;
            return Placement::blocked(blocker);
        }

        // gen3 `floor_rank` leads the rank: past its patience a node under a soft floor ranks only when no node meeting it
        // can start the job now.
        let ranked: Vec<&Candidate> = if eligible.iter().any(|c| c.meets_floor) {
            eligible.iter().filter(|c| c.meets_floor).collect()
        } else {
            eligible.iter().collect()
        };
        // Gen1/Gen3 `spill_lpc`: an overflow node (`spill_lpc > 0`) stays out of automatic placement
        // while any eligible earlier-tier node (`p.spill_lpc < c.spill_lpc`) sits below `c.spill_lpc`.
        let open: Vec<&Candidate> = ranked.iter().copied().filter(|c| {
            c.spill_lpc <= 0.0 || !ranked.iter().any(|p| p.spill_lpc < c.spill_lpc && p.lpc_hundredths < c.spill_lpc)
        }).collect();
        let mut pool: Vec<&Candidate> = if open.is_empty() { ranked } else { open };

        // Preserve the gate and spill tiers. For heavy writers prefer the most unreserved
        // bandwidth in the eligible tier, then rank those nodes by the usual CPU/PSI rule.
        if let Some(most) = pool.iter().map(|c| c.fit.write_headroom).max().filter(|&v| v > 0) {
            pool.retain(|c| c.fit.write_headroom == most);
        }
        let margin = snapshot.settings.get("placement.rank_tie_margin")
            .and_then(Value::as_f64)
            .filter(|f| f.is_finite() && (0.0..1.0).contains(f))
            .unwrap_or(self.config.rank_tie_margin);
        // Learned walls for every node of the pool: the earliest expected finish leads (gen3 _finish_choice). Else a fast
        // lean keeps the nodes within placement.rank_tie_margin of the fastest core (a wide grant cannot multiply a serial
        // leg or a link), and the grant's work ranks the rest, as a wide or unnamed lean ranks every node.
        // meta cec7a9d9 (12-14): a land train gate with a 1514 s wall started on a slow node (0.28) under a lowered floor, overran
        // and was cut at exit 124 with no verdict. A node whose expected finish passes the job's wall bound is no choice
        // while another eligible node meets it; when none here does but a node full now would, the job waits for it.
        if let Some(wall) = learn.and_then(|f| f.wall_s).filter(|&w| w > 0).map(|w| w as f64) {
            let meets = |c: &&Candidate| c.finish_s.is_none_or(|s| s <= wall);
            if pool.iter().any(meets) {
                pool.retain(meets);
            } else if let Some(f) = learn {
                let soonest = pool.iter().filter_map(|c| c.finish_s.map(|s| (s, c.host.as_str()))).min_by(|a, b| a.0.total_cmp(&b.0));
                let wall_hosts: Vec<(f64, &str)> = full.iter()
                    .filter_map(|(h, _, cap, speed)| self.expected_wall_s(snapshot, &f, lean, h, *cap, *speed).map(|s| (s, h.as_str())))
                    .filter(|(s, _)| *s <= wall)
                    .collect();
                let could = wall_hosts.iter().copied().min_by(|a, b| a.0.total_cmp(&b.0));
                if let (Some((here, pick)), Some((there, host))) = (soonest, could) {
                    let mut blocker = QueueBlocker::bare(format!(
                        "finish_over_wall: expected finish on {pick} in {} s passes the job's {wall} s wall; {host}, full now, finishes it in {} s: waiting for it rather than a cut",
                        here.ceil(), there.ceil()), Some(host.to_owned()), min_cores);
                    blocker.grant_debt = grant_debt();
                    blocker.claims_short = short_of.into_iter().filter(|s| wall_hosts.iter().any(|(_, wh)| *wh == s.host.as_str())).collect();
                    return Placement::blocked(blocker);
                }
                // Wave 2 D (live case 7, 12-14): land work never starts where it would be cut while any node it may use
                // could finish it within the wall at that node's whole capacity; it waits for one. Only a wall no node
                // could ever meet lets it start on the soonest. Wave 2 E (case 13, 12-14): so does a job whose caller
                // declared its wall, so a caller states the time it has rather than a speed floor; and a retry of one that
                // no node could finish in the wall it has left gets no attempt at all (case 12: a gate retried from a
                // cold compile with 10 min left of its driver's 2400 s, then cancelled): NO_VERDICT at once.
                if land || f.bound {
                    let ever_hosts: Vec<(f64, &str)> = ever_wall_hosts(&f).into_iter().filter(|(s, _)| *s <= wall).collect();
                    let ever = ever_hosts.iter().copied().min_by(|a, b| a.0.total_cmp(&b.0));
                    if let (Some((here, pick)), Some((there, host))) = (soonest, ever) {
                        let kind_words = if land { "this land job's" } else { "the job's declared" };
                        let mut blocker = QueueBlocker::bare(format!(
                            "finish_over_wall: expected finish on {pick} in {} s passes {kind_words} {wall} s wall; {host} finishes it in {} s once it has room: waiting for it rather than a cut",
                            here.ceil(), there.ceil()), Some(host.to_owned()), min_cores);
                        blocker.grant_debt = grant_debt();
                        blocker.claims_short = short_of.into_iter().filter(|s| ever_hosts.iter().any(|(_, eh)| *eh == s.host.as_str())).collect();
                        return Placement::blocked(blocker);
                    }
                    if let (true, true, None, Some((here, pick))) = (f.bound, f.retry, ever, soonest) {
                        return Placement::blocked(QueueBlocker::bare(format!(
                            "{NO_VERDICT}: a retry with {wall} s left of its declared wall; its expected finish on {pick} is {} s, and no node it may use could finish it in time", here.ceil()),
                            None, min_cores));
                    }
                }
            }
        }
        let by_finish = learn.is_some() && pool.iter().all(|c| c.finish_s.is_some());
        // Keep the two earliest estimates from the actual ranking pool, not `eligible`: floor, spill,
        // write headroom and wall filters can already have ruled out a nominally faster node.
        let mut earliest = None;
        let mut next = None;
        if by_finish {
            let soonest_except = |skip: Option<&str>| pool.iter().copied()
                .filter(|c| Some(c.host.as_str()) != skip).filter_map(|c| Some((c.finish_s?, c)))
                .min_by(|a, b| a.0.total_cmp(&b.0));
            earliest = soonest_except(None);
            let (soonest, first) = earliest.expect("non-empty pool with learned walls");
            next = soonest_except(Some(&first.host));
            pool.retain(|c| c.finish_s.is_some_and(|s| s <= soonest * (1.0 + margin.max(0.0)) + 1e-9));
        } else if lean == FamilyLean::Fast {
            let fastest = pool.iter().map(|c| c.rate).fold(0.0, f64::max);
            let cutoff = fastest * (1.0 - margin.max(0.0));
            pool.retain(|c| c.rate >= cutoff);
        }
        let best = *pool.iter().max_by(|a, b| {
            a.work.total_cmp(&b.work)
                .then_with(|| b.load_milli.cmp(&a.load_milli))
                .then_with(|| b.host.cmp(&a.host))
        }).expect("non-empty pool");

        let (pick, note) = if margin > 0.0 && best.work > 0.0 {
            let floor = best.work * (1.0 - margin);
            // placement.pack_first (wave 3, owner 12-14 12:19Z "packing the best box ... before work spills down the
            // waterfall"): inside the band the better waterfall class (spill_lpc, 0 first) and then the busier node by
            // measured use (lpc_hundredths) win, so the best box fills until its free work drops out of the band and
            // only then does work spill; an idle box stays idle for autosleep. Off: the most declared capacity wins.
            // placement.pack_sleepable_last (12-15 11:59Z: the one node with autowake held 3 jobs beside an always-on node
            // of its class at load 1.3, so it never went quiet): within a class an always-on node fills before one
            // autosleep can turn off, however busy that one is.
            let pack = self.pack_first(snapshot);
            let choose = |sleepable_last: bool| *pool.iter().filter(|c| c.work >= floor).max_by(|a, b| {
                let packed = if pack {
                    b.spill_lpc.total_cmp(&a.spill_lpc)
                        .then_with(|| if sleepable_last { b.can_sleep.cmp(&a.can_sleep) } else { std::cmp::Ordering::Equal })
                        .then_with(|| a.lpc_hundredths.total_cmp(&b.lpc_hundredths))
                } else { std::cmp::Ordering::Equal };
                packed.then_with(|| a.static_work.total_cmp(&b.static_work))
                    .then_with(|| b.spill_lpc.total_cmp(&a.spill_lpc))
                    .then_with(|| a.work.total_cmp(&b.work))
                    .then_with(|| b.load_milli.cmp(&a.load_milli))
                    .then_with(|| b.host.cmp(&a.host))
            }).unwrap_or(&best);
            let busier = choose(false);
            let pick = if self.pack_sleepable_last(snapshot) { choose(true) } else { busier };
            let packed = pack && (pick.spill_lpc < best.spill_lpc || (pick.spill_lpc == best.spill_lpc && pick.lpc_hundredths > best.lpc_hundredths));
            let note = if pick.host != busier.host {
                Some(format!(
                    "near-tie: {}'s work {:.3} and {}'s {:.3} are within placement.rank_tie_margin {} of {}'s {:.3}; placement.pack_sleepable_last keeps {} free to sleep (class {}, {:.0}% used; {} {:.0}% used)",
                    pick.host, pick.work, busier.host, busier.work, margin, best.host, best.work, busier.host, busier.spill_lpc, busier.lpc_hundredths, pick.host, pick.lpc_hundredths
                ))
            } else if pick.host == best.host {
                None
            } else if packed {
                Some(format!(
                    "near-tie: {}'s work {:.3} is within placement.rank_tie_margin {} of {}'s {:.3}; placement.pack_first fills {} (class {}, {:.0}% used) before {} (class {}, {:.0}% used)",
                    pick.host, pick.work, margin, best.host, best.work, pick.host, pick.spill_lpc, pick.lpc_hundredths, best.host, best.spill_lpc, best.lpc_hundredths
                ))
            } else {
                Some(format!(
                    "near-tie: {}'s work {:.3} is within placement.rank_tie_margin {} of {}'s {:.3}; at the declared core speeds {} does {:.3} to {:.3}",
                    pick.host, pick.work, margin, best.host, best.work, pick.host, pick.static_work, best.static_work
                ))
            };
            (pick, note)
        } else {
            (best, None)
        };
        let lapse = runq_lapsed.zip(runq_read.get(&pick.host).copied()).filter(|(bound, read)| read > bound).map(|(bound, read)| format!(
            "{} at {read:.2} busy cores per thread, past placement.gate_max_runq_per_core {bound}: a calm node not required after {}s (placement.timing_patience_s)",
            pick.host, needs.waited_s
        ));
        // gen3's relaxed-floor note: the job says it started under its floor, and at what declared speed.
        let under_floor = relaxed_floor.filter(|_| !pick.meets_floor).map(|fl| {
            let declared = nodes.get(&pick.host).and_then(|n| n.catalog_speed_milli).map_or_else(|| "an undeclared speed".to_owned(), |c| format!("{}", f64::from(c) / 1000.0));
            let how = relax_now.clone().unwrap_or_else(|| format!("relaxed after {}s ({patience_key} {floor_patience_s})", needs.waited_s));
            format!("floor {} {how}: {} at {declared}", f64::from(fl) / 1000.0, pick.host)
        });
        let finish_note = pick.finish_s.filter(|_| by_finish).map(|s| {
            let runner = earliest.filter(|(_, c)| c.host != pick.host).or(next).map_or_else(|| "none".to_owned(), |(t, c)| {
                let mut text = format!("{} in {} s", c.host, t.ceil());
                if t < s {
                    text.push_str(&format!("; finish tie within placement.rank_tie_margin {margin}: work rank chose {} (work {:.3} vs {:.3}, declared {:.3} vs {:.3})",
                        pick.host, pick.work, c.work, pick.static_work, c.static_work));
                }
                text
            });
            format!("expected finish on {} in {} s (learned walls of {}, lean {lean:?}); runner-up {runner}", pick.host, s.ceil(),
                learn.map_or_else(|| "?".to_owned(), |f| self.finish_pool_note(snapshot, &f)))
        });
        // placement.finish_wait_max_s (gen3 367116a7d8 _finish_choice): a node full now whose running jobs are expected to
        // free the job's least soon enough to finish it sooner than the pick holds the job, bounded from its queueing.
        // Use the same floor as admission: a land gate keeps its hard floor here too, so it holds only for nodes at or above it.
        let hold_needs = PlacementNeeds { min_core_speed_milli: floor_milli, ..needs };
        if let Some((why, hold)) = learn.zip(pick.finish_s).and_then(|(f, here)| self.finish_hold(snapshot, &f, lean, &full, &pick.host, here, min_cores, hold_needs, pin_host, exclude_hosts, self.dispatch_urgency(land_priority, priority), now)) {
            let mut blocker = QueueBlocker::bare(why, Some(pick.host.clone()), min_cores);
            blocker.grant_debt = grant_debt();
            blocker.claims_short = short_of.into_iter().filter(|s| s.host == hold.host).collect();
            blocker.finish_hold = Some(hold);
            return Placement::blocked(blocker);
        }
        let pin_note = pin_host.zip(pin_fallback).filter(|(pin, _)| *pin != pick.host).map(|(pin, why)| {
            format!("ran on {}, not {pin} (preference fell back after {} s: {why}; node.pin_patience_s {}; --strict WHY or `fab {pin} VERB` holds a pin)",
                pick.host, needs.pin_waited_ms / 1000, patience_ms / 1000)
        });
        let note = [pin_note, finish_note, note, lapse, under_floor].into_iter().flatten().reduce(|a, b| format!("{a}; {b}"));
        // The calm gate's outcome on the node it chose: applied only on a fresh sample it judged (never on a missing one).
        let calm = runq_set.map(|bound| {
            let node = nodes.get(&pick.host);
            let sample = runq_read.get(&pick.host).copied().zip(node.and_then(|n| Self::reading_age(&self.config, n, now).ok()));
            let io = node.filter(|n| Self::reading_age(&self.config, n, now).is_ok()).and_then(|n| n.io_pressure_full_pct);
            crate::gate_calm::CalmResult::judged(&pick.host, bound, io_bar, runq_lapsed.is_some(), sample, io, needs.waited_s, gcfg.timing_patience_s)
        });
        Placement::selected(pick.host.clone(), pick.fit.clone(), max_cores, note, calm)
    }

    /// Cores busy in `node`'s last reading that a land gate gets back without waiting for the next one: what live borrowers
    /// hold of its land reserve's lent cores (reserve_yield_round takes them back once the gate waits short there), the
    /// whole claim of a job already yielding, and the cores of attempts that ended there since the reading. 12-14 15:58Z:
    /// a p0 gate sat 4m29s unplaced on a 48-thread node's runq 1.00 past placement.gate_max_runq_per_core 0.7 while bulk held its
    /// land reserve of 8; the runq bar refused it before its claim wait was recorded, so the reserve never asked for its
    /// cores back.
    fn land_gives_back(snap: &StoreSnapshot, node: &NodeRecord) -> u32 {
        let host = node.host.as_str();
        let live: u32 = snap.jobs.values()
            .filter(|j| matches!(j.state, JobState::Dispatched | JobState::Running) && j.assigned_host.as_deref() == Some(host))
            .map(|j| {
                let yielding = j.extra.get(crate::reserves::YIELD_KEY).is_some_and(|y| y.get("attempt").and_then(Value::as_str) == j.current_attempt_id.as_deref());
                if yielding { return j.allocated_cores; }
                crate::reserves::borrow_of(&j.extra).filter(|(h, _, _)| h == host)
                    .and_then(|(_, kinds, _)| kinds.get(&crate::reserves::Kind::Land).copied()).unwrap_or(0)
            }).sum();
        let at = node.measured_at_ms.unwrap_or(0);
        let ended: u32 = snap.attempts.values().filter(|a| a.host == host && a.started_ms <= at && a.finished_ms.is_some_and(|f| f > at)).map(|a| a.cores).sum();
        live.saturating_add(ended).min(node.total_cores)
    }

    /// The node let calm for the oldest land gate waiting on placement.gate_max_runq_per_core, and the words ordinary work
    /// is refused there with (placement.gate_calm_hold): of the nodes it could start on once fab's own jobs end there (its
    /// floor, its disk, `pin_can_drain`; never one whose load outside fab alone is past the bar), the one least over the
    /// bar. None while a node it may use already reads calm (the gate then waits on something else), and past
    /// placement.timing_patience_s, when the gate places as any job does.
    fn calm_hold(&self, store: &dyn FabStore, nodes: &BTreeMap<String, NodeRecord>, gcfg: &crate::gate_calm::GateCalmConfig, land_floor_milli: u32, asking: &str, now: u64) -> Option<(String, String)> {
        let bound = gcfg.gate_max_runq_per_core.filter(|_| gcfg.gate_calm_hold)?;
        let snap = store.snapshot();
        let floor_of = |j: &JobRecord| j.extra.get("min_core_speed_milli").and_then(Value::as_u64).filter(|&f| f > 0);
        let (gate, waited_s) = snap.jobs.values()
            .filter(|j| j.state == JobState::Accepted && j.assigned_host.is_none() && j.queued_ms > 0 && j.job_id != asking
                && !(j.strict && j.pin_host.is_some()) && (j.land_priority || self.job_class(j) != "bulk")
                && (j.extra.contains_key(WALL_KEY) || floor_of(j).is_some()))
            .map(|j| (j, now.saturating_sub(j.queued_ms) / 1000))
            .filter(|(_, w)| *w < gcfg.timing_patience_s)
            .min_by_key(|(j, _)| (j.queued_ms, j.job_id.clone()))?;
        let floor = floor_of(gate).unwrap_or(u64::from(land_floor_milli));
        let mut best: Option<(f64, &NodeRecord)> = None;
        for node in nodes.values() {
            if !Self::node_auto_place(node) || u64::from(node.catalog_speed_milli.unwrap_or(1000)) < floor || !self.pin_can_drain(store, node, gate, now) { continue; }
            let Some(busy) = Self::busy_per_thread(&self.config, node, now) else { continue };
            let threads = f64::from(node.total_cores.max(1));
            if node.disk_total_bytes > 0 {
                let (claims, _, _) = self.disk_claims_summary(store, &node.host, &gate.job_id, now);
                let need = self.scratch_need_on(snap, gate, &node.host).saturating_add(claims)
                    .saturating_add(self.config.node_min_free_gb.saturating_mul(crate::BYTES_PER_GIB));
                if node.disk_total_bytes.saturating_sub(node.disk_used_bytes) < need { continue; }
            }
            let ours: u32 = snap.jobs.values().filter(|j| j.state.is_live() && j.assigned_host.as_deref() == Some(node.host.as_str())).map(|j| j.allocated_cores).sum();
            if busy - f64::from(ours) / threads > bound { continue; }
            let read = (busy - f64::from(Self::land_gives_back(snap, node)) / threads).max(0.0);
            if read <= bound { return None; }
            if best.is_none_or(|(b, _)| read < b) { best = Some((read, node)); }
        }
        let (read, node) = best?;
        Some((node.host.clone(), crate::gate_calm::calm_hold_refusal(&node.host, &gate.job_id, waited_s, read, bound, gcfg.timing_patience_s)))
    }

    /// A node's measured busy cores per thread (gen3 NodeRunner._timing_load over the probe's /proc/stat window): its
    /// fresh idle share, else its fresh 1-minute load, over its threads; None with no fresh reading (no evidence of a busy
    /// node).
    fn busy_per_thread(config: &FabConfig, node: &NodeRecord, now: u64) -> Option<f64> {
        if node.total_cores == 0 || Self::reading_age(config, node, now).is_err() { return None; }
        let threads = f64::from(node.total_cores);
        let busy = node.measured_idle_pct.filter(|p| p.is_finite()).map(|idle| (100.0 - idle.clamp(0.0, 100.0)) / 100.0 * threads)
            .or(node.measured_load_1m.filter(|l| l.is_finite()).map(|l| l.max(0.0)))?;
        Some(busy / threads)
    }

    fn checkout_provenance(&self, job: &JobRecord, legacy_source_less: bool) -> Result<Option<(PathBuf, String)>, FabError> {
        match (job.workdir.as_ref(), job.extra.get("tip"), job.extra.get("source_bare_dir")) {
            // With an explicit workdir the old tip, if any, was informational, not a pin.
            (Some(_), None | Some(Value::Null | Value::String(_)), None) | (None, Some(Value::Null), None) => Ok(None),
            (None, None, None) if legacy_source_less => Ok(None),
            (None, None, None) => Err(FabError::bad_request("missing checkout provenance: resubmit the legacy job")),
            (None, Some(Value::String(tip)), Some(Value::String(bare))) if fleetd_gates::GitOid::from_hex(tip).is_some() => {
                let expected = SourceStore::bare_repo_path(&self.config.data_dir.join("repos"), &job.project, &job.repo)?;
                if expected.as_os_str() != bare.as_str() {
                    return Err(FabError::bad_request("checkout provenance names the wrong source"));
                }
                Ok(Some((expected, tip.clone())))
            }
            _ => Err(FabError::bad_request("invalid checkout provenance")),
        }
    }

    fn extract_u64_extra(extra: &BTreeMap<String, Value>, key: &str, res_key: &str) -> Option<u64> {
        extra.get(key).and_then(Value::as_u64)
            .or_else(|| extra.get("resources").and_then(|r| r.get(res_key)).and_then(Value::as_u64))
    }

    fn build_memory_props(&self, extra: &BTreeMap<String, Value>, phys_ram_bytes: u64) -> Vec<String> {
        let ask = Self::extract_u64_extra(extra, "memory_ask_bytes", "memory_bytes")
            .or_else(|| extra.get("memory_bytes").and_then(Value::as_u64));
        let hot_in_ram = if extra.contains_key("hot_in_ram") {
            extra.get("hot_in_ram").and_then(Value::as_bool)
        } else if extra.contains_key("mountinfo_path") { None } else { Some(false) };
        node_runner::memory_props(&MemoryPropsDoc {
            root: self.config.data_dir.clone(), hot_in_ram,
            mountinfo_path: extra.get("mountinfo_path").and_then(Value::as_str).map(PathBuf::from),
            memory_bytes_asked: ask,
            isolated_memory_bytes: Self::extract_u64_extra(extra, "isolated_memory_bytes", "isolated_memory_bytes"),
            tmp_tmpfs_mb: extra.get("tmp_tmpfs_mb").and_then(Value::as_u64).or(Some(0)),
            unsandboxed: requirements::effective_unsandboxed(extra),
            user_manager: requirements::effective_user_manager(extra),
            phys_ram_mb: (phys_ram_bytes > 0).then_some(phys_ram_bytes / (1 << 20)),
            ..MemoryPropsDoc::default()
        })
    }

    fn counts_toward_dispatch_caps(job: &JobRecord) -> bool {
        job.state.is_live() && job.state != JobState::Accepted
    }

    /// The dispatch caps' pass-over reason for a job of `project` by `actor`, `exclude` being the job the round is placing
    /// (None at submit, before the job is a row).
    fn check_pass_over(&self, snap: &StoreSnapshot, project: &str, actor: &str, exclude: Option<&str>) -> Option<String> {
        let caps = self.config.dispatch_caps;
        let (mut total, mut proj, mut caller, mut launching) = (0usize, 0usize, 0usize, 0usize);
        // gen3 engine.py dispatch.max_inflight* count DISPATCHED through UNKNOWN: a job a restart or a lost node left
        // UNKNOWN may still run on its node (JobState::is_live less the queue). Not the job being placed: counting it held
        // the very job the cap was waiting on. A job an overrun moved is ACCEPTED again (back_to_queue), queued work.
        for j in snap.jobs.values().filter(|j| exclude != Some(j.job_id.as_str()) && Self::counts_toward_dispatch_caps(j)) {
            total += 1;
            if j.project == project { proj += 1; }
            if j.submitted_by == actor { caller += 1; }
            if j.state == JobState::Dispatched { launching += 1; }
        }
        grant_release::classify_pass_over(total, proj, caller >= caps.max_inflight_per_caller, actor, launching, caps)
            .map(|c| grant_release::pass_over_reason(&c))
    }

    // Keep the wire precision for core_range, including after the request becomes a job.
    // A stale original ask must not override a different ceiling after a resize.
    fn fractional_ask(extra: &BTreeMap<String, Value>, max: u32) -> Option<u64> {
        Self::extract_u64_extra(extra, "cpu_millicores_asked", "cpu_millicores")
            .filter(|m| !m.is_multiple_of(1000) && m.div_ceil(1000) == u64::from(max))
    }

    /// The core ask the grant round holds a placed job to (`grant_release`), from its submit's cores and record fields.
    fn core_ask_of(land_priority: bool, min_cores: u32, max_cores: u32, strict: bool, extra: &BTreeMap<String, Value>) -> CoreAsk {
        CoreAsk {
            cpu_millicores: Self::fractional_ask(extra, max_cores).unwrap_or(u64::from(max_cores) * 1000),
            cpu_min_millicores: extra.get("cpu_min_millicores").and_then(Value::as_u64)
                .or_else(|| (min_cores < max_cores).then_some(u64::from(min_cores) * 1000)),
            cores_exact: extra.get("cores_exact").and_then(Value::as_str).map(str::to_owned),
            // A gate's own submit marks it either way (gen3 seat_ask reads doc["gate"]): its size is fab's, never a seat's.
            is_gate: extra.get("is_gate").and_then(Value::as_bool).unwrap_or(false) || extra.get("gate").is_some_and(Value::is_object),
            strict,
            job_class: extra.get("job_class").and_then(Value::as_str).map(str::to_owned)
                .unwrap_or_else(|| if land_priority { "land".to_owned() } else { "bulk".to_owned() }),
        }
    }

    // Key-only keepers and push proofs must have the same class here as at placement.
    fn grant_ask(&self, land: bool, min: u32, max: u32, strict: bool, extra: &BTreeMap<String, Value>) -> CoreAsk {
        let mut ask = Self::core_ask_of(land, min, max, strict, extra);
        if self.config.grant_policy.gate_keeps_width {
            let class = self.job_class_of(land, extra);
            if class != "bulk" { ask.job_class = class.to_owned(); }
        }
        ask
    }

    /// Whether a job's grant can shrink for an outranking waiter: exactly the grants `outranked_room` shrinks (a core range whose least,
    /// at least job.grant_release_floor_cores, is under its most; never an exact ask). A reserve lends such work the part of
    /// its grant above its least (crate::reserves).
    fn shrinkable(&self, land_priority: bool, min_cores: u32, max_cores: u32, strict: bool, extra: &BTreeMap<String, Value>) -> bool {
        let policy = &self.config.grant_policy;
        let ask = self.grant_ask(land_priority, min_cores, max_cores, strict, extra);
        (!policy.gate_keeps_width || grant_release::seat_ask(&ask, policy)) && self.elastic_range(&ask)
    }

    /// Whether fab may stop a job and requeue it for a reserve's owner (crate::reserves), so a reserve may lend it its least
    /// too: the work the retired p0 bump took back (bulk, or a normal push-proof pre-gate; never p0, land work, a gate, a
    /// LAND, a pin or an exact ask), and under placement.gate_preempt_max bumps. Lower priority alone is no such licence.
    fn restartable(&self, snap: &StoreSnapshot, job: &JobRecord) -> bool {
        let bumps = job.extra.get("preempt_count").and_then(Value::as_u64).unwrap_or(0);
        let max = self.live_setting(snap, "placement.gate_preempt_max").and_then(Value::as_u64).unwrap_or(DEFAULT_GATE_PREEMPT_MAX);
        (max == 0 || bumps < max) && self.restartable_ask(job.pin_host.as_deref(), job.land_priority, &job.priority, job.min_cores, job.max_cores, job.strict, &job.extra)
    }

    /// `restartable` of an ask before it has a record (no bumps yet).
    #[allow(clippy::too_many_arguments)]
    fn restartable_ask(&self, pin_host: Option<&str>, land_priority: bool, priority: &str, min: u32, max: u32, strict: bool, extra: &BTreeMap<String, Value>) -> bool {
        priority != "p0" && !land_priority && pin_host.is_none()
            && matches!(self.job_class_of(land_priority, extra), "bulk" | "push-proof")
            && extra.get("gate").is_none_or(Value::is_null) && extra.get("kind").and_then(Value::as_str) != Some("LAND")
            && self.elastic_range(&Self::core_ask_of(land_priority, min, max, strict, extra))
    }

    // Requeuing an eligible young pre-gate whole is distinct from resizing it in place.
    fn elastic_range(&self, ask: &CoreAsk) -> bool {
        let policy = &self.config.grant_policy;
        grant_release::core_range(ask, policy)
            .is_some_and(|(least, most)| least.max(policy.grant_release_floor_cores) < most)
    }

    fn record_placed_claims(&self, host: &str, job: &JobRecord, allocated_cores: u32, placed: u32, ts_ms: u64) {
        let (extra, job_id) = (&job.extra, &job.job_id);
        let (land_priority, min_cores, max_cores, strict) = (job.land_priority, job.min_cores, job.max_cores, job.strict);
        let mem_ask = Self::extract_u64_extra(extra, "memory_ask_bytes", "memory_bytes").unwrap_or(0);
        let mem_need = extra.get("memory_need_bytes").and_then(Value::as_u64).unwrap_or(mem_ask);
        if mem_need > 0 || mem_ask > 0 {
            if let Ok(mut claims) = self.memory_claims.lock() {
                claims.memory_needs.insert(job_id.to_owned(), MemoryNeedEntry { host: host.to_owned(), need_bytes: mem_need.max(mem_ask), ask_bytes: mem_ask });
            }
        }
        let ask = self.grant_ask(land_priority, min_cores, max_cores, strict, extra);
        let now_s = ts_ms as f64 / 1000.0;
        if let Ok(mut states) = self.grant_states.lock() {
            states.insert(job_id.to_owned(), RunningJobGrantState {
                ask, granted: Some(allocated_cores), claim_placed: Some(placed), claim_ceiling: None, p0_idle_floor: 0,
                claim_core_s: None, claim_since_s: Some(now_s), running_since_s: Some(now_s),
                grant_by: None, unmetered: Vec::new(), docker_metered: false,
            });
        }
    }

    fn unplace_job_claims(&self, job_id: &str) {
        if let Ok(mut c) = self.memory_claims.lock() { c.unplace(job_id); }
        if let Ok(mut g) = self.grant_states.lock() { g.remove(job_id); }
        if let Ok(mut s) = self.cpu_samples.lock() { s.remove(job_id); }
    }

    /// Update live placement toggle switches on the active claim tracker / resource book.
    pub fn set_placement_toggle(&self, key: &str, enabled: bool) -> Result<(), FabError> {
        match key {
            "placement.memory_claims_used" => self.memory_claims.lock().map_err(|_| FabError::internal("memory claims lock poisoned"))?.policy.memory_claims_used = enabled,
            "placement.memory_claims" => self.memory_claims.lock().map_err(|_| FabError::internal("memory claims lock poisoned"))?.policy.memory_claims = enabled,
            "placement.scratch_family_prior" => self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?.policy.scratch_family_prior = enabled,
            compiler_use::BASH_COLD_SCOPE => self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?.policy.scratch_bash_cold_scoped_prior = enabled,
            "placement.memory_family_prior" => self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?.policy.memory_family_prior = enabled,
            "placement.learned_memory" => self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?.policy.learned_memory = enabled,
            "placement.learned_scratch" => self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?.policy.learned_scratch = enabled,
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn set_bash_cold_prior_kinds(&self, count: usize) -> Result<(), FabError> {
        self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?
            .policy.scratch_bash_cold_prior_kinds = count;
        Ok(())
    }

    /// Update live `placement.job_tmp_min_mb` floor on this engine.
    pub fn set_job_tmp_min_mb(&self, mb: u64) {
        self.job_tmp_min_mb.store(mb, Ordering::SeqCst);
    }

    pub fn set_disk_full_requeue(&self, enabled: bool) { self.disk_full_requeue.store(enabled, Ordering::SeqCst); }

    /// Expose live `jobmeter::Pool` waiting/refusal stats and non-lossless bound notice.
    pub fn jobmeter_stats(&self) -> Value {
        let w = self.attempt_pool.waiting();
        json!({ "waiting": w.depth, "oldest_age_s": w.oldest_age_s, "refused": w.refused, "lossless": w.lossless, "bound_note": w.bound_note })
    }

    /// The hot-disk placement flags this fabd runs now (fabd.json, then config.set), under their setting names: what the
    /// fabd-node pass reads after a restart before it lifts the boot fence (admin.dispatch reports it).
    pub fn effective_disk_policy(&self) -> Value {
        let dp = self.disk_policy.lock().map(|g| g.clone()).unwrap_or_else(|_| self.config.disk_policy.clone());
        json!({ "placement.disk_claims": dp.disk_claims, "placement.disk_claims_written": dp.disk_claims_written, "placement.learned_scratch": dp.learned_scratch })
    }

    /// Update live hot-disk placement flags (`placement.disk_claims`, `learned_scratch`, `disk_claims_written`).
    pub fn set_disk_policy_flag(&self, key: &str, enabled: bool) -> Result<(), FabError> {
        let mut dp = self.disk_policy.lock().map_err(|_| FabError::internal("disk policy lock poisoned"))?;
        match key {
            "placement.disk_claims" => dp.disk_claims = enabled,
            "placement.disk_claims_written" => dp.disk_claims_written = enabled,
            "placement.learned_scratch" => {
                dp.learned_scratch = enabled;
                self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?.policy.learned_scratch = enabled;
            }
            _ => {}
        }
        Ok(())
    }

    /// Feed `LOOKUP_SH` output into live `node_runner::NodeRunnerClaims` and the single durable disk-claim path.
    pub fn apply_lookup_output(&self, output: &str) -> Result<(String, BTreeMap<String, LookupObservation>), FabError> {
        let (boot, obs) = self.memory_claims.lock().map_err(|_| FabError::internal("memory claims lock poisoned"))?.apply_lookup_output(output)?;
        if let Ok(mut guard) = self.store.lock() {
            let mut updated = false;
            for item in obs.values().filter(|o| o.state == "running") {
                if let Some(job) = guard.snapshot_mut().jobs.get_mut(&item.key) {
                    if let Some(m) = item.memory_used_bytes { job.extra.insert("observed_memory_bytes".to_owned(), json!(m)); updated = true; }
                    // Its written-v1 sum (room + target, unsplit) carries no sample time: a cached walk could pass for fresh
                    // (codex 54381f78). It only raises the attempt's high water, a lower bound on its peak whenever it was
                    // read, and never replaces the sweep's split, timed reading (disk_reading).
                    if let (Some(w), Some(att)) = (item.written_bytes, job.current_attempt_id.clone()) {
                        updated |= Self::raise_disk_hw(job, &att, |hw| hw.total = hw.total.max(w));
                    }
                }
            }
            let mut completed = Vec::new();
            for item in obs.values() {
                let Some(resources) = &item.terminal_resources else { continue };
                let snap = guard.snapshot_mut();
                // Attempt ids survive retries. A job-keyed row is unambiguous only before its first retry.
                let attempt_id = snap.attempts.get(&item.key).map(|a| a.attempt_id.clone()).or_else(|| {
                    snap.jobs.get(&item.key).filter(|j| j.attempt_seq() == 1)?.current_attempt_id.clone()
                });
                let Some(attempt) = attempt_id.as_ref().and_then(|id| snap.attempts.get_mut(id)) else { continue };
                let Some(job) = snap.jobs.get_mut(&attempt.job_id) else { continue };
                if job.current_attempt_id.as_ref() != attempt_id.as_ref() || attempt.state == JobState::Cancelled { continue; }
                attempt.extra.insert("terminal_resources".into(), json!(resources));
                // The job record is what a restart keeps (book_sample, boot_book).
                job.extra.insert("terminal_resources".into(), json!(resources));
                updated = true;
                if matches!(job.state, JobState::Succeeded | JobState::Failed) && attempt.exit_code.is_some() {
                    if let Some((key, sample, true)) = Self::book_sample(&self.config, job) { completed.push((key, sample)); }
                }
            }
            if updated { guard.commit()?; }
            drop(guard);
            if !completed.is_empty() {
                let mut book = self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?;
                for (key, sample) in completed { book.learn_terminal(key, sample); }
            }
        }
        Ok((boot, obs))
    }

    /// Service config.set overrides last for this process only. After restart the daemon reads its startup
    /// policy again, including placement.reserves rendered by the fabd-node door from fabd_node.reserves.
    fn live_setting<'a>(&'a self, snap: &'a StoreSnapshot, key: &str) -> Option<&'a Value> {
        snap.settings.get(key).or_else(|| self.config.extra.get(key))
    }

    /// When the newest live job on `host` (other than `exclude_key`) started: its attempt's start, or `now` for one
    /// dispatched with no attempt yet.
    fn newest_start_ms(snap: &StoreSnapshot, host: &str, exclude_key: &str, now: u64) -> Option<u64> {
        snap.jobs.values()
            .filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != exclude_key
                && matches!(j.state, JobState::Dispatched | JobState::Running))
            .filter_map(|j| match j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)) {
                Some(a) => Some(a.started_ms),
                None => (j.state == JobState::Dispatched).then_some(now),
            })
            .max()
    }

    /// placement.admit_io_pressure_max_pct as it stands now: the value config.set wrote (validated 0..=100 there), else
    /// the bar this fabd started with. capacity.read reports the same value (server.rs), so the bar a reader sees is the
    /// bar placement, claim stretch and resize refuse at.
    fn stall_bar(&self, snap: &StoreSnapshot) -> f64 {
        self.live_setting(snap, "placement.admit_io_pressure_max_pct").and_then(Value::as_f64)
            .filter(|f| f.is_finite() && (0.0..=100.0).contains(f))
            .unwrap_or(self.config.admit_io_pressure_max_pct)
    }

    /// Per node, the scratch a job of `key` whose `target` is a warm slot needs there when the slot its lease takes
    /// (`next_slots`) nets it under the any-node figure `cold` (ScratchBook::scratch_need_on); a node not in the map pays
    /// `cold`. Until 12-15 a node where another live job of the repo ran paid `cold`, whatever its next slot held.
    /// placement.leased_slot_net_of_existing false (the rollback) charges every node `cold`; a run older than
    /// placement.leased_slot_fresh_s never nets.
    /// A gc pass may sweep any unleased slot (gen3 80b289d89c `_forget_slots`): a node nets nothing from a reading taken
    /// at or before its last gc pass ended (`gc_ended_ms`, set by node.gc), while one runs there (`gc_started_ms` past
    /// `gc_ended_ms`), or before this fabd's start + node.gc_timeout_s (a pass a stop cut may still run, unseen here).
    fn scratch_by_host(&self, snap: &StoreSnapshot, job_id: &str, key: &KindKey, target: &CargoTarget, ask: u64, cold: u64) -> BTreeMap<String, WarmNeed> {
        let setting = |k: &str| self.live_setting(snap, k);
        let on = setting("placement.leased_slot_net_of_existing").and_then(Value::as_bool).unwrap_or(true);
        let CargoTarget::Warm { slot_max_gb, .. } = target else { return BTreeMap::new() };
        if !on { return BTreeMap::new(); }
        let fresh_ms = setting("placement.leased_slot_fresh_s").and_then(Value::as_u64).unwrap_or(DEFAULT_LEASED_SLOT_FRESH_S).saturating_mul(1000);
        let gc_timeout_ms = setting("node.gc_timeout_s").and_then(Value::as_u64).unwrap_or(DEFAULT_NODE_GC_TIMEOUT_S).saturating_mul(1000);
        let Ok(book) = self.scratch_book.lock() else { return BTreeMap::new() };
        let now = now_ms();
        snap.nodes.iter().filter_map(|(host, node)| {
                let mark = |k: &str| node.extra.get(k).and_then(Value::as_u64).unwrap_or(0);
                let (gc_started, gc_ended) = (mark("gc_started_ms"), mark("gc_ended_ms"));
                if gc_started > gc_ended { return None; }
                let not_before = gc_ended.max(self.started_ms.saturating_add(gc_timeout_ms));
                let slots = Self::next_slots(snap, job_id, key, host, node_runner::warm_slots_on(&self.config, *slot_max_gb, node.disk_total_bytes))?;
                Some((host.clone(), book.scratch_need_on(key, host, &slots, ask, cold, now, fresh_ms, not_before)?))
            })
            .collect()
    }

    /// The hot disk queued `job` needs to start on `host`, as its own placement reads it (`PlacementNeeds::on_host`).
    fn scratch_need_on(&self, snap: &StoreSnapshot, job: &JobRecord, host: &str) -> u64 {
        let ask = job.extra.get("scratch_ask_bytes").and_then(Value::as_u64).unwrap_or(job.scratch_bytes);
        let cold = job.extra.get("scratch_need_bytes").and_then(Value::as_u64).unwrap_or(job.scratch_bytes).max(job.scratch_bytes);
        self.scratch_by_host(snap, &job.job_id, &Self::slot_key(job), &CargoTarget::for_job(job), ask, cold).get(host).map_or(cold, |w| w.need)
    }

    /// The warm slots the next lease of `key`'s repo on `host` may take, of the `cap` there: the lowest that no live job
    /// of the repo holds (node_runner _ct_lease). A holder's slot is its target path as the node read it (`disk_reading`);
    /// one not read yet (just placed, UNKNOWN, or building cold past a full set) may hold the lowest free slot or none, so
    /// each adds the next free one, and the need is the most over them (gen3 1b6cf1bd0c: the least the slots 0..H hold).
    /// A job that never leases (CargoTarget) holds none. None when the cap leaves fewer: the lease may wait or build cold.
    fn next_slots(snap: &StoreSnapshot, job_id: &str, key: &KindKey, host: &str, cap: u64) -> Option<Vec<u64>> {
        let (mut held, mut unread) = (BTreeSet::new(), 0usize);
        for j in snap.jobs.values().filter(|j| j.job_id != job_id && j.project == key.project && j.repo == key.repo
            && j.assigned_host.as_deref() == Some(host) && j.state.is_live()) {
            let CargoTarget::Warm { repo_key, .. } = CargoTarget::for_job(j) else { continue };
            let reading = j.extra.get("disk_reading").and_then(|v| serde_json::from_value::<DiskReading>(v.clone()).ok())
                .filter(|r| r.obs.target_kind == "slot" && j.current_attempt_id.as_deref() == Some(r.attempt.as_str()));
            match reading.and_then(|r| slot_index(r.obs.target.as_deref()?, &repo_key)) {
                Some(index) => { held.insert(index); }
                None => unread += 1,
            }
        }
        let free: Vec<u64> = (0..cap).filter(|i| !held.contains(i)).take(unread + 1).collect();
        (free.len() == unread + 1).then_some(free)
    }

    /// One charge for placement, refusals and GC preview. Never subtract written bytes from a promise:
    /// cleanup cannot lower a peak. A slot already has its own custody accounting in disk_claim_of.
    fn charged_disk(&self, snap: &StoreSnapshot, job: &JobRecord, slots: Option<&crate::probe::SlotNow>, now: u64) -> DiskClaim {
        let mut c = Self::disk_claim_of(job, slots);
        if job.state != JobState::Running || job.extra.contains_key(SLOT_LEASE_KEY)
            || self.live_setting(snap, MEASURED_CLAIM).and_then(Value::as_bool) != Some(true) { return c; }
        if let Some(bytes) = self.peak_charge(snap, job, c.high_water, now) { c.claim = bytes; }
        c
    }

    fn peak_charge(&self, snap: &StoreSnapshot, job: &JobRecord, peak: Option<u64>, now: u64) -> Option<u64> {
        let src = job.extra.get("disk_claim_source")?.as_str()?;
        if src != "kind end use" && !src.starts_with("family p90 ") { return None; }
        let id = job.current_attempt_id.as_ref()?;
        let attempt = snap.attempts.get(id)?;
        if attempt.state != JobState::Running || attempt.job_id != job.job_id || attempt.attempt_id != *id
            || job.assigned_host.as_ref() != Some(&attempt.host) || attempt.finished_ms.is_some() { return None; }
        let reading: DiskReading = serde_json::from_value(job.extra.get("disk_reading")?.clone()).ok()?;
        let obs = &reading.obs;
        let peak = peak?;
        if reading.attempt != *id || obs.lease_bytes.is_some() || peak == 0 || peak < obs.total()
            || (obs.target_kind == "room" && obs.target.is_some())
            || !matches!((obs.target_kind.as_str(), obs.target_bytes), ("room", None) | ("other", Some(_))) { return None; }
        let since = job.extra.get("disk_peak_since_ms")?.as_u64()?;
        let settle = self.live_setting(snap, CLAIM_SETTLE).and_then(Value::as_u64).unwrap_or(DEFAULT_CLAIM_SETTLE_S);
        if since < attempt.started_ms || reading.at_ms.checked_sub(since)? < settle.saturating_mul(1000)
            || now.checked_sub(reading.at_ms)? > self.config.disk_written_fresh_s.saturating_mul(1000) { return None; }
        let median = job.extra.get("disk_family_p50_bytes")?.as_u64().filter(|m| *m > 0)?;
        let ask = job.extra.get("scratch_ask_bytes")?.as_u64()?;
        let growth = self.live_setting(snap, CLAIM_GROWTH).and_then(Value::as_f64).unwrap_or(DEFAULT_CLAIM_GROWTH);
        // Headroom proportional to the grant, on top of (not taken out of) the independent free-space floor.
        let cores = snap.nodes.get(&attempt.host)?.total_cores;
        if cores == 0 || job.allocated_cores == 0 { return None; }
        let share = self.config.node_min_free_gb.saturating_mul(crate::BYTES_PER_GIB)
            .saturating_mul(u64::from(job.allocated_cores)).div_ceil(u64::from(cores));
        let estimate = ((peak as f64 * growth).ceil() as u64).saturating_add(share);
        Some(estimate.min(job.scratch_bytes).max(peak).max(ask).max(median))
    }

    /// The gross promise before the optional running estimate (meld 1797104914).
    ///
    /// The gross claim is the job's whole need (`scratch_bytes`: its kind's learned peak, else a family prior or the unseen
    /// floor, never under its ask) for as long as it is live, an UNKNOWN attempt included: a reservation ends only on a
    /// proven exit or fenced custody. Nothing it already wrote is credited. 12-04..12-12 the answer swung five times
    /// between a whole claim and netting a written reading; every netting rule broke on one counterexample (codex
    /// 4441ff03, e6cbe589): a reading older than the free sample misses cleanup; one coherent with it still overcredits
    /// when the attempt frees what it wrote while other work writes as much (free unchanged); two du endpoints around a
    /// df do not prove what was allocated at the df.
    ///
    /// One credit stands (lead 12-13 19:2xZ, on codex's read of b4fcdec5c7): a running job whose lease the sweep read
    /// (`slot_lease`) claims its need over min(the bytes its slot held as it took it, the bytes its slot holds NOW),
    /// `now` being `slot_now`, read by the node probe in the one script that read the free space this placement judges,
    /// free first, then each leased slot (node_runner PROBE_SH `slot_now_kb`, probe::SlotNow). What it wrote past its
    /// lease is never credited (the min); what it removed of its lease comes back as refill at the next probe
    /// (`SlotTerms::need`); no reading older than the free sample is trusted (SlotNow::of holds it to that answer's
    /// figures). The free read and du are not atomic: writes between them can consume the admission margin.
    /// A known lease with no coherent slot reading claims cold: the placed claim may already assume a full slot.
    /// The disk reading and the attempt's high water are recorded on the job (`disk_reading`, `disk_hw`) and
    /// never subtracted. Only charged_disk may resize a learned estimate.
    pub fn disk_claim_of(job: &JobRecord, slot_now: Option<&crate::probe::SlotNow>) -> DiskClaim {
        let current = job.current_attempt_id.as_deref();
        let hw = job.extra.get("disk_hw").and_then(|v| serde_json::from_value::<DiskHighWater>(v.clone()).ok())
            .filter(|h| current == Some(h.attempt.as_str()));
        let lease = job.extra.get(SLOT_LEASE_KEY).and_then(|v| serde_json::from_value::<SlotLease>(v.clone()).ok())
            .filter(|l| current == Some(l.attempt.as_str()));
        let held = lease.as_ref().and(current).and_then(|att| slot_now?.slots.get(att).copied());
        let claim = match (&lease, held) {
            (Some(l), Some(now)) => l.terms.need(l.ask, l.cold, l.lease_bytes, now),
            (Some(l), None) if slot_now.is_some() => l.cold.max(job.scratch_bytes),
            _ => Self::cold_room_claim(job).unwrap_or(job.scratch_bytes),
        };
        DiskClaim { claim, high_water: hw.map(|h| h.total), slot_now: held }
    }

    /// The cold figure of a job placed over a warm slot (`scratch_slot_net`) that its node reads building in its own room
    /// (_ct_lease found none, or the checkout's times could not be set): past its need there, it is the build from nothing.
    fn cold_room_claim(job: &JobRecord) -> Option<u64> {
        let cold = job.extra.get("scratch_slot_net")?.get("cold_bytes")?.as_u64()?;
        let r: DiskReading = serde_json::from_value(job.extra.get("disk_reading")?.clone()).ok()?;
        (job.current_attempt_id.as_deref() == Some(r.attempt.as_str()) && r.obs.target_kind == "room" && r.obs.room_bytes > job.scratch_bytes)
            .then(|| cold.max(job.scratch_bytes))
    }

    /// Record a running attempt's hot-disk reading as the node sampled it (`disk_reading`) and raise its high water
    /// (`disk_hw`): never deducted from the claim; a settled peak may bound an estimate. True when the
    /// record changed. The sample's own time (now less its age) is kept, never restamped: a cached reading that has not
    /// moved is no new sample. Two rounds can overlap, so an older sample applied later still raises the high water but
    /// never replaces the newer timed reading.
    fn record_disk_reading(job: &mut JobRecord, attempt: &str, obs: &DiskObservation, now: u64) -> bool {
        let at_ms = now.saturating_sub(obs.age_s.saturating_mul(1000));
        let cur = job.extra.get("disk_reading").and_then(|v| serde_json::from_value::<DiskReading>(v.clone()).ok());
        let current = cur.filter(|c| c.attempt == attempt);
        if let Some(c) = &current {
            // The same sample read again (its age moved with the clock, to the second): nothing new.
            if c.obs.room_bytes == obs.room_bytes && c.obs.target_bytes == obs.target_bytes && c.at_ms.abs_diff(at_ms) < 2_000 { return false; }
            if c.at_ms > at_ms {
                return Self::raise_disk_hw(job, attempt, |hw| Self::raise_disk_hw_observation(hw, obs));
            }
        }
        // An untimed lookup may raise the peak but cannot start the settle clock. A retry starts over.
        if current.is_none() || !job.extra.contains_key("disk_peak_since_ms") {
            job.extra.insert("disk_peak_since_ms".into(), json!(at_ms));
        }
        job.extra.insert("disk_reading".to_owned(), json!(DiskReading { attempt: attempt.to_owned(), at_ms, obs: obs.clone() }));
        Self::raise_disk_hw(job, attempt, |hw| Self::raise_disk_hw_observation(hw, obs));
        true
    }

    fn raise_disk_hw_observation(hw: &mut DiskHighWater, obs: &DiskObservation) {
        hw.room = hw.room.max(obs.room_bytes);
        if obs.target_kind == "slot" { hw.growth = hw.growth.max(obs.target_bytes.zip(obs.lease_bytes).map(|(t, l)| t.saturating_sub(l))); }
        hw.total = hw.total.max(obs.total());
    }

    /// Raise `attempt`'s high water on its job (`disk_hw`, started over for a new attempt); true when it changed.
    fn raise_disk_hw(job: &mut JobRecord, attempt: &str, raise: impl FnOnce(&mut DiskHighWater)) -> bool {
        let old = job.extra.get("disk_hw").and_then(|v| serde_json::from_value::<DiskHighWater>(v.clone()).ok()).filter(|h| h.attempt == attempt);
        let mut hw = old.clone().unwrap_or_else(|| DiskHighWater { attempt: attempt.to_owned(), ..DiskHighWater::default() });
        raise(&mut hw);
        if old.as_ref() == Some(&hw) { return false; }
        job.extra.insert("disk_hw".to_owned(), json!(hw));
        true
    }

    /// A running job's warm-slot terms once its node has read the slot its lease took (`slot_lease`): the bytes that
    /// slot held as the job took it (measured under the lease before the payload starts, node_runner _ct_lease), and
    /// its kind's room, growth and own slot there (`ScratchBook::slot_terms`), with its cold figure and ask. Placement
    /// judged it by the slot it expected this lease to take (`scratch_by_host`); the lease is the fact. 12-13 18:02Z: N
    /// concurrent gates of one repo each claimed a whole slot their warm lease already held, one node's five land gates
    /// 137 GB, about 67 GB of it slot bytes on the disk before they started, and a P0 gate waited on 151 GB free. `disk_claim_of` credits these terms only against the slot as the node probe reads it now.
    /// Once per attempt; none when the book has no warm figure for its kind or its family. True when it changed.
    fn record_slot_lease(&self, job: &mut JobRecord, attempt: &str, obs: &DiskObservation) -> bool {
        let Some(lease_bytes) = obs.lease_bytes.filter(|_| obs.target_kind == "slot") else { return false };
        if job.extra.get(SLOT_LEASE_KEY).and_then(|n| n.get("attempt")).and_then(Value::as_str) == Some(attempt) { return false; }
        let Some(host) = job.assigned_host.clone() else { return false };
        let cold = job.extra.get("scratch_need_bytes").and_then(Value::as_u64).unwrap_or(job.scratch_bytes);
        let ask = job.extra.get("scratch_ask_bytes").and_then(Value::as_u64).unwrap_or(0);
        let key = Self::slot_key(job);
        let Some(terms) = self.scratch_book.lock().ok().and_then(|b| b.slot_terms(&key, &host)) else { return false };
        job.extra.insert(SLOT_LEASE_KEY.to_owned(), json!(SlotLease { attempt: attempt.to_owned(), lease_bytes, terms, cold, ask }));
        true
    }

    /// The node's slot reading placement credits leases against (`probe::SlotNow::of`: the same probe answer as the
    /// free space it judges), none when placement.leased_slot_net_of_existing is off (the rollback: every lease claims as
    /// placed).
    fn slot_now_on(&self, snap: &StoreSnapshot, host: &str) -> Option<crate::probe::SlotNow> {
        let on = self.live_setting(snap, "placement.leased_slot_net_of_existing").and_then(Value::as_bool).unwrap_or(true);
        if !on { return None; }
        // An empty set of verified slots grants no lease credit. Reserve None for explicit rollback.
        Some(snap.nodes.get(host).and_then(crate::probe::SlotNow::of).unwrap_or_default())
    }

    /// A placed job's disk claim is its need on the node chosen (scratch_by_host), recorded with what it nets.
    fn claim_scratch_on(job: &mut JobRecord, host: &str, by_host: &BTreeMap<String, WarmNeed>) {
        let cold = job.extra.get("scratch_need_bytes").and_then(Value::as_u64).unwrap_or(job.scratch_bytes).max(job.scratch_bytes);
        match by_host.get(host) {
            Some(&WarmNeed { need, slot, held }) => {
                job.scratch_bytes = need;
                job.extra.insert("scratch_slot_net".to_owned(), json!({ "host": host, "need_bytes": need, "cold_bytes": cold, "credit_bytes": held, "slot": slot }));
            }
            None => { job.scratch_bytes = cold; job.extra.remove("scratch_slot_net"); }
        }
    }

    fn resource_sample(config: &FabConfig, job: &JobRecord, memory_bytes: Option<u64>, scratch_bytes: Option<u64>,
        scratch_target: Option<ScratchTarget>, unmetered: bool, terminal: bool) -> (KindKey, Sample) {
        let effective = job.extra.get("compiler_use").and_then(Value::as_str).and_then(|s| CompilerUse::parse(s).ok());
        let compiler_use = effective.filter(|cu| *cu == CompilerUse::Rust
            || (terminal && job.extra.get("compiler_use_requested").and_then(Value::as_str) == Some("none")));
        (Self::kind_key(job), Sample { job_id: job.job_id.clone(), memory_bytes, scratch_bytes, compiler_use, scratch_target, unmetered,
            slot_use: None, host: job.assigned_host.clone().unwrap_or_default(), land: Self::land_reserve_job(config, job) })
    }

    /// A job's scratch book key (kind_identity::kind_id: gen3 kinduse.kind_of over its repo, gen3 verb and argv template,
    /// or a caller's own kind word), stamped at submit as `kind_id`; a record without one (gen3 admitted it, or gen5
    /// did before 12-09) derives it the same way.
    pub(crate) fn write_policy(&self, snap: &StoreSnapshot) -> crate::write_rate::Policy {
        crate::write_rate::Policy::read(&self.config, snap)
    }

    fn submit_kind(req: &SubmitRequest) -> KindKey {
        let kind = kind_identity::kind_id(&req.repo, req.kind.as_deref(), req.land_priority && req.extra.contains_key("land"), &req.command);
        let family = req.extra.get("family").and_then(Value::as_str).map(str::to_owned).or_else(|| kind_identity::family_of(&req.command));
        KindKey { project: req.project.clone(), repo: req.repo.clone(), kind, family }
    }

    pub(crate) fn kind_key(job: &JobRecord) -> KindKey {
        let kind = job.extra.get(KIND_ID_KEY).and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| {
            let word = job.extra.get("kind").and_then(Value::as_str);
            kind_identity::kind_id(&job.repo, word, job.land_priority && job.extra.contains_key("land"), &job.command)
        });
        let family = job.extra.get("family").and_then(Value::as_str).map(str::to_owned).or_else(|| kind_identity::family_of(&job.command));
        KindKey { project: job.project.clone(), repo: job.repo.clone(), kind, family }
    }

    /// A recorded job's key for its warm-slot terms: the program family its scratch prior was read by (`scratch_key`).
    fn slot_key(job: &JobRecord) -> KindKey {
        let mut key = Self::kind_key(job);
        if let Some(f) = job.extra.get("scratch_program_family").and_then(Value::as_str) { key.family = Some(f.to_owned()); }
        key
    }

    /// Change the scratch prior only. Keep explicit families, memory, finish ranking and write rates on their old key.
    fn scratch_key(&self, key: &KindKey, command: &[String], explicit_family: bool) -> KindKey {
        let mut scratch = key.clone();
        let enabled = !explicit_family && self.store.lock().ok().is_some_and(|g|
            self.live_setting(g.snapshot(), WRAPPED_FAMILY).and_then(Value::as_bool) == Some(true));
        if enabled {
            if let Some(family) = kind_identity::wrapped_compiler_family(command) { scratch.family = Some(family); }
        }
        scratch
    }

    /// A job's scratch need through the book (submit, and a boot's rebook_queued): its kind's learned end use, else its
    /// program family's prior, when past its ask; a kind with no figure at all pays node.expected_disk_gb
    /// (placement.scratch_unseen_floor), never only its ask; placement.learned_scratch off charges the ask. An ask the
    /// submitter stated (`explicit`) stands over the family prior and the unseen floor (SCRATCH_ASK_STANDS).
    fn scratch_need_for(&self, key: &KindKey, ask: u64, cu: CompilerUse, has_secrets: bool, explicit: bool) -> Result<ScratchNeed, FabError> {
        let learned_scratch_on = self.disk_policy.lock().map(|g| g.learned_scratch).unwrap_or(self.config.learned_scratch);
        // 12-09: a fabd that starts with an empty book charged every kind its ask, the 12-04 class that filled a build node's
        // disk in 26 minutes.
        let (floor_on, ask_stands) = self.store.lock().ok().map(|g| {
            let on = |k: &str, default: bool| self.live_setting(g.snapshot(), k).and_then(Value::as_bool).unwrap_or(default);
            (on(SCRATCH_UNSEEN_FLOOR, DEFAULT_SCRATCH_UNSEEN_FLOOR), on(SCRATCH_ASK_STANDS, DEFAULT_SCRATCH_ASK_STANDS))
        }).unwrap_or((DEFAULT_SCRATCH_UNSEEN_FLOOR, DEFAULT_SCRATCH_ASK_STANDS));
        // 12-12: `--scratch-gb 5` on a bash proof waited on a node with 153 GB behind its family's 44.3 GB p90.
        let stands = explicit && ask > 0 && ask_stands;
        let (admission, known) = {
            let book = self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?;
            (book.admission_scratch(key, ask, cu, has_secrets, !stands), book.knows_scratch(key, cu, has_secrets))
        };
        let unseen_floor = (learned_scratch_on && !known && floor_on && !stands)
            .then(|| self.disk_policy.lock().map(|g| g.expected_disk_gb).unwrap_or(self.config.disk_policy.expected_disk_gb).saturating_mul(crate::BYTES_PER_GIB))
            .filter(|&floor| floor > ask);
        Ok(if !learned_scratch_on {
            ScratchNeed { need: ask, family: None, unseen: false }
        } else if let Some(obs) = admission.need.filter(|&l| l > ask) {
            ScratchNeed { need: obs, family: admission.family, unseen: false }
        } else if let Some(floor) = unseen_floor {
            ScratchNeed { need: floor, family: None, unseen: true }
        } else {
            ScratchNeed { need: ask, family: None, unseen: false }
        })
    }

    /// The warm target slot bound a job of `project` carries (target_slot_max_gb, read at dispatch and at the node's
    /// exit trim): the project's own config doc `ci.target_slot_max_gb`, which config.set --project writes, else the
    /// service's `job.target_slot_max_gb` (gen3 server.py:1551 and nodejob.slot_max_gb).
    fn slot_bound_for(&self, project: &str) -> Result<crate::compiler_use::SlotMaxBound, FabError> {
        let guard = self.lock_store()?;
        let doc = guard.snapshot().projects.get(project).and_then(|p| p.extra.get(kind_identity::PROJECT_CONFIG_KEY));
        Ok(crate::compiler_use::project_slot_max_gb(doc, self.config.target_slot_max_gb))
    }

    /// Where a job's disk claim came from, as its record and a disk refusal name it.
    fn claim_source(need: &ScratchNeed, ask: u64) -> String {
        if let Some(fam) = &need.family { format!("family p90 {fam}") } else if need.unseen { "unseen kind: node.expected_disk_gb".to_owned() }
        else if need.need > ask { "kind end use".to_owned() } else { "ask".to_owned() }
    }

    /// Re-read every queued job's scratch need through the book this fabd started with, before the first dispatch
    /// round: a job gen3 admitted (no `kind_id` on its record) kept only its bare ask, since gen3 sized it at its own
    /// admission and gen5 recomputed nothing (12-09 cutover), and a gen5 job submitted before kind_identity keyed its
    /// need on another key. Each gets its kind id and family stamped and its need recomputed as a submit would; a need
    /// it already holds is never lowered. -> {rebooked: [job ids]}.
    pub fn rebook_queued(&self) -> Result<Value, FabError> {
        let queued: Vec<JobRecord> = self.lock_store()?.snapshot().jobs.values()
            .filter(|j| j.state == JobState::Accepted && !j.extra.contains_key(KIND_ID_KEY)).cloned().collect();
        let mut rebooked = Vec::new();
        for mut job in queued {
            let key = Self::kind_key(&job);
            let ask = job.extra.get("scratch_ask_bytes").and_then(Value::as_u64).unwrap_or(job.scratch_bytes);
            let cu = job.extra.get("compiler_use").and_then(Value::as_str).and_then(|s| CompilerUse::parse(s).ok()).unwrap_or(CompilerUse::None);
            let has_secrets = job.extra.get("has_secrets").and_then(Value::as_bool).unwrap_or(false);
            let explicit = job.extra.get("scratch_explicit").and_then(Value::as_bool) == Some(true);
            let scratch_key = self.scratch_key(&key, &job.command, job.extra.contains_key("family"));
            let need = self.scratch_need_for(&scratch_key, ask, cu, has_secrets, explicit)?;
            if let Some(f) = scratch_key.family { job.extra.insert("scratch_program_family".into(), json!(f)); }
            let held = job.extra.get("scratch_need_bytes").and_then(Value::as_u64).unwrap_or(job.scratch_bytes.max(ask));
            job.extra.insert(KIND_ID_KEY.to_owned(), json!(key.kind));
            if let Some(fam) = &key.family { job.extra.entry("family".to_owned()).or_insert_with(|| json!(fam)); }
            job.extra.insert("scratch_ask_bytes".to_owned(), json!(ask));
            if cu == CompilerUse::Rust && !job.extra.contains_key("target_slot_max_gb") {
                let bound = self.slot_bound_for(&job.project)?;
                job.extra.insert("target_slot_max_gb".to_owned(), json!(bound.gb));
                job.extra.insert("target_slot_max_setting".to_owned(), json!(bound.setting));
            }
            // A need the record already holds is never lowered, and keeps its own source, family and floor marks; a larger
            // one through the book replaces them all, the job's own scratch_bytes (what placement charges) included.
            if need.need > held {
                job.scratch_bytes = need.need;
                job.extra.insert("scratch_need_bytes".to_owned(), json!(need.need));
                job.extra.insert("disk_claim_source".to_owned(), json!(Self::claim_source(&need, ask)));
                match &need.family { Some(f) => { job.extra.insert("scratch_family_prior".to_owned(), json!(f)); } None => { job.extra.remove("scratch_family_prior"); } }
                if need.unseen { job.extra.insert(SCRATCH_UNSEEN_KEY.to_owned(), json!(true)); } else { job.extra.remove(SCRATCH_UNSEEN_KEY); }
            } else {
                job.scratch_bytes = job.scratch_bytes.max(held);
                job.extra.insert("scratch_need_bytes".to_owned(), json!(held));
            }
            let mut guard = self.lock_store()?;
            // Only a job still queued as read: a request may have taken it meanwhile.
            if guard.snapshot().jobs.get(&job.job_id).is_some_and(|j| j.state == JobState::Accepted && !j.extra.contains_key(KIND_ID_KEY)) {
                rebooked.push(job.job_id.clone());
                guard.snapshot_mut().jobs.insert(job.job_id.clone(), job);
                guard.commit()?;
            }
        }
        Ok(json!({ "rebooked": rebooked }))
    }

    /// A terminal reading as a book sample; a leased-slot run's slot reading (`slot-v2`) keeps its room and slot apart,
    /// on `host`, the node it ran on, ended at `at_ms`.
    fn terminal_sample(config: &FabConfig, job: &JobRecord, r: &TerminalResources, host: &str, at_ms: u64) -> Option<(KindKey, Sample)> {
        // A slot verdict counts with no byte reading: an emptied slot whose room du left unread is still empty.
        let slot = r.slot.is_some() && r.scratch_target == Some(ScratchTarget::LeasedSlot);
        (r.memory_bytes.is_some() || r.scratch_bytes.is_some() || slot).then(|| {
            let (key, mut sample) = Self::resource_sample(config, job, r.memory_bytes, r.scratch_bytes, r.scratch_target, r.unmetered, true);
            if !host.is_empty() { sample.host = host.to_owned(); }
            sample.slot_use = r.slot.as_ref().filter(|_| r.scratch_target == Some(ScratchTarget::LeasedSlot)).map(|s| compiler_use::SlotUse {
                host: host.to_owned(), index: s.index,
                room_bytes: r.scratch_bytes.zip(s.exit_bytes).map(|(all, slot)| all.saturating_sub(slot)),
                lease_bytes: s.lease_bytes, exit_bytes: s.exit_bytes, kept: s.outcome == "kept", at_ms,
            });
            (key, sample)
        })
    }

    /// What a finished job teaches the scratch book, -> (key, sample, terminal): its terminal reading (the job record's
    /// `terminal_resources`, stamped from its current attempt's LOOKUP_SH row), else its live counters as a legacy
    /// estimate, never terminal custody. One reading for the attempt thread's fold and for a restart's rebuild
    /// (boot_book): gen3's database keeps the job record and no gen5 attempt, so the reading rides the job.
    fn book_sample(config: &FabConfig, job: &JobRecord) -> Option<(KindKey, Sample, bool)> {
        if let Some(r) = job.extra.get("terminal_resources").and_then(|r| serde_json::from_value::<TerminalResources>(r.clone()).ok()) {
            let at_ms = job.finished_ms.unwrap_or_else(now_ms);
            if let Some((key, sample)) = Self::terminal_sample(config, job, &r, job.assigned_host.as_deref().unwrap_or_default(), at_ms) {
                return Some((key, sample, true));
            }
        }
        let scratch_b = job.extra.get("disk_hw").and_then(|v| serde_json::from_value::<DiskHighWater>(v.clone()).ok()).map(|h| h.total);
        let mem_b = job.extra.get("observed_memory_bytes").and_then(Value::as_u64);
        (scratch_b.is_some() || mem_b.is_some()).then(|| {
            let (key, sample) = Self::resource_sample(config, job, mem_b, scratch_b, None, false, false);
            (key, sample, false)
        })
    }

    /// Record observed memory/scratch end-use for a job into the live `compiler_use::ScratchBook`.
    pub fn report_job_resources(&self, job_id: &str, memory_bytes: Option<u64>, scratch_bytes: Option<u64>, scratch_target: Option<ScratchTarget>) -> Result<(), FabError> {
        let (key, sample) = {
            let guard = self.store.lock().map_err(|_| FabError::internal("store lock poisoned"))?;
            let job = guard.snapshot().jobs.get(job_id).ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
            Self::resource_sample(&self.config, job, memory_bytes, scratch_bytes, scratch_target, false, true)
        };
        self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?.learn(key, sample);
        Ok(())
    }

    /// Compute `compiler_use` dry-run GC claim preview for `host` over the single `disk_claims_on_host` path.
    pub fn preview_node_gc(&self, store: &dyn FabStore, host: &str, dry: bool, params: &Value) -> Result<Value, FabError> {
        let snap = store.snapshot();
        let node = snap.nodes.get(host).ok_or_else(|| FabError::not_found(format!("node '{host}' not found")))?;
        let dp_claims = self.disk_policy.lock().map(|g| g.disk_claims).unwrap_or(self.config.disk_claims);
        let claimed_mb = if !dry || self.config.disk_policy.gc_fill_pct == 0 || !dp_claims {
            0
        } else {
            let (total_claims, _) = self.disk_claims_on_host(store, host);
            total_claims.div_ceil(1024 * 1024)
        };
        let floor_mb = (self.config.disk_policy.min_free_gb + self.config.disk_policy.expected_disk_gb) * 1024;
        let used_kib = params.get("used_kib").and_then(Value::as_u64).unwrap_or(node.disk_used_bytes / 1024);
        let avail_kib = params.get("avail_kib").and_then(Value::as_i64)
            .unwrap_or((node.disk_total_bytes.saturating_sub(node.disk_used_bytes) / 1024) as i64);
        Ok(match compiler_use::evaluate_gc_fill(used_kib, avail_kib, self.config.disk_policy.gc_fill_pct, floor_mb, claimed_mb, dry) {
            Some(e) => json!({ "dry": dry, "claimed_mb": claimed_mb, "floor_mb": floor_mb, "observed_pct": e.observed_pct, "baseline_eff_pct": e.baseline_eff_pct, "claim_eff_pct": e.claim_eff_pct, "active_eff_pct": e.active_eff_pct, "claim_preview_only": e.claim_preview_only, "preview_note": e.preview_note, "triggers_fill": e.triggers_fill }),
            None => json!({ "dry": dry, "claimed_mb": claimed_mb, "floor_mb": floor_mb, "claim_preview_only": false, "preview_note": Value::Null }),
        })
    }

    /// One reading of a running job's CPU counter (its cgroup's `usage_usec`) into its busy window (gen3 fabd/engine.py
    /// `_sample_busy`, which the monitor's observe pass fed): a reading at or before the last, or a counter that went
    /// down (a restarted unit), clears the window, which is unknown until a new one fills. One reading at or past the
    /// window's start (`job.busy_window_s`) is kept, so a whole window always has its left edge.
    fn sample_busy(&self, job_id: &str, when_s: f64, cpu_usec: u64) -> Result<(), FabError> {
        let window = self.config.grant_policy.busy_window_s as f64;
        let mut all = self.cpu_samples.lock().map_err(|_| FabError::internal("cpu samples lock poisoned"))?;
        let samples = all.entry(job_id.to_owned()).or_default();
        if samples.last().is_some_and(|last| when_s <= last.when_s || cpu_usec < last.cpu_usec) { samples.clear(); }
        samples.push(CpuSample { when_s, cpu_usec });
        while samples.len() > 2 && when_s - samples[1].when_s >= window { samples.remove(0); }
        Ok(())
    }

    /// What a running job uses now, in cores: its CPU over its busy window (gen3 `busy_of`), or None before two
    /// readings. capacity.read's running.busy_cores, job.top's cores_used and the lent load read it.
    pub fn busy_of(&self, job_id: &str) -> Option<f64> {
        let all = self.cpu_samples.lock().ok()?;
        grant_release::window_rate(all.get(job_id)?)
    }

    /// gen3 resourceuse.mark_unmetered (engine.py _apply): a running job whose observation names work its CPU reading
    /// misses (its docker launch witness) keeps that mark for the rest of its run, and `grant_release::movable_least`
    /// then leaves its grant alone: neither the grant round nor a waiting job's idle-claim reclaim shrinks it on readings
    /// that cannot see its use. gen5 reads no container's use (gen3 dockeruse-v1), so a docker mark is never metered back.
    fn mark_unmetered(&self, job_id: &str, marks: &[String]) {
        if marks.is_empty() { return; }
        let Ok(mut states) = self.grant_states.lock() else { return };
        let Some(st) = states.get_mut(job_id) else { return };
        let before = st.unmetered.len();
        for m in marks { if !st.unmetered.contains(m) { st.unmetered.push(m.clone()); } }
        if st.unmetered.len() != before {
            st.unmetered.sort();
            eprintln!("fabd: {job_id} is unmetered ({}): its CPU readings miss work it launched outside its cgroup, so no grant round or idle claim moves its grant", st.unmetered.join(", "));
        }
    }

    /// Record a live CPU usage sample for `job_id` (the `job.cpu_sample` RPC) into the busy window `sample_busy` keeps.
    pub fn record_job_cpu_sample(&self, job_id: &str, when_s: f64, cpu_usec: u64, running_since_s: Option<f64>) -> Result<(), FabError> {
        if !self.store.lock().map_err(|_| FabError::internal("store lock poisoned"))?.snapshot().jobs.contains_key(job_id) {
            return Err(FabError::not_found(format!("job '{job_id}' not found")));
        }
        self.sample_busy(job_id, when_s, cpu_usec)?;
        if let Some(since) = running_since_s {
            if let Ok(mut states) = self.grant_states.lock() {
                if let Some(st) = states.get_mut(job_id) { st.running_since_s = Some(since); st.claim_since_s = Some(since); }
            }
        }
        Ok(())
    }

    /// An ordinary p0 TEST can idle between gate legs (12-14: 48 -> 2 on a 1.20-core p90).
    /// Keep room for its next burst without changing admission. Strict asks already keep their stated least.
    fn p0_idle_floor(job: &JobRecord, gate_min: u32) -> u32 {
        if job.priority == "p0" && !job.strict { gate_min.min(job.max_cores) } else { 0 }
    }

    /// The one resize round (fab placement rebuild wave 2 E, 12-14: what were three overlapping rules, the waiting job's idle
    /// reclaim, growth past placement and the exact p0 yield, are this round's). In order: reserves take back what they lent
    /// (`reserve_yield_round`); a waiter that outranks running grants on its node reclaims from them toward their least
    /// (`outranked_room`); then every running grant moves by its own readings (`grant_release::grant_move`): it grows to
    /// use, past its placed grant up to its ask but never past placed while a job no less urgent waits for cores on its node
    /// nor at all where an outranking waiter reclaims, and it shrinks what it holds idle, at once over job.busy_window_fab_s
    /// when a job no less urgent waits on its node ("contested"), else over its own busy window.
    pub fn run_grant_release_round(&self, moment_s: f64, now_mono_s: f64) -> Result<Vec<(String, GrantMove, bool)>, FabError> {
        // Land, project and outranking waiters can all be acting on the same pre-round claim shortage.
        let mut returned = BTreeMap::new();
        let yielded = self.reserve_yield_round(moment_s, now_ms(), &mut returned);
        let (reclaiming, made_room) = self.outranked_room(moment_s, &returned);
        if made_room || yielded { self.ring_dispatch(); }
        // Each running job's host and urgency, and the waiters for cores: (rank, id, priority, short hosts), most urgent first.
        let (live, waiters): (BTreeMap<_, _>, Vec<CoreWaiter>) = {
            let guard = self.store.lock().map_err(|_| FabError::internal("store lock poisoned"))?;
            let snap = guard.snapshot();
            let gate_min = self.gate_minimum(snap);
            let live = snap.jobs.values()
                .filter(|j| matches!(j.state, JobState::Dispatched | JobState::Running))
                .map(|j| (j.job_id.clone(), (j.assigned_host.clone().unwrap_or_default(), crate::priority_rank(&j.priority), Self::p0_idle_floor(j, gate_min)))).collect();
            let mut waiters: Vec<(usize, u64, String, String, Vec<String>)> = self.claim_waits.lock().map(|w| w.iter()
                .filter(|(id, _)| snap.jobs.get(*id).is_some_and(|j| j.state == JobState::Accepted && j.assigned_host.is_none()))
                .map(|(id, w)| (w.rank, w.queued_ms, id.clone(), w.priority.clone(), w.shorts.iter().map(|s| s.host.clone()).collect()))
                .collect()).unwrap_or_default();
            waiters.sort();
            (live, waiters.into_iter().map(|(rank, _, id, p, hosts)| (rank, id, p, hosts)).collect())
        };
        // The most urgent waiter short on `host` no less urgent than `rank`: (its rank, its words).
        let waiter_on = |host: &str, rank: usize| waiters.iter().find(|(r, _, _, hosts)| *r <= rank && hosts.iter().any(|h| h == host))
            .map(|(r, id, p, _)| (*r, format!("{id} ({p}) waiting for cores on {host}")));
        let mut work: Vec<(String, RunningJobGrantState, Vec<CpuSample>, Option<String>)> = {
            let states = self.grant_states.lock().map_err(|_| FabError::internal("grant states lock poisoned"))?;
            let samples = self.cpu_samples.lock().map_err(|_| FabError::internal("cpu samples lock poisoned"))?;
            live.into_iter().filter_map(|(id, (host, rank, floor))| {
                let mut state = states.get(&id)?.clone();
                state.p0_idle_floor = floor;
                let readings = samples.get(&id).cloned().unwrap_or_default();
                Some((id, state, readings, waiter_on(&host, rank).map(|(_, why)| why)))
            }).collect()
        };
        let applied = {
            let mut tracker = self.grant_tracker.lock().map_err(|_| FabError::internal("grant tracker lock poisoned"))?;
            let mut refs: Vec<(&str, &mut RunningJobGrantState, &[CpuSample], Option<&str>)> =
                work.iter_mut().map(|(k, st, s, w)| (k.as_str(), st, s.as_slice(), w.as_deref())).collect();
            tracker.run_round(&mut refs, moment_s, now_mono_s, &self.config.grant_policy, |job_id, mv| {
                let Ok(mut guard) = self.store.lock() else { return false };
                // The watchdog may have marked this job since the round took its snapshot.
                if self.grant_states.lock().ok().and_then(|states| {
                    grant_release::movable_least(states.get(job_id)?, &self.config.grant_policy)
                }).is_none() { return false; }
                let Some(running) = guard.snapshot().jobs.get(job_id) else { return false };
                let (host, held, rank) = (running.assigned_host.clone().unwrap_or_default(), running.allocated_cores, crate::priority_rank(&running.priority));
                if mv.direction == GrantDirection::Grow {
                    // A reserve is stopping this job, or a waiter that outranks it is reclaiming on its node: never grow back.
                    if running.extra.contains_key(crate::reserves::YIELD_KEY) || reclaiming.get(&host).is_some_and(|&r| r < rank) { return false; }
                    // A waiter no less urgent gets first use of free cores: no growth past the placed grant while one waits there
                    // (grow_room below still enforces claims and reservations).
                    let placed = self.grant_states.lock().ok().and_then(|s| s.get(job_id).map(grant_release::placed_cores));
                    if let Some(placed) = placed.filter(|&p| mv.cores > p) {
                        if let Some((_, waiter)) = waiter_on(&host, rank) {
                            let fit = placed.max(held);
                            if fit <= held {
                                eprintln!("fabd: grant round: GROW {job_id} on {host} past its placed {placed} cores held back: {waiter}");
                                return false;
                            }
                            mv.why = format!("{}; held to its placed {placed}: {waiter}", mv.why);
                            mv.cores = fit;
                        }
                    }
                    // gen3 grant_round (12-06): a grow adds claimed cores on its node, so it takes only what the node's claim
                    // capacity leaves past the other claims there, as a start does; unchecked, GROWs alone took a 128-thread
                    // build node to 133-136 claimed of capacity 124. A grow with nothing to take is asked again an interval on.
                    if let Some(room) = guard.snapshot().jobs.get(job_id).and_then(|j| self.grow_room(guard.as_ref(), j)) {
                        if room < mv.cores {
                            let fit = room.max(held);
                            eprintln!("fabd: grant round: GROW {job_id} on {host} clamped from {} to {fit} cores: its node's claim capacity leaves {room} past the other claims there ({})", mv.cores, mv.why);
                            if fit <= held { return false; }
                            mv.why = format!("{}; clamped to {fit} by its node's claim capacity", mv.why);
                            mv.cores = fit;
                        }
                    }
                }
                let way = if mv.direction == GrantDirection::Grow { "GROW" } else { "SHRINK" };
                let att_id = guard.snapshot().jobs.get(job_id).and_then(|j| j.current_attempt_id.clone());
                if mv.direction == GrantDirection::Shrink {
                    // A shrink frees cores and needs no room, so the node answers without the store lock (as the reserves'
                    // and outranked_room's shrinks do); its reply belongs only to the same running attempt (`commit_grant`).
                    drop(guard);
                    let Some(applied) = self.shrink_grant((job_id, att_id.as_deref()), held, mv.cores, &mv.why, moment_s, ShrinkFor::Idle) else { return false };
                    mv.cores = applied;
                    return true;
                }
                let applied_cores = match att_id.as_deref() {
                    Some(aid) => match self.executor.resize_attempt(aid, mv.cores) {
                        Ok(c) => c,
                        Err(e) => { eprintln!("fabd: grant round: {way} {job_id} on {host} from {held} to {} cores ({}): refused: {}", mv.cores, mv.why, e.message); return false }
                    },
                    None => mv.cores,
                };
                eprintln!("fabd: grant round: {way} {job_id} on {host} from {held} to {applied_cores} cores ({}): RESIZED", mv.why);
                let ts = now_ms();
                let gate_min = self.gate_minimum(guard.snapshot());
                if let Some(j) = guard.snapshot_mut().jobs.get_mut(job_id) {
                    Self::apply_grant_resize(j, applied_cores, None, gate_min);
                    j.extra.insert("claimed_cores".to_owned(), json!(applied_cores));
                    j.extra.insert("grant_move_why".to_owned(), json!(mv.why));
                    j.updated_ms = ts;
                    j.revision = j.revision.saturating_add(1);
                }
                if let Some(ref aid) = att_id { if let Some(a) = guard.snapshot_mut().attempts.get_mut(aid) { a.cores = applied_cores; } }
                if guard.commit().is_err() { return false; }
                // Write the resize to the live state, not the planning copy. The watchdog can
                // publish a sticky Docker mark while the executor is answering.
                if let Ok(mut states) = self.grant_states.lock() {
                    if let Some(st) = states.get_mut(job_id) { grant_release::move_claim(st, applied_cores, moment_s); }
                }
                mv.cores = applied_cores;
                true
            })
        };
        if applied.iter().any(|(_, mv, ok)| *ok && mv.direction == GrantDirection::Shrink) { self.ring_dispatch(); }
        Ok(applied)
    }

    /// A waiter that outranks running grants takes cores back from them (gen3 Engine._p0_room, generalized by the fab
    /// placement rebuild wave 2 E, 12-14: what a p0 land gate and, past placement.exact_p0_yield_after_s, an exact p0 ask
    /// did is every waiter's against less urgent work). Most urgent waiter first (its priority, then its wait), one waiter
    /// per node a round: a land waiter on the node it holds (the one it is least short on, gen3 gatefloor.hold_target),
    /// any other on the node it is least short on whose outranked grants can cover the rest of its short (no shrink that
    /// cannot seat it). There the running grants less urgent than the waiter shrink toward their least, largest room first,
    /// by what of its short a reclaim lets admission accept (`Short::reclaim`: a claims deficit, or an exact ask's load
    /// shortfall the cores given back for it cover within placement.admit_overcommit_max), less what reserves returned it this
    /// round and less what it was given since that short was measured (`ClaimWait::asked`): asked once, never again each
    /// round before the next placement reads it. A waiter whose own
    /// project floor (placement.reserves) can seat it on a node starts there after the floor's yield, so it reclaims on no
    /// other node unless that node's expected finish, the wait until its running jobs free the waiter's least
    /// (`release_wait_s`) plus its wall there, beats the floor's (its yield, none when this round's returns already cover
    /// it, plus its wall there); with no estimate the floor wins. Never a job a principal resized, an exact ask or a job a
    /// reserve is stopping; never under the job's own least, job.grant_release_floor_cores or a gate's placed width; never
    /// a stop (a reserve's borrower is stopped by reserve_yield_round, crate::reserves). -> (each node a waiter holds or
    /// reclaims on, with the most urgent such waiter's rank: the round grows nothing less urgent there; whether any grant
    /// shrank).
    fn outranked_room(&self, moment_s: f64, returned: &BTreeMap<(String, String), u32>) -> (BTreeMap<String, usize>, bool) {
        let policy = &self.config.grant_policy;
        // The running grants that may shrink for an outranking waiter, by node: (room above its floor, job, attempt, held, floor, rank, uncovered).
        type Holder = (u32, String, Option<String>, u32, u32, usize, bool);
        type HoldersByHost = BTreeMap<String, Vec<Holder>>;
        // Per waiter, the nodes it may reclaim on (None: any it is short on).
        type Allowed = BTreeMap<String, Option<BTreeSet<String>>>;
        let short_less = |id: &str, host: &str, short: u32| short.saturating_sub(returned.get(&(host.to_owned(), id.to_owned())).copied().unwrap_or(0));
        let (mut waits, mut by_host, allowed): (Vec<(String, ClaimWait)>, HoldersByHost, Allowed) = {
            let Ok(guard) = self.store.lock() else { return (BTreeMap::new(), false) };
            let snap = guard.snapshot();
            let waits: Vec<(String, ClaimWait)> = match self.claim_waits.lock() {
                Ok(w) => w.iter().filter(|(id, _)| snap.jobs.get(*id).is_some_and(|j| j.state == JobState::Accepted && j.assigned_host.is_none()))
                    .map(|(k, v)| (k.clone(), v.clone())).collect(),
                Err(_) => return (BTreeMap::new(), false),
            };
            let mut by_host: BTreeMap<String, Vec<Holder>> = BTreeMap::new();
            if let Ok(states) = self.grant_states.lock() {
                for j in snap.jobs.values().filter(|j| matches!(j.state, JobState::Dispatched | JobState::Running) && !j.extra.contains_key(crate::reserves::YIELD_KEY)) {
                    let Some(host) = j.assigned_host.clone() else { continue };
                    let Some(st) = states.get(&j.job_id).filter(|st| st.grant_by.is_none()) else { continue }; // a principal's size is theirs
                    let Some((least, _)) = grant_release::core_range(&st.ask, policy) else { continue }; // an exact ask runs on its whole ask
                    let held = st.granted.unwrap_or(j.allocated_cores);
                    let floor = least.max(policy.grant_release_floor_cores).max(grant_release::protected_width(st, policy));
                    if held > floor {
                        let uncovered = snap.nodes.get(&host).and_then(|n| n.measured_at_ms)
                            .is_some_and(|at| Self::uncovered_start(snap, j, at));
                        by_host.entry(host).or_default().push((held - floor, j.job_id.clone(), j.current_attempt_id.clone(), held, floor, crate::priority_rank(&j.priority), uncovered));
                    }
                }
            }
            let reserves = crate::reserves::Policy::read(&snap.settings, &self.config.extra);
            let now = now_ms();
            let allowed = waits.iter().filter(|(_, w)| !w.land).map(|(id, w)| (id.clone(), snap.jobs.get(id).and_then(|j| {
                // The floors that can seat it (what its project's own work there leaves of the floor covers its least), by expected
                // finish: the floor's yield (none once this round's returns cover it) plus its wall there.
                let floors: Vec<(&String, u32)> = reserves.floors().iter()
                    .filter(|r| r.owns(&w.project) && r.cores.saturating_sub(self.project_claims_on_host(snap, &r.host, r, id).1) >= w.least)
                    .filter_map(|r| w.shorts.iter().find(|s| s.host == r.host).map(|s| (&s.host, s.cores)))
                    .collect();
                if floors.is_empty() { return None; }
                let key = Self::kind_key(j);
                let of = FinishOf { project: &j.project, repo: &j.repo, kind: Some(&key.kind), family: key.family.as_deref(), follow: false, wall_s: None, bound: false, retry: false };
                let lean = self.family_lean(snap, &of, self.rank_by_finish_all(snap));
                let speed_of = |host: &str| {
                    let declared = snap.nodes.get(host).and_then(|n| n.catalog_speed_milli).filter(|&c| c > 0).unwrap_or(1000);
                    self.measured_speed_now(snap, host, now).map_or(f64::from(declared), |m| f64::from(declared) * m.factor) / 1000.0
                };
                let cap = |host: &str| j.max_cores.min(snap.nodes.get(host).map_or(j.max_cores, |n| n.total_cores)).max(1);
                let floor_finish = floors.iter().filter_map(|(h, n)| {
                    let wait = if short_less(id, h, *n) == 0 { 0.0 } else { reserves.yield_s(crate::reserves::Kind::Project) as f64 };
                    self.expected_wall_s(snap, &of, lean, h, cap(h), speed_of(h)).map(|wall| wait + wall)
                }).min_by(f64::total_cmp);
                let mut ok: BTreeSet<String> = floors.iter().map(|(h, _)| (*h).clone()).collect();
                for Short { host: h, cores: n, .. } in &w.shorts {
                    if ok.contains(h) { continue; }
                    let speed = speed_of(h);
                    let Some((wait, freed)) = self.release_wait_s(snap, h, w.least.saturating_sub(*n), w.least, speed, id, now as f64 / 1000.0) else { continue };
                    let there = self.expected_wall_s(snap, &of, lean, h, freed.min(cap(h)), speed).map(|wall| wait + wall);
                    if let (Some(there), Some(floor)) = (there, floor_finish) {
                        if there < floor { ok.insert(h.clone()); }
                    }
                }
                Some(ok)
            }))).collect();
            (waits, by_host, allowed)
        };
        waits.sort_by(|a, b| a.1.rank.cmp(&b.1.rank).then(a.1.queued_ms.cmp(&b.1.queued_ms)).then(a.0.cmp(&b.0)));
        let room_on = |by_host: &BTreeMap<String, Vec<Holder>>, host: &str, rank: usize, uncovered_only: bool| -> u32 {
            by_host.get(host).map_or(0, |v| v.iter().filter(|h| h.5 > rank && (!uncovered_only || h.6)).map(|h| h.0).sum())
        };
        let (mut reclaiming, mut shrank) = (BTreeMap::<String, usize>::new(), false);
        for (id, w) in waits {
            // What it was given on `host` since its short there was measured: a later short is net of the rest.
            let asked = |host: &str| w.asked.get(host).copied().unwrap_or(0);
            let may = |host: &str| allowed.get(&id).and_then(Option::as_ref).is_none_or(|ok| ok.contains(host));
            let pick = if w.land {
                w.hold_host().map(|s| (s.host.clone(), short_less(&id, &s.host, s.reclaim), s.reclaim_uncovered_only))
            } else {
                w.shorts.iter().filter(|s| !reclaiming.contains_key(&s.host) && may(&s.host))
                    .map(|s| (s.host.clone(), short_less(&id, &s.host, s.reclaim), s.reclaim_uncovered_only))
                    .filter(|(h, n, uo)| *n > 0 && room_on(&by_host, h, w.rank, *uo) >= n.saturating_sub(asked(h)))
                    .min_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)))
            };
            let Some((host, short, uncovered_only)) = pick else { continue };
            if reclaiming.contains_key(&host) { continue; } // a more urgent waiter acts there this round
            reclaiming.insert(host.clone(), w.rank);
            let given = asked(&host);
            let ask = short.saturating_sub(given);
            if ask == 0 { continue; } // asked already: it waits for its start, and nothing less urgent grows back there
            let mut why = format!("for {id} ({}), short {short} cores on {host}, which outranks it", w.priority);
            if given > 0 { why.push_str(&format!(" ({given} given back already, {ask} more asked)")); }
            let mut list: Vec<Holder> = by_host.remove(&host).unwrap_or_default();
            list.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            let mut left = ask;
            let mut kept = Vec::new();
            for h in list {
                if left == 0 || h.5 <= w.rank || (uncovered_only && !h.6) { kept.push(h); continue; }
                let (_, job_id, att, held, floor, _, _) = &h;
                let Some(applied) = self.shrink_grant((job_id, att.as_deref()), *held, (*floor).max(held.saturating_sub(left)), &why, moment_s, ShrinkFor::Waiter(&id)) else { kept.push(h); continue };
                left = left.saturating_sub(held.saturating_sub(applied));
                shrank = true;
            }
            by_host.insert(host, kept);
        }
        (reclaiming, shrank)
    }

    /// Resize a running grant down to `cores` through the executor and record it (`commit_grant`): the cores it holds after,
    /// or None when the node refused or the attempt moved on. The claim moves only on a confirmed resize.
    fn shrink_grant(&self, (job_id, att): (&str, Option<&str>), held: u32, cores: u32, why: &str, moment_s: f64, target: ShrinkFor<'_>) -> Option<u32> {
        let applied = match att { Some(aid) => self.executor.resize_attempt(aid, cores), None => Ok(cores) };
        let Ok(applied) = applied else {
            eprintln!("fabd: SHRINK {job_id} from {held} to {cores} cores {why}: refused");
            return None;
        };
        if !self.commit_grant(job_id, att, applied, why, target) { return None; }
        if let Ok(mut states) = self.grant_states.lock() {
            if let Some(st) = states.get_mut(job_id) { grant_release::move_claim(st, applied, moment_s); }
        }
        eprintln!("fabd: SHRINK {job_id} from {held} to {applied} cores {why}: RESIZED");
        Some(applied)
    }

    /// crate::reserves: each reserve whose owner woke takes back what it lent. Per node and kind, what the owner wants of
    /// the lent cores now: land, the most a land or p0 job waiting there is short (its claim wait); a booking and a game,
    /// what their borrowers hold past what the reserve lends now (the owner's load rose). Borrowers give it back, largest
    /// loan first: a shrink toward the least, then, for one whose least was lent, a stop. A stop is sent only when the
    /// borrowers there can cover the owner's whole need (never the retired preempt's "frees 0"), and never to work older
    /// than placement.preempt_max_age_s. The stopped job keeps its claim until its attempt ends: the attempt's end
    /// requeues it with no attempt charged (`try_yield_requeue`). A stop the executor could not send is sent again, and
    /// past its record's yield_s to the node's persisted attempt as well. -> whether any cores moved.
    fn reserve_yield_round(&self, moment_s: f64, now: u64, returned: &mut BTreeMap<(String, String), u32>) -> bool {
        use crate::reserves::{Kind, Policy, YIELD_KEY};
        struct Loan { job: String, att: Option<String>, kinds: BTreeMap<Kind, u32>, least: bool, held: u32, started: u64, running: bool, yielding: Option<(String, u64)> }
        let (policy, max_age_s, mut loans, needs, guaranteed_blocked_set) = {
            let Ok(guard) = self.store.lock() else { return false };
            let snap = guard.snapshot();
            let policy = Policy::read(&snap.settings, &self.config.extra);
            if !policy.lend { return false; }
            let max_age_s = self.live_setting(snap, "placement.preempt_max_age_s").and_then(Value::as_u64).unwrap_or(DEFAULT_PREEMPT_MAX_AGE_S);
            let mut loans: BTreeMap<String, Vec<Loan>> = BTreeMap::new();
            for j in snap.jobs.values().filter(|j| matches!(j.state, JobState::Dispatched | JobState::Running)) {
                let Some((host, kinds, least)) = crate::reserves::borrow_of(&j.extra) else { continue };
                if j.assigned_host.as_deref() != Some(host.as_str()) { continue; }
                let started = j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)).map_or(now, |a| a.started_ms);
                let yielding = j.extra.get(YIELD_KEY).filter(|y| y.get("attempt").and_then(Value::as_str) == j.current_attempt_id.as_deref())
                    .map(|y| (y.get("kind").and_then(Value::as_str).unwrap_or("").to_owned(), y.get("sent_ms").and_then(Value::as_u64).unwrap_or(0)));
                loans.entry(host).or_default().push(Loan { job: j.job_id.clone(), att: j.current_attempt_id.clone(), kinds, least, held: j.allocated_cores, started, running: j.state == JobState::Running, yielding });
            }
            // (host, kind) -> the cores its owner wants back now, and the waiting job that wants them (if one does)
            let mut needs: BTreeMap<(String, Kind), (u32, Option<String>)> = BTreeMap::new();
            let mut want = |host: &str, kind: Kind, short: u32, who: Option<&str>| {
                let e = needs.entry((host.to_owned(), kind)).or_insert((0, None));
                if short > e.0 { *e = (short, who.map(str::to_owned)); }
            };
            let floors = policy.floors().to_vec();
            if let Ok(waits) = self.claim_waits.lock() {
                for (id, w) in waits.iter() {
                    if !snap.jobs.get(id).is_some_and(|j| j.state == JobState::Accepted && j.assigned_host.is_none()) { continue; }
                    if let Some(s) = w.hold_host().filter(|_| w.land_reserve) { want(&s.host, Kind::Land, s.cores, Some(id)); }
                    for r in floors.iter().filter(|r| r.owns(&w.project)) {
                        if let Some(s) = w.shorts.iter().find(|s| s.host == r.host) { want(&s.host, Kind::Project, s.cores, Some(id)); }
                    }
                }
            }
            for (host, list) in &loans {
                let Some(node) = snap.nodes.get(host) else { continue };
                let Some(busy) = Self::reading_age(&self.config, node, now).ok().and(node.measured_idle_pct).filter(|p| p.is_finite())
                    .map(|idle| (100.0 - idle.clamp(0.0, 100.0)) / 100.0 * f64::from(node.total_cores)) else { continue };
                let outside = (busy - self.fab_busy_on_host(snap, host, |_| true)).max(0.0);
                let lent_of = |k: Kind| list.iter().map(|l| l.kinds.get(&k).copied().unwrap_or(0)).sum::<u32>();
                if let Some(b) = snap.bookings.get(host).filter(|b| b.is_live_at(now) && !b.is_yielded()) {
                    let booked = b.booked_cores().map_or(0, |c| u32::try_from(c).unwrap_or(node.total_cores));
                    let lend_now = crate::reserves::lendable(booked, outside + f64::from(Self::claims_of(snap, host, &b.owner)), policy.share(Kind::Booking));
                    let over = lent_of(Kind::Booking).saturating_sub(lend_now);
                    if over > 0 { want(host, Kind::Booking, over, None); }
                }
                if snap.node_holds.get(host).is_some_and(|h| crate::node_drain::live(h, now) && policy.is_game_hold(h)) {
                    let others: u32 = snap.jobs.values().filter(|j| j.state.is_live() && j.assigned_host.as_deref() == Some(host.as_str())
                        && !list.iter().any(|l| l.job == j.job_id)).map(|j| j.allocated_cores).sum();
                    let lend_now = crate::reserves::lendable(node.total_cores, outside, policy.share(Kind::Game)).saturating_sub(others);
                    let over = lent_of(Kind::Game).saturating_sub(lend_now);
                    if over > 0 { want(host, Kind::Game, over, None); }
                }
            }
            let mut guaranteed_blocked_set: BTreeSet<(String, Kind)> = BTreeSet::new();
            if self.admit_by_measured(snap) {
                let stall_bar = self.stall_bar(snap);
                for ((host, kind), (_, who)) in &needs {
                    if !matches!(kind, Kind::Land | Kind::Project) { continue; }
                    let (Some(node), Some(waiter)) = (snap.nodes.get(host), who.as_deref().and_then(|id| snap.jobs.get(id))) else { continue };
                    let measured = Self::reading_age(&self.config, node, now).is_ok()
                        && node.measured_idle_pct.is_some_and(|p| p.is_finite())
                        && node.io_pressure_full_pct.is_none_or(|p| p <= stall_bar)
                        && node.memory_pressure_full_pct.is_none_or(|p| p <= stall_bar);
                    if !measured { continue; }
                    let sched = if self.config.effective_scheduler_host() == Some(host.as_str()) {
                        self.config.effective_scheduler_reserve().min(node.total_cores)
                    } else { 0 };
                    let node_res = Self::node_reserve_threads(node).min(node.total_cores);
                    let disk_calm = node.io_pressure_full_pct.is_some_and(|p| p.is_finite() && p <= stall_bar);
                    let threads_lent = if disk_calm { crate::reserves::lendable(node_res, 0.0, policy.share(Kind::Threads)) } else { 0 };
                    let land_res = if self.job_takes_land_reserve(waiter) { 0 } else { self.land_reserve_unused(snap, host, &waiter.job_id, false).0.min(node.total_cores) };
                    let keep = node_res.saturating_sub(threads_lent).saturating_add(sched).min(node.total_cores).max(land_res);
                    let booked = snap.bookings.get(host)
                        .filter(|b| b.is_live_at(now) && b.owner != waiter.submitted_by && !b.is_yielded())
                        .and_then(|b| b.booked_cores().map(|c| u32::try_from(c).unwrap_or(node.total_cores)))
                        .unwrap_or(0);
                    let wanted = self.wanted_cores(host, now);
                    let schedulable = node.total_cores.saturating_sub(keep).saturating_sub(booked).saturating_sub(wanted);
                    let guaranteed = self.guaranteed_on_host(snap, host, &waiter.job_id);
                    if guaranteed.saturating_add(waiter.min_cores) > schedulable {
                        guaranteed_blocked_set.insert((host.clone(), *kind));
                    }
                }
            }
            (policy, max_age_s, loans, needs, guaranteed_blocked_set)
        };
        let mut moved = false;
        let mut stops: Vec<(String, String, Kind, String, Option<String>)> = Vec::new();
        for ((host, kind), (need, who)) in needs {
            let Some(list) = loans.get_mut(&host) else { continue };
            let mut mine: Vec<&mut Loan> = list.iter_mut().filter(|l| l.kinds.contains_key(&kind)).collect();
            // A single waiter may own both land and a project floor. Game loans overlay
            // the entire original grant, so any confirmed shrink also reduces game demand.
            let credit = who.as_ref().map(|id| (host.clone(), id.clone()));
            let paid = if kind == Kind::Game {
                mine.iter().map(|l| l.kinds[&kind].saturating_sub(l.held)).sum()
            } else {
                credit.as_ref().and_then(|key| returned.get(key)).copied().unwrap_or(0)
            };
            let need = need.saturating_sub(paid);
            if need == 0 { continue; }
            if mine.is_empty() { continue; }
            mine.sort_by(|a, b| b.kinds[&kind].cmp(&a.kinds[&kind]).then(b.started.cmp(&a.started)).then(a.job.cmp(&b.job)));
            // A borrower already stopping gives its whole claim back once its attempt ends.
            // Overlapping claims can pick the same attempt in this round. Count it once and
            // never send two stops or overwrite the first yield marker.
            let pending = |l: &Loan| l.yielding.is_some() || stops.iter().any(|(id, ..)| id == &l.job);
            let mut left = need.saturating_sub(mine.iter().filter(|l| pending(l)).map(|l| l.held).sum());
            mine.retain(|l| !pending(l));
            // The kind's record (placement.reserves) names the age that spares a borrower; with none (a game and a booking as
            // shipped) no age does, and the owner takes back as much as its borrowers can give (the game-mode read 87bfae81,
            // F3). With a cap (land and project floors) a stop is sent only when the stops cover the owner's need.
            let age_cap_ms = policy.age_cap_s(kind, max_age_s).map(|s| s.saturating_mul(1000));
            let owner_first = age_cap_ms.is_none();
            let stoppable = |l: &Loan| l.running && kind.may_stop() && l.least && age_cap_ms.is_none_or(|cap| now.saturating_sub(l.started) <= cap);
            let least_of = |l: &Loan| -> Option<u32> {
                let states = self.grant_states.lock().ok()?;
                let st = states.get(&l.job).filter(|st| st.grant_by.is_none())?;
                let (least, _) = grant_release::core_range(&st.ask, &self.config.grant_policy)?;
                Some(least.max(self.config.grant_policy.grant_release_floor_cores).max(grant_release::protected_width(st, &self.config.grant_policy)))
            };
            // Each running loan's shrink room: down to its least, at most what this reserve lent it. Game loans stop whole
            // when the player's load rises, and a least-borrower whose waiting owner is blocked by guaranteed claims cannot
            // free guaranteed cores by shrinking down to its least; other elastic loans shrink toward their least first.
            let guaranteed_blocked = guaranteed_blocked_set.contains(&(host.clone(), kind));
            let remaining = left;
            let mut open: Vec<_> = mine.into_iter().map(|l| {
                let shrink = if !l.running || (l.least && (kind == Kind::Game || guaranteed_blocked)) {
                    0
                } else {
                    least_of(l).map_or(0, |least| l.held.saturating_sub(least)).min(l.kinds[&kind])
                };
                (l, shrink)
            }).collect();
            open.sort_by_key(|(l, _)| l.least);
            let cover: u32 = open.iter().map(|(l, shrink)| if stoppable(l) { l.held } else { *shrink }).sum();
            let mut shrink_cover: u32 = open.iter().map(|(_, s)| *s).sum();
            let mut rem_cover = cover;
            let why = format!("{} reserve on {host} wants {need} cores back (crate::reserves, placement.reserves {} record, yield_s {})", kind.word(), kind.word(), policy.yield_s(kind));
            for (l, shrink) in open {
                if left == 0 { break; }
                let my_cover = if stoppable(l) { l.held } else { shrink };
                // Shrinks first; a stop only when the shrinks cannot cover the owner, and only when the stops can.
                if shrink_cover < left && stoppable(l) && (owner_first || rem_cover >= left) {
                    if let Some(att) = l.att.clone() {
                        stops.push((l.job.clone(), att, kind, why.clone(), who.clone()));
                        left = left.saturating_sub(l.held);
                        shrink_cover = shrink_cover.saturating_sub(shrink);
                        rem_cover = rem_cover.saturating_sub(my_cover);
                        continue;
                    }
                }
                // Once visited, this loan's planned shrink is no longer available to later loans, even if refused or partial.
                shrink_cover = shrink_cover.saturating_sub(shrink);
                let mut freed = 0u32;
                if shrink > 0 {
                    let give = shrink.min(left);
                    if let Some(applied) = self.shrink_grant((&l.job, l.att.as_deref()), l.held, l.held - give, &why, moment_s, ShrinkFor::Reserve(kind)) {
                        freed = l.held.saturating_sub(applied);
                        l.held = applied; // The next reserve must start from this grant, not the snapshot.
                        if let Some(key) = &credit { *returned.entry(key.clone()).or_default() += freed; }
                        left = left.saturating_sub(freed);
                        moved |= freed > 0;
                    }
                }
                // If a stoppable loan's shrink was refused or partial and remaining shrinks can no longer cover `left`, stop it.
                if left > 0 && shrink_cover < left && stoppable(l) && (owner_first || rem_cover.saturating_sub(freed) >= left) {
                    if let Some(att) = l.att.clone() {
                        stops.push((l.job.clone(), att, kind, why.clone(), who.clone()));
                        left = left.saturating_sub(l.held);
                    }
                }
                rem_cover = rem_cover.saturating_sub(my_cover);
            }
            if left > 0 && cover < remaining {
                eprintln!("fabd: reserve yield: {host}'s {} reserve stays short {left} of {need} cores: its borrowers can give back only {cover} (shrinks, and stops of work fab may stop under placement.preempt_max_age_s)", kind.word());
            }
        }
        // Mark each stop on its job before it is sent: the job keeps its claim until that attempt ends.
        let mut send: Vec<(String, String, Option<PersistedStopTarget>, bool)> = Vec::new();
        if let Ok(mut guard) = self.store.lock() {
            let mut changed = false;
            for (job_id, att, kind, why, who) in stops {
                let target = guard.snapshot().jobs.get(&job_id).and_then(|j| self.persisted_stop_target(guard.snapshot(), j));
                let Some(j) = guard.snapshot_mut().jobs.get_mut(&job_id).filter(|j| j.current_attempt_id.as_deref() == Some(att.as_str()) && j.state == JobState::Running) else { continue };
                // A racing round may have marked this attempt since the snapshot. Only the
                // retry path may send it again, after the configured yield interval.
                if j.extra.get(YIELD_KEY).and_then(|y| y.get("attempt")).and_then(Value::as_str) == Some(att.as_str()) { continue; }
                j.extra.insert(YIELD_KEY.to_owned(), json!({ "attempt": att, "host": j.assigned_host, "kind": kind.word(), "why": why, "for": who, "asked_ms": now, "sent_ms": now }));
                j.updated_ms = now; j.revision = j.revision.saturating_add(1);
                eprintln!("fabd: reserve yield: STOP {job_id} ({}), {why}: it keeps its claim until attempt {att} ends", kind.word());
                send.push((job_id, att, target, false));
                changed = true;
            }
            // A stop not confirmed within its kind's yield_s is sent again, to the node's persisted attempt too.
            for list in loans.values() {
                for l in list {
                    let (Some((kind, sent)), Some(att)) = (&l.yielding, &l.att) else { continue };
                    let yield_ms = Kind::from_word(kind).map_or(60, |k| policy.yield_s(k)).saturating_mul(1000);
                    if now.saturating_sub(*sent) < yield_ms { continue; }
                    // A cancelled attempt may already have requeued and started elsewhere while the
                    // round was unlocked. Never derive the old retry's target from its successor.
                    let Some(j) = guard.snapshot().jobs.get(&l.job).filter(|j| j.state == JobState::Running
                        && j.current_attempt_id.as_ref() == Some(att)
                        && j.extra.get(YIELD_KEY).is_some_and(|y| y.get("attempt").and_then(Value::as_str) == Some(att.as_str())
                            && y.get("sent_ms").and_then(Value::as_u64).unwrap_or(0) == *sent)) else { continue };
                    let target = self.persisted_stop_target(guard.snapshot(), j);
                    let Some(y) = guard.snapshot_mut().jobs.get_mut(&l.job).and_then(|j| j.extra.get_mut(YIELD_KEY)).and_then(Value::as_object_mut) else { continue };
                    y.insert("sent_ms".to_owned(), json!(now));
                    changed = true;
                    eprintln!("fabd: reserve yield: {} has not stopped within its placement.reserves {kind} record's yield_s: stop sent again; it keeps its claim", l.job);
                    send.push((l.job.clone(), att.clone(), target, true));
                }
            }
            if changed && guard.commit().is_err() { return moved; }
        }
        for (job_id, att, target, again) in send {
            let sent = self.executor.cancel_attempt(&att);
            if !matches!(sent, Ok(true)) || again {
                if let Some((h, keys, ex)) = target {
                    for k in keys { let _ = self.executor.cancel_persisted_attempt(&h, &k, ex.as_deref()); }
                }
            }
            if let Err(e) = sent { eprintln!("fabd: reserve yield: the stop of {job_id} (attempt {att}) was not sent: {}; it keeps its claim and is asked again", e.message); }
            moved = true;
        }
        moved
    }

    /// fab's own busy cores on `host`: each live job's CPU rate over its busy window (`grant_release::window_rate`). A job
    /// with too few readings counts none, so what the node reads busy counts as its owner's: a reserve lends less, never more.
    /// `at_claim` names the jobs with too few readings that count at their claim instead: all of them in the yield round, so
    /// a fresh borrower's own load never reads as its owner's and stops it (the game-mode read 87bfae81, F2).
    fn fab_busy_on_host(&self, snap: &StoreSnapshot, host: &str, at_claim: impl Fn(&JobRecord) -> bool) -> f64 {
        let Ok(samples) = self.cpu_samples.lock() else { return 0.0 };
        snap.jobs.values().filter(|j| j.state.is_live() && j.assigned_host.as_deref() == Some(host))
            .filter_map(|j| samples.get(&j.job_id).and_then(|s| grant_release::window_rate(s))
                .or_else(|| at_claim(j).then_some(f64::from(j.allocated_cores)))).sum()
    }

    /// What the borrowers on `node` hold of the reserves `lent_by` names (crate::reserves::BORROW_KEY), at most `cap`. A
    /// borrower's use fills its own cores first; one the node's reading does not show yet counts at its whole claim, as
    /// `uncovered_cores` counts it, and one with too few readings counts none.
    fn on_loan(&self, snap: &StoreSnapshot, node: &NodeRecord, exclude: &str, cap: u32, lent_by: impl Fn(crate::reserves::Kind) -> bool) -> OnLoan {
        let Ok(samples) = self.cpu_samples.lock() else { return OnLoan::default() };
        let gate_min = self.gate_minimum(snap);
        let mut out = OnLoan::default();
        for j in snap.jobs.values().filter(|j| j.state.is_live() && j.job_id != exclude && j.assigned_host.as_deref() == Some(node.host.as_str())) {
            let Some((_, kinds, least)) = crate::reserves::borrow_of(&j.extra).filter(|(h, _, _)| *h == node.host) else { continue };
            let lent = kinds.iter().filter(|(k, _)| lent_by(**k)).map(|(_, n)| *n).sum::<u32>().min(j.allocated_cores);
            let unseen = matches!(j.state, JobState::Dispatched | JobState::Running) && node.measured_at_ms.is_some_and(|at| Self::uncovered_start(snap, j, at));
            let uses = if unseen { f64::from(j.allocated_cores) } else { samples.get(&j.job_id).and_then(|s| grant_release::window_rate(s)).unwrap_or(0.0) };
            out.claimed = out.claimed.saturating_add(lent);
            if least { out.least = out.least.saturating_add(lent.min(self.guaranteed_of(j, gate_min))); }
            out.busy += (uses - f64::from(j.allocated_cores - lent)).clamp(0.0, f64::from(lent));
        }
        OnLoan { claimed: out.claimed.min(cap), least: out.least.min(cap), busy: out.busy.min(f64::from(cap)) }
    }

    /// (what `host`'s land reserve holds past what land and p0 work already uses of it, the cores that work holds there),
    /// `exclude` aside. A reserve holds only what its owner does not use, as a project's floor does: the owner's claims are
    /// charged beside it, so holding it whole counted them twice. `whole` charges those claims whole (admission by claims,
    /// a grant's grow room), else each one's guaranteed width.
    fn land_reserve_unused(&self, snap: &StoreSnapshot, host: &str, exclude: &str, whole: bool) -> (u32, u32) {
        let gate_min = self.gate_minimum(snap);
        let (held, guaranteed) = snap.jobs.values()
            .filter(|j| j.state.is_live() && j.assigned_host.as_deref() == Some(host) && j.job_id != exclude && self.job_takes_land_reserve(j))
            .fold((0u32, 0u32), |(held, guaranteed), j| (held.saturating_add(j.allocated_cores), guaranteed.saturating_add(self.guaranteed_of(j, gate_min))));
        (self.config.land_reserve_cores_for(host).saturating_sub(if whole { held } else { guaranteed }), held)
    }

    /// The cores `owner`'s live jobs hold on `host` (a booking owner's own use of its booking).
    fn claims_of(snap: &StoreSnapshot, host: &str, owner: &str) -> u32 {
        snap.jobs.values().filter(|j| j.state.is_live() && j.assigned_host.as_deref() == Some(host) && j.submitted_by == owner)
            .map(|j| j.allocated_cores).sum()
    }

    /// One of a project floor's owner jobs waits short of cores on `host` (its claim wait): the floor lends nothing new there.
    fn project_waits_on(&self, host: &str, row: &crate::reserves::ProjectReserve) -> bool {
        self.claim_waits.lock().is_ok_and(|w| w.values().any(|w| row.owns(&w.project) && w.shorts.iter().any(|s| s.host == host)))
    }

    /// The owner's (allocated, guaranteed) claims on `host`, excluding the ask under consideration.
    /// The cores outranked grants have given back to waiting job `job_id` on `host` (`wait_credit`): what admission credits
    /// an exact ask short by the reading.
    fn reclaimed_for(&self, job_id: &str, host: &str) -> u32 {
        self.wait_credit.lock().map_or(0, |a| a.get(&(job_id.to_owned(), host.to_owned())).copied().unwrap_or(0))
    }

    fn project_claims_on_host(&self, snap: &StoreSnapshot, host: &str, row: &crate::reserves::ProjectReserve, exclude: &str) -> (u32, u32) {
        let gate_min = self.gate_minimum(snap);
        snap.jobs.values().filter(|j| j.state.is_live() && j.job_id != exclude && j.assigned_host.as_deref() == Some(host) && row.owns(&j.project))
            .fold((0u32, 0u32), |(held, guaranteed), j| (held.saturating_add(j.allocated_cores), guaranteed.saturating_add(self.guaranteed_of(j, gate_min))))
    }

    /// Wave 2 D: the cores a land or p0 job waiting short on `host` (its claim wait, on the node it is least short on)
    /// asks the land reserve there to hold: its least. The land reserve grows to it while it waits, so no new work but land
    /// work takes the cores it waits for, and lends nothing new (live case 5: the reserve sized by what gates book).
    fn land_hold_on(&self, host: &str, exclude: &str) -> u32 {
        self.claim_waits.lock().map_or(0, |w| w.iter().filter(|(id, w)| w.land_reserve && id.as_str() != exclude && w.hold_host().is_some_and(|s| s.host == host))
            .map(|(_, w)| w.least).max().unwrap_or(0))
    }

    /// Commit a confirmed shrink for a reserve, p0 or idle claim to the job and its attempt together.
    fn commit_grant(&self, job_id: &str, att: Option<&str>, applied: u32, why: &str, target: ShrinkFor<'_>) -> bool {
        let Ok(mut g) = self.store.lock() else { return false };
        let gate_min = self.gate_minimum(g.snapshot());
        // The resize runs without the store lock. Its reply belongs to the same running attempt, not a
        // terminal row or a replacement attempt that acquired this job while the node was answering.
        let Some(j) = g.snapshot_mut().jobs.get_mut(job_id).filter(|j| {
            j.state == JobState::Running && j.current_attempt_id.as_deref() == att
        }) else { return false };
        let freed = j.allocated_cores.saturating_sub(applied);
        let host = j.assigned_host.clone();
        Self::apply_grant_resize(j, applied, match target { ShrinkFor::Reserve(k) => Some(k), _ => None }, gate_min);
        j.extra.insert("claimed_cores".to_owned(), json!(applied));
        j.extra.insert("grant_move_why".to_owned(), json!(why));
        j.updated_ms = now_ms();
        j.revision = j.revision.saturating_add(1);
        if let Some(aid) = att { if let Some(a) = g.snapshot_mut().attempts.get_mut(aid) { a.cores = applied; } }
        if g.commit().is_err() { return false; }
        // Publish the return under the same store lock as the claim (ccec7f1002): dispatch cannot observe the
        // new grant, refresh the wait and then receive stale credit from the previous resize round.
        if let (ShrinkFor::Waiter(id), Some(host)) = (target, host) {
            // Every return satisfies this round's ask. A start the CPU reading has not seen already
            // gives the same cores back through uncovered_cores; never add them to admission twice.
            let snap = g.snapshot();
            let uncovered = snap.nodes.get(&host).and_then(|n| n.measured_at_ms)
                .is_some_and(|at| Self::uncovered_start(snap, &snap.jobs[job_id], at));
            if let Ok(mut waits) = self.claim_waits.lock() {
                if let Some(w) = waits.get_mut(id).filter(|w| w.shorts.iter().any(|s| s.host == host)) {
                    if !uncovered { *w.reclaim_asks.entry(host.clone()).or_default() += freed; }
                    *w.asked.entry(host).or_default() += freed;
                }
            }
        }
        true
    }

    /// Claim capacity after inventory, scheduler and land reserves (`land`: what the land reserve holds there against work
    /// that is not its owner's), before bookings and running jobs.
    fn unbooked_capacity(&self, node: &NodeRecord, job: &JobRecord, land: u32) -> u32 {
        let host = node.host.as_str();
        let sched = if self.config.effective_scheduler_host() == Some(host) { self.config.effective_scheduler_reserve() } else { 0 };
        let own = Self::node_reserve_threads(node).saturating_add(sched);
        let land = if self.job_takes_land_reserve(job) { 0 } else { land };
        node.total_cores.saturating_sub(own.max(land))
    }

    /// Record the job's low water mark at dispatch and on confirmed moves, never the zero between
    /// attempts. Remember the policy at the breach: a later growth or setting change cannot erase it.
    fn record_grant(job: &mut JobRecord, cores: u32, gate_min: u32) {
        if cores == 0 { return; }
        let low = job.extra.get("grant_min_seen").and_then(Value::as_u64).unwrap_or(u64::MAX);
        if u64::from(cores) < low { job.extra.insert("grant_min_seen".into(), json!(cores)); }
        if job.priority == "p0" && cores < gate_min.min(job.max_cores) {
            job.extra.entry("grant_below_floor".to_owned()).or_insert_with(|| json!(gate_min));
        }
    }

    /// Repay only what the live grant actually released, in the same commit as the resize.
    /// The requesting reserve comes first, then undo placement attribution in reverse order.
    fn apply_grant_resize(job: &mut JobRecord, applied: u32, target: Option<crate::reserves::Kind>, gate_min: u32) {
        use crate::reserves::{borrow_doc, borrow_of, Kind, BORROW_KEY};
        let mut released = job.allocated_cores.saturating_sub(applied);
        Self::record_grant(job, applied, gate_min);
        job.allocated_cores = applied;
        let Some((host, mut kinds, least)) = borrow_of(&job.extra) else { return };
        if job.assigned_host.as_deref() != Some(host.as_str()) { return; }

        // Game covers the whole grant, including cores also lent by another reserve.
        if let Some(game) = kinds.get_mut(&Kind::Game) { *game = applied; }
        for kind in target.into_iter().chain(Kind::ALL.into_iter().rev()) {
            if released == 0 { break; }
            if kind == Kind::Game { continue; }
            let Some(loan) = kinds.get_mut(&kind) else { continue };
            let paid = released.min(*loan);
            *loan -= paid;
            released -= paid;
        }
        kinds.retain(|_, n| *n > 0);
        if kinds.is_empty() {
            job.extra.remove(BORROW_KEY);
        } else {
            job.extra.insert(BORROW_KEY.to_owned(), borrow_doc(&host, &kinds, least));
        }
    }

    /// The cores a running job's grant may grow to on its node: the node's claim capacity (threads less applicable
    /// reserves, bookings, project floors, game holds and outside demand) past its other claims. None when fabd has no
    /// record for the job's node.
    fn grow_room(&self, store: &dyn FabStore, job: &JobRecord) -> Option<u32> {
        let host = job.assigned_host.as_deref()?;
        let snap = store.snapshot();
        let node = snap.nodes.get(host)?;
        if job.extra.contains_key(crate::reserves::YIELD_KEY) { return Some(0); }
        let now = now_ms();
        let (used, _) = Self::used_cores_on_host(store, host);
        let other = used.saturating_sub(job.allocated_cores);
        let booked = snap.bookings.get(host)
            .filter(|b| b.owner != job.submitted_by && b.is_live_at(now) && !b.is_yielded())
            .map_or(0, |b| match b.booked_cores() {
                Some(cores) => u32::try_from(cores).unwrap_or(node.total_cores),
                None if b.is_whole() => node.total_cores,
                None => 0,
            });
        let wanted = self.wanted_cores(host, now);
        let policy = crate::reserves::Policy::read(&snap.settings, &self.config.extra);
        let mut project_cores = 0u32;
        for r in policy.floors().iter().filter(|r| r.host == host && !r.owns(&job.project)) {
            let (owner_held, _) = self.project_claims_on_host(snap, host, r, &job.job_id);
            project_cores = project_cores.saturating_add(r.cores.saturating_sub(owner_held)).min(node.total_cores);
        }
        // A land or p0 job waiting short here is still kept the reserve, whatever its running fellows use.
        let land = self.land_reserve_unused(snap, host, &job.job_id, true).0
            .max(self.land_hold_on(host, &job.job_id).min(self.config.land_reserve_cores_for(host)));
        let mut capacity = self.unbooked_capacity(node, job, land);
        if wanted > 0 && self.is_local_process_node(node) {
            capacity = capacity.min(node.total_cores.saturating_sub(self.local_reserve_threads()).max(1));
        }
        capacity = capacity.saturating_sub(booked).saturating_sub(project_cores).saturating_sub(wanted);
        if snap.node_holds.get(host).is_some_and(|h| crate::node_drain::live(h, now) && policy.is_game_hold(h)) {
            let can_borrow_game = policy.lend
                && !self.job_takes_land_reserve(job)
                && job.priority != "p0"
                && !crate::gate_calm::asks_quiet(&job.extra)
                && !self.declared_gate(&job.extra)
                && self.restartable(snap, job)
                && crate::reserves::borrow_of(&job.extra).is_some_and(|(h, kinds, _)| h == host && kinds.contains_key(&crate::reserves::Kind::Game));
            let game_cap = if can_borrow_game {
                let busy = Self::reading_age(&self.config, node, now).ok()
                    .and(node.measured_idle_pct).filter(|p| p.is_finite())
                    .map(|idle| (100.0 - idle.clamp(0.0, 100.0)) / 100.0 * f64::from(node.total_cores));
                let outside = busy.map(|b| (b - self.fab_busy_on_host(snap, host, |_| false)).max(0.0));
                outside.map_or(0, |o| crate::reserves::lendable(node.total_cores, o, policy.share(crate::reserves::Kind::Game)))
            } else {
                0
            };
            capacity = capacity.min(game_cap);
        }
        Some(capacity.saturating_sub(other))
    }

    /// What a running job holds idle now, as a job waiting on its node's claims reads it (`grant_release::idle_claim`):
    /// capacity.read already holds the store lock; use its snapshot, including any live floor override.
    pub fn idle_claim_of(&self, snap: &StoreSnapshot, job: &JobRecord, now_s: f64) -> Option<grant_release::IdleClaim> {
        let mut state = self.grant_states.lock().ok()?.get(&job.job_id)?.clone();
        state.p0_idle_floor = Self::p0_idle_floor(job, self.gate_minimum(snap));
        let samples = self.cpu_samples.lock().ok()?;
        grant_release::idle_claim(&state, samples.get(&job.job_id)?, now_s, &self.config.grant_policy)
    }

    /// Run one full live scheduler tick: elastic grant-release round followed by queued dispatch.
    pub fn tick(&self) -> Result<Value, FabError> {
        let now_s = now_ms() as f64 / 1000.0;
        Ok(json!({ "grant_moves": self.run_grant_release_round(now_s, now_s)?.len(), "dispatched": self.dispatch_queued()? }))
    }

    /// Dry-run placement probe for `grant_release::hub_port_preview`.
    fn submit_core_bounds(&self, req: &SubmitRequest) -> (u32, u32) {
        let max_cores = req.max_cores.unwrap_or(self.config.default_max_cores).max(1);
        if req.extra.get("cores_exact").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
            || Self::fractional_ask(&req.extra, max_cores).is_some() {
            return (max_cores, max_cores);
        }
        // An ask is a ceiling: it starts where the grant round would leave it, core_range's least (gen3 engine.py core_range,
        // spec.cores_min). A plain `--cores N` and a seat's `--cores N:N` (gen3 stated_least) take the policy's
        // fab.cores_min_share of N for its class; a least under the most, a strict ask's least and fab's own N:N are kept.
        // Exact work says --exact WHY (above) or --strict WHY. An ask of no cores: the default.
        let min_cores = match (req.min_cores, req.max_cores) {
            (Some(min), _) if min < max_cores || req.strict => min,
            (None, None) => self.config.default_min_cores,
            (stated, _) => {
                // Its class as its record will read it (a submit's `key` is recorded as idempotency_key: keeper, push proof).
                let mut extra = req.extra.clone();
                kept_submit_fields(req, &mut extra);
                let mut ask = self.grant_ask(req.land_priority, max_cores, max_cores, req.strict, &extra);
                if let Some(min) = stated { ask.cpu_min_millicores = Some(u64::from(min) * 1000); }
                grant_release::core_range(&ask, &self.config.grant_policy).map_or(stated.unwrap_or(max_cores), |(least, _)| least)
            }
        }.max(1);
        (min_cores, max_cores.max(min_cores))
    }

    pub(crate) fn preview_placement(&self, actor: &str, req: &SubmitRequest, requires: &[String], pin_waited_ms: u64) -> Result<PreviewAnswer, PreviewRefusal> {
        let (min_cores, max_cores) = self.submit_core_bounds(req);
        let mem_ask = Self::extract_u64_extra(&req.extra, "memory_bytes", "memory_bytes").unwrap_or(0);
        let mem_need = req.extra.get("memory_need_bytes").and_then(Value::as_u64).unwrap_or(mem_ask);
        let priority = if req.priority.trim().is_empty() { crate::DEFAULT_JOB_PRIORITY } else { req.priority.trim() };
        let scratch_ask = if req.scratch_bytes > 0 { req.scratch_bytes } else { Self::extract_u64_extra(&req.extra, "scratch_bytes", "scratch_bytes").unwrap_or(0) };
        let guard = self.store.lock().map_err(|_| grant_release::classify_preview_place_error(&PreviewPlaceError::NoNodeNow("store lock poisoned".into())))?;
        let kind = Self::submit_kind(req);
        let write_bps = self.write_policy(guard.snapshot()).demand(guard.snapshot(), &kind, now_ms());
        let learned = self.learned_width(guard.snapshot(), &kind, max_cores, now_ms());
        let needs = PlacementNeeds { pin: PinSide::Neither, learned: learned.as_ref().map(|(w, why)| (*w, why.as_str())), write_bps: Some(write_bps), scratch_ask, scratch_need: scratch_ask, scratch_family: None, scratch_unseen: false, mem_ask, mem_need, mem_family: None, exclude_key: "", tmp_ask: tmp_ask_from_extra(&req.extra, scratch_ask), min_core_speed_milli: req.extra.get("min_core_speed_milli").and_then(Value::as_u64).filter(|&v| v > 0).map(|v| u32::try_from(v).unwrap_or(u32::MAX)), floor_hard: req.extra.get("floor_hard").and_then(Value::as_bool).unwrap_or(req.strict), waited_s: 0, requires, pin_waited_ms, land_work: self.preview_land_work(req), gate: self.declared_gate(&req.extra), finish: Some(FinishOf { project: &req.project, repo: &req.repo, kind: Some(&kind.kind), family: kind.family.as_deref(), follow: follow_build(req.kind.as_deref(), &req.extra, &req.artifacts, &req.command), wall_s: Some(req.timeout_secs.filter(|&t| t > 0).unwrap_or(self.config.default_job_timeout_secs)), bound: declared_wall_ms(&req.extra).is_some(), retry: false }), quiet: crate::gate_calm::asks_quiet(&req.extra), scratch_by_host: None, elastic: self.shrinkable(req.land_priority, min_cores, max_cores, req.strict, &req.extra), restartable: self.restartable_ask(req.pin_host.as_deref(), req.land_priority, priority, min_cores, max_cores, req.strict, &req.extra), executor: req.extra.get("executor").and_then(Value::as_str), drain_canary: req.extra.get(crate::node_drain::CANARY_KEY).and_then(Value::as_str) };
        match self.plan_placement_with_needs(guard.as_ref(), actor, min_cores, max_cores, req.pin_host.as_deref(), req.strict, &req.exclude_hosts, req.land_priority, priority, needs) {
            PlacementDecision::Selected { host, .. } => Ok(PreviewAnswer { transport_host: host }),
            PlacementDecision::Blocked(b) => {
                let nodes = &guard.snapshot().nodes;
                let local = (nodes.is_empty() && self.allows_local_fallback(needs.executor) && req.pin_host.is_none()).then(|| self.synthetic_local_node());
                let any_possible = nodes.values().chain(local.iter()).any(|n| !req.exclude_hosts.contains(&n.host)
                    && req.pin_host.as_deref().is_none_or(|p| !req.strict || p == n.host)
                    && ((req.pin_host.as_deref() == Some(n.host.as_str()) && needs.executor.is_none()) || Self::node_matches_executor(&self.config, n, needs.executor))
                    && self.executor.handles_node(n) && n.total_cores >= min_cores
                    && (n.memory_total_bytes == 0 || mem_need <= n.memory_total_bytes)
                    && requires.iter().all(|r| requirements::evidence(n, r) != Evidence::Unsupported));
                let err = if matches!(b.reason.as_str(), "pinned_host_not_found" | "pinned_host_excluded") || !any_possible {
                    PreviewPlaceError::Unsatisfiable(b.reason)
                } else if b.reason == "node_unreachable" { PreviewPlaceError::NodeUnreachable(b.reason) } else { PreviewPlaceError::NoNodeNow(b.reason) };
                Err(grant_release::classify_preview_place_error(&err))
            }
        }
    }

    /// A Rust job's CARGO_BUILD_JOBS on `host` (node.link_jobs): what the node's link budget leaves after the cargo jobs
    /// its other live Rust jobs run, at least 1, never past `placed`. Cargo runs up to that many rustc and linker
    /// processes at once, and a test binary's link reads its inputs and writes a binary of hundreds of MB, so N jobs each
    /// at its grant link side by side on one disk minutes after placement read it calm: the I/O bar stops new starts and
    /// cannot see a link phase still to come. None: not a Rust job, a job that set its own count (it stands), or a node
    /// with no budget (one with node.link_slots has no `*` budget: its links are already bounded).
    fn link_jobs(&self, snap: &StoreSnapshot, job: &JobRecord, host: &str, placed: u32) -> Option<u32> {
        let rust = Self::builds_rust;
        if !rust(job) || job.env.contains_key("CARGO_BUILD_JOBS") { return None; }
        let budget = self.link_words(snap, LINK_JOBS_SETTING, DEFAULT_LINK_JOBS, host, self.link_slots(snap, job, host).is_none())?;
        let others: u32 = snap.jobs.values()
            .filter(|j| j.job_id != job.job_id && j.assigned_host.as_deref() == Some(host) && matches!(j.state, JobState::Dispatched | JobState::Running | JobState::CancelRequested) && rust(j))
            .map(|j| {
                if let Some(n) = j.env.get("CARGO_BUILD_JOBS").and_then(|s| s.trim().parse::<u32>().ok()) { return n; }
                let a = j.current_attempt_id.as_ref().and_then(|id| snap.attempts.get(id));
                a.and_then(|a| a.extra.get(LINK_JOBS_KEY).or_else(|| a.extra.get("placed_cores")).and_then(Value::as_u64))
                    .and_then(|n| u32::try_from(n).ok()).or(a.map(|a| a.cores)).unwrap_or(j.allocated_cores)
            })
            .fold(0u32, u32::saturating_add);
        Some(placed.max(1).min(budget.saturating_sub(others).max(1)))
    }

    fn builds_rust(job: &JobRecord) -> bool { job.extra.get("compiler_use").and_then(Value::as_str) == Some("rust") }

    /// `host`'s count in a live `<host>=<n>` setting, or its `*` count when `wildcard` lets that stand for it.
    fn link_words(&self, snap: &StoreSnapshot, key: &str, default: &[&str], host: &str, wildcard: bool) -> Option<u32> {
        let shipped = json!(default);
        let words = crate::daemon::parse_reserve_words::<u32>(key, self.live_setting(snap, key).unwrap_or(&shipped)).ok()?;
        words.get(host).or_else(|| words.get(crate::LAND_RESERVE_WILDCARD_HOST).filter(|_| wildcard)).copied()
    }

    /// LINK_SLOTS_ENV's value for a Rust job on `host`, None when node.link_slots gives the node none. Never more slots than
    /// the node has threads: past that they bound nothing.
    fn link_slots(&self, snap: &StoreSnapshot, job: &JobRecord, host: &str) -> Option<String> {
        if !Self::builds_rust(job) { return None; }
        let slots = self.link_words(snap, LINK_SLOTS_SETTING, DEFAULT_LINK_SLOTS, host, true)?;
        let slots = snap.nodes.get(host).map_or(slots, |n| slots.min(n.total_cores.max(1)));
        let whole = |key: &str, default: u64| self.live_setting(snap, key).and_then(Value::as_u64).filter(|n| *n >= 1).unwrap_or(default);
        Some(format!("{slots} {} {}", whole(LINK_SLOT_WAIT_SETTING, DEFAULT_LINK_SLOT_WAIT_MAX_S), whole(LINK_SLOT_POLL_SETTING, DEFAULT_LINK_SLOT_POLL_MS)))
    }

    fn link_bounds(&self, snap: &StoreSnapshot, job: &JobRecord, host: &str, placed: u32) -> LinkBounds {
        LinkBounds { jobs: self.link_jobs(snap, job, host, placed), slots: self.link_slots(snap, job, host) }
    }

    fn execution_request(&self, job: &JobRecord, attempt_id: String, host: String, cores: u32, checkout: Option<(PathBuf, String)>, links: LinkBounds) -> ExecutionRequest {
        let (source_bare_dir, tip) = checkout.unzip();
        // The runner exports CARGO_BUILD_JOBS = the grant and then the job's env pairs, so both bounds ride those.
        let mut env = job.env.clone();
        if let Some(n) = links.jobs { env.insert("CARGO_BUILD_JOBS".to_owned(), n.to_string()); }
        env.remove(LINK_SLOTS_ENV);
        if let Some(word) = links.slots { env.insert(LINK_SLOTS_ENV.to_owned(), word); }
        let memory_props = job.extra.get("memory_props").and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_else(|| self.build_memory_props(&job.extra, 0));
        let input = job.extra.get("input").and_then(Value::as_str).filter(|s| !s.is_empty())
            .map(|d| (job.project.clone(), d.to_owned()));
        ExecutionRequest {
            job_id: job.job_id.clone(), attempt_id, host, cores, command: job.command.clone(),
            workdir: job.workdir.clone(), source_bare_dir, tip, env,
            timeout_secs: Some(self.wall_left_s(job, now_ms()).max(1)),
            memory_props, cpu_claim: self.cpu_claim(job),
            cargo_target: CargoTarget::for_job(job), input, artifacts: job.artifacts.clone(),
        }
    }

    pub fn fetch_artifacts_tar(
        &self,
        host: &str,
        attempt_key: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, FabError> {
        self.executor.fetch_artifacts_tar(host, attempt_key, max_bytes)
    }

    pub fn read_remote_log(
        &self,
        host: &str,
        remote_key: &str,
        offset: u64,
        limit: usize,
    ) -> Result<Option<RemoteLogSlice>, FabError> {
        self.executor.read_remote_log(host, remote_key, offset, limit)
    }

    pub fn is_remote_host(&self, host: &str) -> bool {
        self.executor.sandbox_node_root(host).is_some()
    }

    /// Submit a job, run placement, and optionally dispatch immediately on a worker thread.
    pub(crate) fn requested_requirements(&self, req: &SubmitRequest) -> Result<Vec<String>, FabError> {
        requirements::requested(req, &self.compiler_catalog, Duration::from_millis(self.config.probe_timeout_ms.max(5_000)))
    }

    fn job_executor_id(extra: &BTreeMap<String, Value>) -> &str {
        extra.get("executor").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("local")
    }

    fn job_gate_class(extra: &BTreeMap<String, Value>) -> &str {
        extra.get("gate").and_then(|g| g.get("class")).and_then(Value::as_str).unwrap_or("ordinary")
    }

    fn job_gate_authority(extra: &BTreeMap<String, Value>) -> Option<&str> {
        extra.get("gate").and_then(|g| g.get("authority")).and_then(Value::as_str).filter(|s| !s.is_empty())
    }

    /// Gen3 `fabd/engine.py:2931` (`gate_occupants`): live jobs matching executor + gate class
    /// (for `land-authority`, matches any non-RUNNING or matching authority).
    pub(crate) fn gate_occupants(snap: &StoreSnapshot, executor: &str, gate_class: &str, authority: Option<&str>) -> Vec<JobRecord> {
        snap.jobs.values().filter(|j| {
            j.state.is_live()
                && Self::job_executor_id(&j.extra) == executor
                && Self::job_gate_class(&j.extra) == gate_class
                && (gate_class != "land-authority" || j.state != JobState::Running || Self::job_gate_authority(&j.extra) == authority)
        }).cloned().collect()
    }

    /// Populate placement provenance on a new attempt record (`project`, `placement_calm`, and
    /// `contention: { node, node_boot_id, executor, attempt_id }`) so `job.get` exposes custody
    /// provenance from placement time even if the node later reboots.
    fn attempt_extra(
        &self,
        snap: &StoreSnapshot,
        job: &JobRecord,
        host: &str,
        attempt_id: &str,
        placed_cores: u32,
        calm: Option<&crate::gate_calm::CalmResult>,
    ) -> BTreeMap<String, Value> {
        let mut extra: BTreeMap<String, Value> = calm
            .map(|c| (crate::gate_calm::CALM_KEY.to_owned(), c.doc(Some(attempt_id))))
            .into_iter()
            .collect();
        // The attempt grant can shrink; the dispatch ceiling must survive it and daemon restarts.
        extra.insert("placed_cores".to_owned(), json!(placed_cores));
        extra.insert(crate::write_rate::CLAIM.into(), json!(self.write_policy(snap).demand(snap, &Self::kind_key(job), now_ms())));
        let node_rec = snap.nodes.get(host);
        if let Some(sample) = node_rec.and_then(crate::write_rate::Policy::launch_sample) {
            extra.insert("write_io".into(), json!(sample));
        }
        let node_boot_id = node_rec.and_then(crate::probe::boot_id_of);
        let exec_id = job
            .extra
            .get("executor")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                node_rec
                    .and_then(|n| n.executor.as_deref())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                self.config
                    .extra
                    .get("default_executor")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(if host == "local" { "local" } else { "nodes" });
        extra.insert("project".to_owned(), json!(job.project));
        extra.insert(
            "contention".to_owned(),
            json!({
                "node": host,
                "node_boot_id": node_boot_id,
                "executor": exec_id,
                "attempt_id": attempt_id,
            }),
        );
        extra
    }

    pub fn submit_job(&self, actor: &str, req: SubmitRequest) -> Result<Value, FabError> {
        self.submit_job_with_gate_auth(actor, req, &|_, _, _| Ok(()))
    }

    pub fn submit_job_with_gate_auth(
        &self,
        actor: &str,
        req: SubmitRequest,
        authorize_cancel: CancelAuthorizer<'_>,
    ) -> Result<Value, FabError> {
        if self.config.effective_scheduler_role() == SchedulerRole::Worker {
            return Err(FabError::new(
                ErrorCode::Unavailable,
                "scheduler role is worker; placement disabled on this host",
            ));
        }
        if req.command.is_empty() {
            return Err(FabError::bad_request("command must not be empty"));
        }
        validate_artifact_selectors(&req.artifacts)?;
        let (min_cores, max_cores) = self.submit_core_bounds(&req);
        // A strict pin its node could never start is refused here, not queued to wait forever (unplaceable_cores).
        let never = {
            let guard = self.lock_store()?;
            self.unplaceable_cores(guard.snapshot(), min_cores, max_cores, req.pin_host.as_deref(), req.strict)
        };
        if let Some((words, details)) = never {
            return Err(FabError::with_details(ErrorCode::PlacementUnsatisfiable, words, details));
        }
        let keep_on_loss = req.extra.get("keep_on_loss").and_then(Value::as_bool).unwrap_or(false);
        let explicit_wall_ms = declared_wall_ms(&req.extra);
        let effective_wall_ms = match explicit_wall_ms {
            Some(ms) => Some(ms),
            None if keep_on_loss => Some(req.timeout_secs.map(|s| s.saturating_mul(1000)).unwrap_or_else(|| self.config.effective_client_kept_wall_ms())),
            None => None,
        };
        // A declared wall (fab test --wall-min) is the attempt's wall too: it raises a shorter timeout (a client's default),
        // and wall_left_s keeps every attempt within what is left of it (12-14 job_12f5eab45c8cc308c8f14d11, a land gate:
        // two 1800 s attempts cut at the client's timeout, then moved).
        let timeout_secs = match explicit_wall_ms {
            Some(ms) => req.timeout_secs.unwrap_or(0).max(ms.div_ceil(1000)),
            None => req.timeout_secs.or_else(|| effective_wall_ms.map(|ms| ms.div_ceil(1000).max(1))).unwrap_or(self.config.default_job_timeout_secs),
        }
        .max(1);

        let job_id = Self::new_id("job")?;
        let attempt_id = Self::new_id("att")?;
        let receipt_id = Self::new_id("rcpt")?;
        let ts = now_ms();
        let deadline_ms = Some(ts.saturating_add(timeout_secs.saturating_mul(1000)));
        // Classify command via `compiler_use::classify` (Slice B).
        let declared_cu = req.extra.get("compiler_use").and_then(Value::as_str).map(CompilerUse::parse).transpose().map_err(FabError::bad_request)?;
        let (live_shell_mode, live_cu_default) = {
            let guard = self.lock_store()?;
            let settings = &guard.snapshot().settings;
            let shell = settings
                .get("ci.shell_compiler_use")
                .and_then(Value::as_str)
                .and_then(|raw| ShellCompilerUse::parse(raw).ok())
                .unwrap_or(self.config.shell_compiler_use);
            let default = settings
                .get("ci.compiler_use_default")
                .and_then(Value::as_str)
                .and_then(|raw| CompilerUseDefault::parse(raw).ok())
                .unwrap_or(self.config.compiler_use_default);
            (shell, default)
        };
        let shell_mode = match req.extra.get("shell_compiler_use").and_then(Value::as_str) {
            Some(raw) => ShellCompilerUse::parse(raw).map_err(FabError::bad_request)?,
            None => live_shell_mode,
        };
        let argv_refs: Vec<&str> = req.command.iter().map(String::as_str).collect();
        let workspace = (declared_cu.is_none() && live_cu_default == CompilerUseDefault::Auto)
            .then(|| requirements::cargo_workspace(&req, Duration::from_millis(self.config.probe_timeout_ms.max(5_000)))).flatten();
        let classification = compiler_use::classify(declared_cu, &argv_refs, &self.compiler_catalog, shell_mode, workspace)
            .map_err(|compiler_use::ClassifyError::Conflict(msg)| FabError::bad_request(msg))?;
        let (cu, compiler_note) = (classification.compiler_use, classification.compiler_note());
        let kind_name = req.kind.clone().unwrap_or_else(|| "default".to_owned());
        let kind_key = Self::submit_kind(&req);
        let (kind_id, family) = (kind_key.kind.clone(), kind_key.family.clone());
        let has_secrets = req.extra.get("has_secrets").and_then(Value::as_bool).unwrap_or(false);
        let scratch_ask = if req.scratch_bytes > 0 { req.scratch_bytes } else { Self::extract_u64_extra(&req.extra, "scratch_bytes", "scratch_bytes").unwrap_or(0) };
        // Only the raw request tells a caller's ask from a default (gen3 server.py:1537 `"scratch_bytes" in asked`): the
        // clients send `--scratch-gb` as resources.scratch_bytes, which gen5 read as the ask but never marked stated.
        let scratch_explicit = req.extra.get("scratch_explicit").and_then(Value::as_bool)
            .or_else(|| req.extra.get("resources").and_then(|r| r.get("scratch_bytes")).is_some_and(|v| !v.is_null()).then_some(true));
        let mem_ask = Self::extract_u64_extra(&req.extra, "memory_bytes", "memory_bytes").unwrap_or(0);
        let mem_admission = self.scratch_book.lock().map_err(|_| FabError::internal("scratch book lock poisoned"))?.admission_memory(&kind_key, mem_ask);
        let scratch_key = self.scratch_key(&kind_key, &req.command, req.extra.contains_key("family"));
        let scratch_need = self.scratch_need_for(&scratch_key, scratch_ask, cu, has_secrets, scratch_explicit == Some(true))?;
        let claim_source = Self::claim_source(&scratch_need, scratch_ask);
        let ScratchNeed { need: scratch_need_bytes, family: scratch_family, unseen } = scratch_need;
        let explicit_mem_need = req.extra.get("memory_need_bytes").and_then(Value::as_u64);
        let (mem_need_bytes, mem_family) = match (explicit_mem_need, mem_admission.need) {
            (Some(exp), Some(obs)) if obs > exp => (obs, mem_admission.family),
            (Some(exp), _) => (exp.max(mem_ask), None),
            (None, Some(obs)) => (obs.max(mem_ask), mem_admission.family),
            (None, None) => (mem_ask, None),
        };
        let requires = self.requested_requirements(&req)?;
        let never = self.unplaceable_requires(self.lock_store()?.snapshot(), &req, &requires);
        if let Some((words, details)) = never {
            return Err(FabError::with_details(ErrorCode::PlacementUnsatisfiable, words, details));
        }
        let slot_bound = self.slot_bound_for(&req.project)?;
        // Null explicitly records a new source-less submission; absence is ambiguous in old rows.
        // Only the server-populated field supplies a bare repo, never the request's extra map.
        let mut extra = BTreeMap::from([
            ("tip".to_owned(), json!(req.tip)), ("compiler_use".to_owned(), json!(cu.as_str())), ("kind".to_owned(), json!(kind_name)),
            (KIND_ID_KEY.to_owned(), json!(kind_id)),
            ("scratch_ask_bytes".to_owned(), json!(scratch_ask)), ("scratch_need_bytes".to_owned(), json!(scratch_need_bytes)),
            ("target_slot_max_gb".to_owned(), json!(slot_bound.gb)), ("target_slot_max_setting".to_owned(), json!(slot_bound.setting)),
        ]);
        if let Some(declared) = declared_cu { extra.insert("compiler_use_requested".to_owned(), json!(declared.as_str())); }
        // Dispatch reads it: a Rust job with secrets builds in its own room, never a warm slot (CargoTarget::for_job).
        if has_secrets { extra.insert("has_secrets".to_owned(), json!(true)); }
        if let Some(ref note) = compiler_note { extra.insert("compiler_note".to_owned(), json!(note)); }
        if let Some(ref fam) = family { extra.insert("family".to_owned(), json!(fam)); }
        if let Some(exp) = scratch_explicit { extra.insert("scratch_explicit".to_owned(), json!(exp)); }
        if let Some(f) = &scratch_key.family { extra.insert("scratch_program_family".into(), json!(f)); }
        if let Some(ref prior_fam) = scratch_family { extra.insert("scratch_family_prior".to_owned(), json!(prior_fam)); }
        if unseen { extra.insert(SCRATCH_UNSEEN_KEY.to_owned(), json!(true)); }
        if let Some(ref prior_fam) = mem_family { extra.insert("memory_family_prior".to_owned(), json!(prior_fam)); }
        if mem_ask > 0 { extra.insert("memory_ask_bytes".to_owned(), json!(mem_ask)); }
        if mem_need_bytes > 0 { extra.insert("memory_need_bytes".to_owned(), json!(mem_need_bytes)); }
        for k in ["isolated_memory_bytes", "hot_in_ram", "mountinfo_path", "tmp_tmpfs_mb", "job_class", "cores_exact", "is_gate", "cpu_min_millicores", "unsandboxed", "user_manager"] {
            if let Some(v) = req.extra.get(k) { extra.insert(k.to_owned(), v.clone()); }
        }
        if req.extra.get("placement_quiet").and_then(Value::as_bool) == Some(true) {
            extra.insert("placement_quiet".to_owned(), json!(true));
        }
        let derived_unsandboxed = requirements::unsandboxed_ask(&requires).is_some();
        let derived_user_manager = requirements::has_user_manager_ask(&requires);
        if derived_unsandboxed { extra.insert("unsandboxed".to_owned(), json!(true)); }
        if derived_user_manager { extra.insert("user_manager".to_owned(), json!(true)); }
        let memory_props = self.build_memory_props(&extra, 0);
        extra.insert("memory_props".to_owned(), json!(memory_props));
        if let Some(bare) = &req.source_bare_dir {
            extra.insert("source_bare_dir".to_owned(), serde_json::to_value(bare)?);
        }
        extra.insert("disk_claim_source".to_owned(), json!(claim_source));
        kept_submit_fields(&req, &mut extra);
        if derived_unsandboxed { extra.insert("unsandboxed".to_owned(), json!(true)); }
        if derived_user_manager { extra.insert("user_manager".to_owned(), json!(true)); }
        // The wall its caller declared is owed from the first start across every retry (wave 2 E, case 12): JobEngine::wall_left_s.
        if let Some(wall_ms) = explicit_wall_ms { extra.insert(WALL_KEY.to_owned(), json!(wall_ms)); }
        if let Some(wall_ms) = effective_wall_ms {
            let mut res = req.extra.get("resources").and_then(Value::as_object).cloned().unwrap_or_default();
            res.insert("wall_ms".to_owned(), json!(wall_ms));
            extra.insert("resources".to_owned(), Value::Object(res));
        }
        if !requires.is_empty() { extra.insert("requires".to_owned(), json!(requires)); }

        // An in-process submit (land bridge, tests) gets the RPC's class too: "research" is RESEARCH_PRIORITY.
        let priority = crate::priority_class(&req.priority).unwrap_or_else(|_| req.priority.trim().to_owned());

        let gate_class = Self::job_gate_class(&extra).to_owned();
        let gate_authority = Self::job_gate_authority(&extra).map(str::to_owned);
        let exec_key = Self::job_executor_id(&extra).to_owned();
        if !matches!(gate_class.as_str(), "ordinary" | "shadow" | "land-authority") {
            return Err(FabError::bad_request("gate class needs ordinary, shadow or land-authority"));
        }
        let effective_land_priority = req.land_priority || gate_class == "land-authority";

        let (mut answer, exec_req, superseded_attempts, superseded_persisted) = {
            let mut guard = self.lock_store()?;
            // Gen3 `fabd/server.py:_gate_admit` (1224-1246): shadow blocked by live/awaiting
            // land-authority (`GATE_OCCUPIED`); land-authority checks `job.cancel` on EVERY
            // live shadow BEFORE accepting, then atomically preempts them.
            if gate_class == "shadow" && !Self::gate_occupants(guard.snapshot(), &exec_key, "land-authority", gate_authority.as_deref()).is_empty() {
                return Err(FabError::conflict("GATE_OCCUPIED: a native land authority is awaiting admission or live on this host"));
            }
            let mut preempted_attempts: Vec<String> = Vec::new();
            let mut waiting_shadow_withdrawal = false;
            if gate_class == "land-authority" {
                let shadows = Self::gate_occupants(guard.snapshot(), &exec_key, "shadow", None);
                for sh in &shadows {
                    authorize_cancel(guard.as_ref(), &sh.project, &sh.repo)?;
                }
                let preempt_reason = format!("preempted by land authority {job_id} on this host");
                for sh in &shadows {
                    if let Some(old) = guard.snapshot_mut().jobs.get_mut(&sh.job_id) {
                        old.extra.insert("reason".to_owned(), json!(preempt_reason));
                        old.extra.insert("preempted_by".to_owned(), json!(job_id));
                        old.updated_ms = ts;
                        old.revision = old.revision.saturating_add(1);
                        if old.state == JobState::Running {
                            if let Some(att_id) = old.current_attempt_id.clone() { preempted_attempts.push(att_id); }
                            old.state = JobState::CancelRequested;
                            waiting_shadow_withdrawal = true;
                        } else if old.state == JobState::CancelRequested {
                            waiting_shadow_withdrawal = true;
                        } else {
                            let unlaunched = old.current_attempt_id.clone();
                            old.state = JobState::Cancelled;
                            old.finished_ms = Some(ts);
                            if let Some(att_id) = unlaunched {
                                if let Some(a) = guard.snapshot_mut().attempts.get_mut(&att_id) {
                                    a.state = JobState::Cancelled;
                                    a.reason = Some(preempt_reason.clone());
                                    a.finished_ms = Some(ts);
                                }
                            }
                        }
                    }
                }
            }
            let commit_seq = guard.snapshot().audit_seq.saturating_add(1);
            let pass_over = if req.run_now && !req.strict {
                self.check_pass_over(guard.snapshot(), &req.project, actor, None)
            } else {
                None
            };
            // A draining service places nothing (`begin_drain`): the job waits in the queue for the next start.
            let scratch_by_host = self.scratch_by_host(guard.snapshot(), &job_id, &scratch_key, &CargoTarget::of(&req.project, &req.repo, &req.env, &extra), scratch_ask, scratch_need_bytes);
            let learned = self.learned_width(guard.snapshot(), &kind_key, max_cores, now_ms());
            let Placement { decision, note: placement_note, calm, borrow } = if waiting_shadow_withdrawal {
                let why = "waiting for exact shadow withdrawal".to_owned();
                extra.insert("last_reason".to_owned(), json!(why));
                Placement::blocked(QueueBlocker::bare(why, req.pin_host.clone(), min_cores))
            } else if self.is_draining() {
                Placement::blocked(QueueBlocker::bare("service is draining", None, min_cores))
            } else if let Some(why) = self.dispatch_pause_words() {
                Placement::blocked(QueueBlocker::bare(why, None, min_cores))
            } else if let Some(ref reason) = pass_over {
                extra.insert("last_reason".to_owned(), json!(reason));
                Placement::blocked(QueueBlocker::bare(reason.clone(), req.pin_host.clone(), min_cores))
            } else if let Some(reason) = (req.run_now && !req.strict).then(|| self.research_held_at_submit(guard.snapshot(), &job_id, effective_land_priority, &priority)).flatten() {
                extra.insert("last_reason".to_owned(), json!(reason));
                Placement::blocked(QueueBlocker::bare(reason, req.pin_host.clone(), min_cores))
            } else {
                self.plan_placement_with_needs_note(
                    guard.as_ref(), actor, min_cores, max_cores, req.pin_host.as_deref(), req.strict, &req.exclude_hosts, effective_land_priority, &priority,
                    PlacementNeeds { pin: PinSide::Neither, learned: learned.as_ref().map(|(w, why)| (*w, why.as_str())), write_bps: Some(self.write_policy(guard.snapshot()).demand(guard.snapshot(), &kind_key, now_ms())), scratch_by_host: Some(&scratch_by_host), scratch_ask, scratch_need: scratch_need_bytes, scratch_family: scratch_family.as_deref(), scratch_unseen: unseen, mem_ask, mem_need: mem_need_bytes, mem_family: mem_family.as_deref(), exclude_key: &job_id, tmp_ask: tmp_ask_from_extra(&extra, scratch_ask), min_core_speed_milli: extra.get("min_core_speed_milli").and_then(Value::as_u64).filter(|&v| v > 0).map(|v| u32::try_from(v).unwrap_or(u32::MAX)), floor_hard: extra.get("floor_hard").and_then(Value::as_bool).unwrap_or(req.strict), waited_s: 0, requires: &requires, pin_waited_ms: 0, land_work: self.job_class_of(effective_land_priority, &extra) != "bulk", gate: self.declared_gate(&extra), finish: Some(FinishOf { project: &req.project, repo: &req.repo, kind: Some(&kind_key.kind), family: kind_key.family.as_deref(), follow: follow_build(req.kind.as_deref(), &req.extra, &req.artifacts, &req.command), wall_s: Some(timeout_secs), bound: explicit_wall_ms.is_some(), retry: false }), quiet: crate::gate_calm::asks_quiet(&extra), elastic: self.shrinkable(effective_land_priority, min_cores, max_cores, req.strict, &extra), restartable: self.restartable_ask(req.pin_host.as_deref(), effective_land_priority, &priority, min_cores, max_cores, req.strict, &extra), executor: extra.get("executor").and_then(Value::as_str), drain_canary: extra.get(crate::node_drain::CANARY_KEY).and_then(Value::as_str) },
                )
            };
            if let Some(note) = placement_note { extra.insert("placement_note".to_owned(), json!(note)); }
            // The calm gate's outcome, bound to the attempt this submit starts (none yet for a queued one: dispatch binds it)
            if let Some(ref c) = calm { extra.insert(crate::gate_calm::CALM_KEY.to_owned(), c.doc(req.run_now.then_some(attempt_id.as_str()))); }

            extra.remove(FAILURE_CLASS_KEY);
            let mut job = JobRecord {
                job_id: job_id.clone(), project: req.project.clone(), repo: req.repo.clone(),
                submitted_by: actor.to_owned(), command: req.command.clone(), workdir: req.workdir.clone(),
                env: req.env.clone(), state: JobState::Accepted, min_cores, max_cores, allocated_cores: 0,
                pin_host: req.pin_host.clone(), strict: req.strict, exclude_hosts: req.exclude_hosts.clone(),
                land_priority: req.land_priority, priority, scratch_bytes: scratch_need_bytes,
                assigned_host: None, current_attempt_id: None, attempt_count: 0, exit_code: None,
                log_path: None, artifacts: req.artifacts.clone(), created_ms: ts, queued_ms: ts, deadline_ms,
                timeout_secs, requeue_count: 0, reserved_cpus: Vec::new(), updated_ms: ts,
                finished_ms: None, displaced_by: None, expected_wall_ms: req.expected_wall_ms, revision: 1, extra,
            };
            let mut superseded_attempts: Vec<String> = preempted_attempts;
            let mut superseded_persisted: Vec<(String, String, Vec<String>, Option<String>)> = Vec::new();
            let mut apply_supersede = |snap: &mut StoreSnapshot, new_job: &JobRecord| {
                let Some(mark) = new_job.extra.get("supersede_key").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
                if new_job.extra.get("kind").and_then(Value::as_str) == Some("LAND") || new_job.extra.get("gate").is_some_and(|v| !v.is_null()) { return; }
                let (new_input, reason) = (new_job.extra.get("input").and_then(Value::as_str), format!("superseded by {} (same branch and question, newer push)", new_job.job_id));
                // Where a run must happen is part of its question, as its --input is (task/13632): a pin, a --strict reason or
                // an excluded host set asks it of other nodes, so two proofs of the same tree on different hosts must both run (12-12:
                // job_6114caecb0fac64dec6a3df5 and job_310e57e63f0c2e32d00ec17c were cancelled by their twins
                // pinned to the other node). gen3's _supersede matched the key alone.
                let hosts = |j: &JobRecord| j.exclude_hosts.iter().cloned().collect::<BTreeSet<String>>();
                let same_place = |j: &JobRecord| j.pin_host == new_job.pin_host && j.strict == new_job.strict
                    && j.extra.get("strict_reason") == new_job.extra.get("strict_reason") && hosts(j) == hosts(new_job);
                let matches: Vec<StopPlan> = snap.jobs.values().filter(|j| j.job_id != new_job.job_id && j.project == new_job.project && j.repo == new_job.repo && j.submitted_by == new_job.submitted_by
                    && matches!(j.state, JobState::Accepted | JobState::Dispatched | JobState::Running) && j.extra.get("kind").and_then(Value::as_str) != Some("LAND")
                    && j.extra.get("gate").is_none_or(Value::is_null) && j.extra.get("supersede_key").and_then(Value::as_str) == Some(mark) && j.extra.get("input").and_then(Value::as_str) == new_input
                    && same_place(j))
                    .map(|j| {
                        let target = (j.current_attempt_id.is_none() && matches!(j.state, JobState::Dispatched | JobState::Running))
                            .then(|| self.persisted_stop_target(snap, j)).flatten();
                        (j.job_id.clone(), target)
                    })
                    .collect();
                for (old_id, persisted_target) in matches {
                    let Some(old) = snap.jobs.get_mut(&old_id) else { continue };
                    let (run_att, unlaunched) = (old.current_attempt_id.clone().filter(|_| old.state == JobState::Running), old.current_attempt_id.clone().filter(|_| old.state == JobState::Dispatched));
                    old.extra.insert("reason".to_owned(), json!(reason)); old.updated_ms = ts; old.revision = old.revision.saturating_add(1);
                    if let Some(att_id) = run_att { old.state = JobState::CancelRequested; superseded_attempts.push(att_id); }
                    else if let Some((h, keys, ex)) = persisted_target { old.state = JobState::CancelRequested; superseded_persisted.push((old_id.clone(), h, keys, ex)); }
                    else { old.state = JobState::Cancelled; old.finished_ms = Some(ts); }
                    if let Some(a) = unlaunched.and_then(|id| snap.attempts.get_mut(&id)) { a.state = JobState::Cancelled; a.reason = Some(reason.clone()); a.finished_ms = Some(ts); }
                }
            };
            match &decision {
                // A strict ask with its WHY waits in the queue like any other, run now or not (gen3: "a booked NODE makes it
                // wait with the placer's reason"); only a bare strict with no WHY refuses at once. Refusing the WHY form at
                // run_now (fabd's default) answered every gen5 land p0 gate QUEUE_BLOCKED with no job (12-10 17:16Z-18:42Z).
                PlacementDecision::Blocked(blocker) if !waiting_shadow_withdrawal && req.strict && !req.extra.contains_key("strict_reason") => {
                    return Err(FabError::with_details(ErrorCode::QueueBlocked, format!("strict placement blocked: {}", blocker.reason), json!({ "queue.blocker": blocker })));
                }
                PlacementDecision::Blocked(blocker) => {
                    job.extra.insert("last_reason".to_owned(), json!(blocker.reason));
                    if let Some(hold) = &blocker.finish_hold { job.extra.insert(FINISH_HOLD_KEY.to_owned(), json!(hold)); }
                    if let Some(ref dr) = blocker.disk_refusal { job.extra.insert("placement_disk".to_owned(), json!([dr])); }
                    self.checkout_provenance(&job, false)?;
                    apply_supersede(guard.snapshot_mut(), &job);
                    guard.snapshot_mut().jobs.insert(job_id.clone(), job.clone());
                    let receipt_json = serde_json::to_string(&json!({ "outcome": "ACCEPTED", "receipt_id": receipt_id, "commit_seq": commit_seq, "job_id": job_id }))?;
                    let mut answer = json!({ "job": job_id, "project_id": req.project, "tip": req.tip, "tree": req.tree, "replayed": false, "receipt": receipt_json, "queue.blocker": blocker, "compiler_use": cu.as_str(), "compiler_note": compiler_note, "scratch_need_bytes": scratch_need_bytes, "target_slot_max_gb": slot_bound.gb, "memory_props": memory_props });
                    commit_admitted(guard.as_mut(), actor, req.keyed.as_ref(), &answer)?;
                    drop(guard);
                    for att_id in superseded_attempts { let _ = self.executor.cancel_attempt(&att_id); }
                    self.stop_superseded_persisted(superseded_persisted);
                    (answer["state"], answer["job_record"]) = (json!(job.state), json!(job));
                    return Ok(answer);
                }
                PlacementDecision::Selected { host, cores } => {
                    let phys_ram = guard.snapshot().nodes.get(host).map(|n| n.memory_total_bytes).unwrap_or(0);
                    if phys_ram > 0 { let refined = self.build_memory_props(&job.extra, phys_ram); job.extra.insert("memory_props".to_owned(), json!(refined)); }
                    job.state = if req.run_now { JobState::Dispatched } else { JobState::Accepted };
                    job.allocated_cores = *cores;
                    job.assigned_host = Some(host.clone());
                    Self::claim_scratch_on(&mut job, host, &scratch_by_host);
                    if let Some((ref kinds, least)) = borrow { job.extra.insert(crate::reserves::BORROW_KEY.to_owned(), crate::reserves::borrow_doc(host, kinds, least)); }
                    let attempt_num = req.run_now.then(|| { job.current_attempt_id = Some(attempt_id.clone()); job.issue_attempt_num() });
                    let checkout = self.checkout_provenance(&job, false)?;
                    let mut exec = None;
                    if let Some(attempt_num) = attempt_num {
                        Self::record_grant(&mut job, *cores, self.gate_minimum(guard.snapshot()));
                        Self::stamp_wall_by(&mut job, ts);
                        let mut att_extra = self.attempt_extra(guard.snapshot(), &job, host, &attempt_id, *cores, calm.as_ref());
                        let links = self.link_bounds(guard.snapshot(), &job, host, *cores);
                        if let Some(n) = links.jobs { att_extra.insert(LINK_JOBS_KEY.to_owned(), json!(n)); }
                        guard.snapshot_mut().attempts.insert(attempt_id.clone(), AttemptRecord {
                            attempt_id: attempt_id.clone(), job_id: job_id.clone(), attempt_num, host: host.clone(),
                            cores: *cores, state: JobState::Dispatched, exit_code: None, reason: None,
                            log_path: None, started_ms: ts, finished_ms: None,
                            extra: att_extra,
                        });
                        self.record_placed_claims(host, &job, *cores, *cores, ts);
                        exec = Some(self.execution_request(&job, attempt_id.clone(), host.clone(), *cores, checkout, links));
                    }
                    apply_supersede(guard.snapshot_mut(), &job);
                    let receipt_json = serde_json::to_string(&json!({ "outcome": "ACCEPTED", "receipt_id": receipt_id, "commit_seq": commit_seq, "job_id": job_id }))?;
                    let answer = json!({ "job": job_id, "project_id": req.project, "host": host, "tip": req.tip, "tree": req.tree, "replayed": false, "receipt": receipt_json, "compiler_use": cu.as_str(), "compiler_note": compiler_note, "scratch_need_bytes": scratch_need_bytes, "target_slot_max_gb": slot_bound.gb, "memory_props": job.extra.get("memory_props").cloned().unwrap_or_else(|| json!(memory_props)) });
                    guard.snapshot_mut().jobs.insert(job_id.clone(), job);
                    commit_admitted(guard.as_mut(), actor, req.keyed.as_ref(), &answer)?;
                    (answer, exec, superseded_attempts, superseded_persisted)
                }
            }
        };

        for att_id in superseded_attempts { let _ = self.executor.cancel_attempt(&att_id); }
        self.stop_superseded_persisted(superseded_persisted);

        if let Some(exec_req) = exec_req {
            self.spawn_attempt_thread(exec_req);
        }

        let job = {
            let guard = self.lock_store()?;
            guard
                .snapshot()
                .jobs
                .get(&job_id)
                .cloned()
                .ok_or_else(|| FabError::not_found("submitted job disappeared"))?
        };
        (answer["state"], answer["job_record"]) = (json!(job.state), json!(job));
        Ok(answer)
    }

    /// An attempt whose try the job got back (a drain or a restart withdrew it): no try of the job's, which a reopen reads
    /// from its row (`ATTEMPT_REFUNDED_KEY`).
    fn refund_attempt(attempts: &mut BTreeMap<String, AttemptRecord>, attempt_id: &str) {
        if let Some(att) = attempts.get_mut(attempt_id) {
            att.extra.insert(crate::store::ATTEMPT_REFUNDED_KEY.to_owned(), json!(true));
        }
    }

    /// Whether any attempt of `job` other than `skip_attempt_id` actually launched (not withdrawn before launch).
    fn prior_attempt_ran(attempts: &BTreeMap<String, AttemptRecord>, job: &JobRecord, skip_attempt_id: Option<&str>) -> bool {
        let withdrawn = |reason: Option<&str>| reason.is_some_and(|r| r.starts_with("launch_withdrawn:") || r == RESTART_WITHDRAWN_REASON);
        if attempts.values().any(|a| {
            a.job_id == job.job_id
                && skip_attempt_id != Some(a.attempt_id.as_str())
                && !withdrawn(a.reason.as_deref())
        }) {
            return true;
        }
        job.extra.get(ATTEMPT_HISTORY_KEY)
            .and_then(Value::as_array)
            .is_some_and(|rows| rows.iter().any(|r| {
                skip_attempt_id != r.get("attempt").and_then(Value::as_str)
                    && !withdrawn(r.get("reason").and_then(Value::as_str))
            }))
    }

    /// Launch registration of one dispatched attempt under the store lock after `Executor::prepare`.
    fn register_launch(snap: &mut StoreSnapshot, req: &ExecutionRequest, prepared: bool, draining: bool, ts: u64) -> Launch {
        let current = snap.jobs.get(&req.job_id).is_some_and(|j| j.state == JobState::Dispatched && j.current_attempt_id.as_deref() == Some(req.attempt_id.as_str()));
        let withdraw = |snap: &mut StoreSnapshot, reason: String| {
            if let Some(att) = snap.attempts.get_mut(&req.attempt_id) {
                if !att.state.is_terminal() { att.state = JobState::Cancelled; att.reason = Some(reason); att.finished_ms = Some(ts); }
            }
        };
        if !current {
            let state = snap.jobs.get(&req.job_id).map(|j| format!("{:?}", j.state)).unwrap_or_else(|| "gone".to_owned());
            withdraw(snap, format!("launch_withdrawn: job reads {state} for this attempt"));
            return Launch::Withdrawn;
        }
        if !prepared { return Launch::Run; }
        // The final launch is fenced too: a drain hold set after this attempt was placed sends it back to the queue,
        // unlaunched, unless it is that drain's own return canary (crate::node_drain; a plain hold fences placement only).
        let canary = snap.jobs.get(&req.job_id).and_then(crate::node_drain::canary_of);
        let drained = crate::node_drain::launch_withdrawn(&snap.node_holds, &req.host, canary, ts);
        if draining || drained.is_some() {
            withdraw(snap, drained.unwrap_or_else(|| "launch_withdrawn: service draining".to_owned()));
            Self::refund_attempt(&mut snap.attempts, &req.attempt_id);
            if let Some(job) = snap.jobs.get_mut(&req.job_id) {
                job.state = JobState::Accepted; job.assigned_host = None; job.allocated_cores = 0;
                job.current_attempt_id = None; job.attempt_count = job.attempt_count.saturating_sub(1);
                if job.attempt_count == 0 && !Self::prior_attempt_ran(&snap.attempts, job, Some(&req.attempt_id)) {
                    job.extra.remove(WALL_BY_KEY);
                }
                job.updated_ms = ts; job.revision = job.revision.saturating_add(1);
            }
            return Launch::Withdrawn;
        }
        if let Some(job) = snap.jobs.get_mut(&req.job_id) { job.state = JobState::Running; job.updated_ms = ts; job.revision = job.revision.saturating_add(1); }
        if let Some(att) = snap.attempts.get_mut(&req.attempt_id) {
            att.state = JobState::Running;
            // The engine's first sight of the attempt running: `fab status --waits` reads it as the job's start.
            att.extra.entry(crate::queue_waits::RUNNING_MS_KEY.to_owned()).or_insert_with(|| json!(ts));
        }
        Launch::Run
    }

    /// `job.attempt_history_max` as configured.
    fn attempt_history_max(config: &FabConfig) -> usize {
        config.extra.get("job.attempt_history_max").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).unwrap_or(DEFAULT_ATTEMPT_HISTORY_MAX)
    }

    /// Append an ended attempt to `job`'s ATTEMPT_HISTORY_KEY (once per attempt), keeping the newest `max`.
    fn record_attempt_end(job: &mut JobRecord, attempt_id: &str, node: &str, reason: &str, exit_code: Option<i32>, ts: u64, max: usize) {
        if max == 0 { job.extra.remove(ATTEMPT_HISTORY_KEY); return; }
        let mut rows = job.extra.get(ATTEMPT_HISTORY_KEY).and_then(Value::as_array).cloned().unwrap_or_default();
        if rows.iter().any(|r| r.get("attempt").and_then(Value::as_str) == Some(attempt_id)) { return; }
        rows.push(json!({ "attempt": attempt_id, "node": node, "reason": reason, "exit_code": exit_code, "ended_ms": ts }));
        let cut = rows.len().saturating_sub(max);
        rows.drain(..cut);
        job.extra.insert(ATTEMPT_HISTORY_KEY.to_owned(), Value::Array(rows));
    }

    fn fail_attempt(snap: &mut StoreSnapshot, req: &ExecutionRequest, msg: String, ts: u64, history_max: usize) {
        if let Some(job) = snap.jobs.get_mut(&req.job_id) {
            Self::record_attempt_end(job, &req.attempt_id, &req.host, &msg, None, ts, history_max);
            if job.current_attempt_id.as_deref() == Some(&req.attempt_id) && !job.state.is_terminal() {
                job.state = JobState::Failed; job.finished_ms = Some(ts); job.updated_ms = ts;
                // The job's own record says why, as a refusal before launch does: an attempt record need not outlive a
                // restart (one gen3's store kept no row of), and a re-adopted attempt's failure is read here.
                job.extra.insert("reason".to_owned(), json!(msg));
                job.set_failure_class(Some(FailureClass::Infra));
            }
        }
        if let Some(att) = snap.attempts.get_mut(&req.attempt_id) {
            att.state = JobState::Failed; att.reason = Some(msg); att.finished_ms = Some(ts);
            att.extra.insert(FAILURE_CLASS_KEY.to_owned(), json!(FailureClass::Infra.as_str()));
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// A node the attempt on `req.host` can be moved off to now: the attempt is the job's current one, the job is neither
    /// stopping nor pinned (a --host pin chose the node: gen3 overrun_bar never moves one), and another Online node it has
    /// not been excluded from could take it. The disk-full and the overrun move share it, so neither sends a job back to a
    /// queue no node can ever take it from.
    fn movable_off(snap: &StoreSnapshot, job: &JobRecord, req: &ExecutionRequest, executor: &dyn Executor, config: &FabConfig) -> bool {
        job.current_attempt_id.as_deref() == Some(&req.attempt_id)
            && !job.state.is_terminal() && job.state != JobState::CancelRequested && job.pin_host.is_none()
            && snap.nodes.values().any(|n| n.host != req.host && !job.exclude_hosts.contains(&n.host) && n.status == NodeStatus::Online && n.total_cores >= job.min_cores && executor.handles_node(n)
                && Self::node_matches_executor(config, n, job.extra.get("executor").and_then(Value::as_str))
                && requirements::supports(n, &requirements::recorded(&job.extra)))
    }

    /// gen3 fabd/engine.py `_back_to_queue`: the attempt on `req.host` did no work this job keeps (a full disk) or was
    /// stopped to move it (an overrun). The attempt ends CANCELLED with `replaced` and `mark` (gen3 ABORTED), the job
    /// waits in the queue again, ACCEPTED, the node it left denied (`exclude_hosts`, never relaxed: `moved_off`), its
    /// `last_reason` set and an `outcome` receipt written.
    #[allow(clippy::too_many_arguments)]
    fn back_to_queue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, reason: &str, mark: (&str, Value), outcome: &str, receipt: Value, config: &FabConfig, ts: u64) {
        if let Some(att) = snap.attempts.get_mut(&req.attempt_id) {
            att.state = JobState::Cancelled; att.exit_code = Some(output.exit_code); att.log_path = Some(output.log_path.clone());
            att.reason = Some(reason.to_owned()); att.finished_ms = Some(ts);
            att.extra.insert("replaced".to_owned(), json!(req.host));
            att.extra.insert(mark.0.to_owned(), mark.1);
        }
        if let Some(job) = snap.jobs.get_mut(&req.job_id) {
            Self::record_attempt_end(job, &req.attempt_id, &req.host, reason, Some(output.exit_code), ts, Self::attempt_history_max(config));
            if !job.exclude_hosts.contains(&req.host) { job.exclude_hosts.push(req.host.clone()); }
            Self::requeue_job_record(job, ts, config.default_job_timeout_secs, None);
            job.current_attempt_id = None; job.log_path = Some(output.log_path.clone());
            job.extra.insert("last_reason".to_owned(), json!(reason));
            for k in ["disk_reading", "disk_hw", "observed_memory_bytes"] { job.extra.remove(k); }
        }
        let key = format!("{}:{}:{}", outcome.to_ascii_lowercase(), req.job_id, req.attempt_id);
        snap.receipts.insert(key.clone(), Receipt {
            key, principal: "fabd".to_owned(), op: outcome.to_owned(), payload_hash: String::new(),
            response: receipt, created_ms: ts, extra: BTreeMap::new(),
        });
    }

    fn hot_disk_below_floor(terminal: Option<&TerminalResources>, config: &FabConfig) -> Option<u64> {
        let floor_bytes = config.node_min_free_gb.saturating_mul(crate::BYTES_PER_GIB);
        terminal
            .filter(|tr| tr.cgroup_empty)
            .and_then(|tr| tr.hot_disk)
            .filter(|&(free, size)| free <= size && free < floor_bytes)
            .map(|(free, _)| free)
    }

    fn try_disk_full_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, line: &str, executor: &dyn Executor, config: &FabConfig, ts: u64) -> bool {
        // Gen3 880e93151a91 + 118dacf702c3: infra:disk_full moves ONLY when the node's own terminal
        // .hotdisk record (read by LOOKUP_SH into TerminalResources.hot_disk on an exit whose cgroup
        // was seen empty) is strictly below node.min_free_gb. A log line alone never authorizes a move.
        let term = snap.attempts.get(&req.attempt_id)
            .and_then(|a| a.extra.get("terminal_resources"))
            .and_then(|r| serde_json::from_value::<TerminalResources>(r.clone()).ok());
        let Some(hot_free_bytes) = Self::hot_disk_below_floor(term.as_ref(), config) else { return false; };
        let eligible = snap.jobs.get(&req.job_id).is_some_and(|job| {
            !snap.attempts.values().any(|a| a.job_id == req.job_id && a.extra.contains_key("disk_full"))
                && Self::movable_off(snap, job, req, executor, config)
        });
        if !eligible { return false; }
        let reason = format!("infra:disk_full on {} (exit {}: {}; its hot disk {} MB free at exit): moved to another node", req.host, output.exit_code, line, hot_free_bytes >> 20);
        Self::back_to_queue(snap, req, output, &reason, ("disk_full", json!({ "exit": output.exit_code, "line": line })), "DISK_FULL_REPLACED",
            json!({ "outcome": "DISK_FULL_REPLACED", "job_id": req.job_id, "full_node": req.host, "exit_code": output.exit_code, "line": line }), config, ts);
        true
    }

    /// crate::reserves: an attempt a reserve's owner stopped (`JobEngine::reserve_yield_round`, the job's `YIELD_KEY` naming
    /// this very attempt) has ended, so its stop is confirmed and its claim goes: the job waits in the queue again, ACCEPTED,
    /// with no attempt charged and its `preempt_count` one up, and its node is not denied (the loan, not the node, ended).
    /// The attempt ends CANCELLED, marked `yielded`. -> false for any other cancelled attempt (a user's stop ends the job).
    fn try_yield_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, config: &FabConfig, ts: u64) -> bool {
        let Some(job) = snap.jobs.get_mut(&req.job_id) else { return false };
        let Some(y) = job.extra.get(crate::reserves::YIELD_KEY).cloned() else { return false };
        if y.get("attempt").and_then(Value::as_str) != Some(req.attempt_id.as_str()) || job.current_attempt_id.as_deref() != Some(req.attempt_id.as_str())
            || !matches!(job.state, JobState::Running | JobState::Dispatched) { return false; }
        let why = format!("yielded on {}: {} (back in the queue, no attempt charged)", req.host, y.get("why").and_then(Value::as_str).unwrap_or("a reserve's owner woke"));
        Self::record_attempt_end(job, &req.attempt_id, &req.host, &why, Some(output.exit_code), ts, Self::attempt_history_max(config));
        Self::requeue_job_record(job, ts, config.default_job_timeout_secs, None);
        job.attempt_count = job.attempt_count.saturating_sub(1);
        job.current_attempt_id = None; job.log_path = Some(output.log_path.clone());
        let n = job.extra.get("preempt_count").and_then(Value::as_u64).unwrap_or(0).saturating_add(1);
        job.extra.insert("preempt_count".to_owned(), json!(n));
        job.extra.insert("last_reason".to_owned(), json!(why));
        if let Some(by) = y.get("for").and_then(Value::as_str) { job.extra.insert("preempted_by".to_owned(), json!(by)); }
        job.extra.remove(crate::reserves::BORROW_KEY); job.extra.remove(crate::reserves::YIELD_KEY);
        if let Some(att) = snap.attempts.get_mut(&req.attempt_id) {
            att.state = JobState::Cancelled; att.exit_code = Some(output.exit_code); att.log_path = Some(output.log_path.clone());
            att.reason = Some(why.clone()); att.finished_ms = Some(ts);
            att.extra.insert("yielded".to_owned(), y);
        }
        true
    }

    /// Gen3 overrun_bar keeps LAND, actual gates, and jobs with a state home on their node. A priority or a
    /// reserve claim is not a gate. A job that declared its wall (`WALL_KEY`, fab test --wall-min, as every scripts/land gate
    /// since wave 3) stays too: its verdict is owed within that wall from its first start, so a moved attempt has none of it
    /// left (12-14 job_12f5eab45c8cc308c8f14d11: a p0 land gate, kind TEST, no gate marker, moved twice at 30 min each).
    /// Apply this only to overrun: disk-full has its own move policy.
    fn overrun_stays_put(job: &JobRecord) -> Option<&'static str> {
        if job.extra.get("kind").and_then(Value::as_str) == Some("LAND") {
            Some("LAND jobs do not move on overrun")
        } else if job.extra.contains_key(WALL_KEY) {
            Some("a job with a declared wall owes its verdict within it: another attempt would have none of it left")
        } else if job.extra.get("gate").is_some_and(|v| !v.is_null()) {
            Some("gate jobs do not move on overrun")
        } else if job.extra.get(crate::sqlite_store::GEN3_STATE_HOME_KEY).is_some_and(|v| !v.is_null()) {
            Some("state-home jobs do not move on overrun")
        } else {
            None
        }
    }

    /// An attempt the executor stopped past the job's wall (`output.overrun`) moves the job to another node while it has
    /// attempts left and a node could take it (gen3 fabd/engine.py `_overrun_requeue` -> `_back_to_queue`: ACCEPTED, the
    /// old node denied). -> false when it may not move: the attempt end is then the job's verdict, FAILED with its
    /// WALL_EXCEEDED reason (`wall_exceeded_reason`), as gen3's `publish_result` ends a job its wall stopped.
    fn try_overrun_requeue(snap: &mut StoreSnapshot, req: &ExecutionRequest, output: &ExecutionOutput, executor: &dyn Executor, config: &FabConfig, ts: u64) -> bool {
        let eligible = snap.jobs.get(&req.job_id).is_some_and(|job| {
            job.attempt_count < config.max_job_attempts && Self::overrun_stays_put(job).is_none()
                && Self::movable_off(snap, job, req, executor, config)
        });
        if !eligible { return false; }
        let attempt = snap.jobs.get(&req.job_id).map_or(0, |j| j.attempt_count);
        // The job's wall, not the request's: an attempt re-adopted after a fabd restart carries only what was left of it
        // (12-14: "past its 335s wall" on an attempt that ran 1801 s of 1800).
        let wall_s = snap.jobs.get(&req.job_id).map(|j| j.timeout_secs).filter(|&t| t > 0)
            .or(req.timeout_secs).unwrap_or(config.default_job_timeout_secs);
        let reason = format!("{OVERRUN_REASON} on {} past its {wall_s}s wall (attempt {attempt} of {}): moved to another node", req.host, config.max_job_attempts);
        Self::back_to_queue(snap, req, output, &reason, ("overrun", json!({ "from": req.host, "wall_s": wall_s, "attempt": attempt })), "OVERRUN_REPLACED",
            json!({ "outcome": "OVERRUN_REPLACED", "job_id": req.job_id, "from": req.host, "wall_s": wall_s, "attempt": attempt }), config, ts);
        true
    }

    /// The reason a job ends FAILED with when its wall stopped its last attempt and it may not move again (gen3
    /// fabd/engine.py publish_result: a CANCEL_REQUESTED job whose reason is WALL_EXCEEDED ends FAILED).
    fn wall_exceeded_reason(job: &JobRecord, host: &str, wall_s: u64, max_attempts: u32) -> String {
        let why = if job.attempt_count >= max_attempts { format!("attempt {} of {max_attempts}", job.attempt_count) }
            else if job.pin_host.is_some() { "pinned to its node".to_owned() }
            else { Self::overrun_stays_put(job).unwrap_or("no other node could take it").to_owned() };
        format!("WALL_EXCEEDED: ran past its {wall_s}s wall on {host} ({why})")
    }

    fn spawn_attempt_thread(&self, exec_req: ExecutionRequest) {
        self.spawn_attempt(exec_req, false);
    }

    /// The attempt thread: launch `exec_req` (prepare, register_launch, execute), or with `adopt` re-adopt the attempt
    /// the last process launched (`Executor::adopt_attempt`), and record its end either way.
    fn spawn_attempt(&self, mut exec_req: ExecutionRequest, adopt: bool) {
        let (store, executor, config) = (Arc::clone(&self.store), Arc::clone(&self.executor), self.config.clone());
        let (quarantined, dispatch, watchdog, memory_claims, scratch_book) = (Arc::clone(&self.quarantined_nodes), Arc::clone(&self.dispatch_wake), Arc::clone(&self.watchdog_wake), Arc::clone(&self.memory_claims), Arc::clone(&self.scratch_book));
        let (grant_states, cpu_samples, draining, disk_full_requeue, job_quiet) = (Arc::clone(&self.grant_states), Arc::clone(&self.cpu_samples), Arc::clone(&self.draining), Arc::clone(&self.disk_full_requeue), Arc::clone(&self.job_quiet));
        let paused = Arc::clone(&self.dispatch_lease);
        let fail_req = exec_req.clone();
        let in_flight = InFlight(Arc::clone(&self.attempts_in_flight), exec_req.attempt_id.clone());
        if adopt {
            // In flight from now: a placement-health sweep never reads a re-adopted attempt as stuck before its thread runs.
            if let Ok(mut set) = in_flight.0.lock() { set.insert(exec_req.attempt_id.clone()); }
        }

        let submit_res = self.attempt_pool.submit(move || {
            let in_flight = in_flight;
            let run_result = if adopt {
                // A restart's re-adoption (recover_orphans): the attempt is launched already, on its node.
                // The first (startup) probe found a candidate. Only the node can confirm that the
                // second probe and attach succeeded. Do not wait for the job to finish to report it.
                let mut confirmed = false;
                let result = executor.adopt_attempt(&exec_req, &mut || {
                    if confirmed { return; }
                    confirmed = true;
                    eprintln!("fabd: restart: adopted {} attempt {} on {}", exec_req.job_id, exec_req.attempt_id, exec_req.host);
                    if let Ok(mut guard) = store.lock() {
                        if let Some(a) = guard.snapshot_mut().attempts.get_mut(&exec_req.attempt_id) {
                            let n = a.extra.get(RESTART_ADOPTED_KEY).and_then(Value::as_u64).unwrap_or(0);
                            a.extra.insert(RESTART_ADOPTED_KEY.to_owned(), json!(n.saturating_add(1)));
                            if let Err(e) = guard.commit() { eprintln!("fabd: restart: adoption record for {} not saved: {e}", exec_req.job_id); }
                        }
                    }
                });
                if let Err(err) = &result {
                    let stage = if confirmed { "session lost after adoption" } else { "adoption failed" };
                    eprintln!("fabd: restart: {stage}: {} attempt {} on {} ({:?})", exec_req.job_id, exec_req.attempt_id, exec_req.host, err.code);
                }
                result
            } else {
                let mut isolation: Option<node_runner::JobIsolation> = None;
                if let Ok(mut guard) = store.lock() {
                    let snap = guard.snapshot();
                    let art_err_exit = crate::effective_artifact_error_exit(
                        snap.settings.get("artifact.error_exit"),
                        config.extra.get("artifact.error_exit"),
                    );
                    exec_req.env.insert(node_runner::INTERNAL_ARTIFACT_ERROR_EXIT_ENV.to_owned(), art_err_exit.to_string());
                    let sandbox = snap.settings.get("job.sandbox").and_then(Value::as_str).unwrap_or(&config.job_sandbox).to_owned();
                    let sandbox_net = snap.settings.get("job.sandbox_network").and_then(Value::as_str).unwrap_or(&config.job_sandbox_network).to_owned();
                    if let Some(job) = snap.jobs.get(&exec_req.job_id) {
                        let iso_net = job.extra.get("isolated_network").and_then(Value::as_str).map(str::to_owned);
                        let unsandboxed = requirements::effective_unsandboxed(&job.extra);
                        let user_manager = requirements::effective_user_manager(&job.extra);
                        let docker = job.extra.get("docker").and_then(Value::as_bool).unwrap_or(false);
                        let is_land = job.extra.get("kind").and_then(Value::as_str) == Some("LAND");
                        let hub_ports: Vec<u16> = job.extra.get("hub_ports").and_then(Value::as_array)
                            .map(|a| a.iter().filter_map(|v| v.as_u64().and_then(|n| u16::try_from(n).ok())).collect()).unwrap_or_default();
                        let exec_id = job.extra.get("executor").and_then(Value::as_str)
                            .or_else(|| snap.nodes.get(&exec_req.host).and_then(|nd| nd.executor.as_deref()))
                            .or_else(|| (exec_req.host == "local").then_some("local"));
                        if let Some((_, why)) = node_runner::isolation_refusal(&sandbox, &sandbox_net, iso_net.as_deref(), exec_id, unsandboxed, user_manager, docker, &hub_ports, is_land) {
                            let ts = now_ms();
                            let msg = format!("refused before launch: {why}");
                            if let Some(att) = guard.snapshot_mut().attempts.get_mut(&exec_req.attempt_id) { att.state = JobState::Failed; att.reason = Some(msg.clone()); att.finished_ms = Some(ts); att.extra.insert(FAILURE_CLASS_KEY.to_owned(), json!(FailureClass::Infra.as_str())); }
                            if let Some(j) = guard.snapshot_mut().jobs.get_mut(&exec_req.job_id) { j.state = JobState::Failed; j.finished_ms = Some(ts); j.updated_ms = ts; j.revision = j.revision.saturating_add(1); j.extra.insert("reason".to_owned(), json!(msg)); j.set_failure_class(Some(FailureClass::Infra)); }
                            if let Ok(mut c) = memory_claims.lock() { c.unplace(&exec_req.job_id); }
                            if let Ok(mut g) = grant_states.lock() { g.remove(&exec_req.job_id); }
                            if let Ok(mut s) = cpu_samples.lock() { s.remove(&exec_req.job_id); }
                            let _ = guard.commit();
                            dispatch.ring();
                            watchdog.ring();
                            return;
                        }
                        isolation = node_runner::job_isolation(&sandbox, &sandbox_net, iso_net.as_deref(), unsandboxed, user_manager).ok().flatten();
                        if let Some(ref iso) = isolation {
                            exec_req.env.insert("FAB_JOB_NETWORK".to_owned(), iso.network.clone());
                            exec_req.env.insert("FAB_JOB_PID".to_owned(), iso.pid.clone());
                        }
                        // gen3 nodejob.py job_env: FAB_CORE_SPEED is the node's declared single-core speed (inventory
                        // capabilities.core_speed, the fastest node 1.0), set only where the node declares one, so a suite
                        // scales a fixed wall limit to the node it landed on; the job's own env wins (gen3 env.update(own)).
                        // 12-11 job_0a22a603534f6d60b23b382c: the gate read timeout_scale=1 on a node rated 0.28 and a
                        // 3600 s leg was killed at 3310 s.
                        if let Some(milli) = snap.nodes.get(&exec_req.host).and_then(|n| n.catalog_speed_milli).filter(|&m| m > 0) {
                            exec_req.env.entry("FAB_CORE_SPEED".to_owned()).or_insert_with(|| core_speed_env(milli));
                        }
                        if let Some(node_root) = executor.sandbox_node_root(&exec_req.host) {
                            let keep = node_runner::sandbox_keep(
                                snap.settings.get("job.sandbox_home_keep"),
                                config.extra.get("job.sandbox_home_keep"),
                            );
                            let hide = node_runner::sandbox_hide(
                                snap.settings.get("job.sandbox_hide"),
                                config.extra.get("job.sandbox_hide"),
                                &config.data_dir,
                            );
                            let repo_key = format!("{}-{}", job.project, job.repo);
                            exec_req.env.insert("FAB_KEY".to_owned(), repo_key.clone());
                            exec_req.env.insert("FAB_PROJECT_ID".to_owned(), job.project.clone());
                            let isolated_home = job.extra.get("isolated_home").and_then(Value::as_bool).unwrap_or(true);
                            if isolated_home {
                                exec_req.env.remove("FAB_HOME_PROFILE");
                            } else {
                                exec_req.env.insert("FAB_HOME_PROFILE".to_owned(), node_runner::OPEN_HOME_MARKER.to_owned());
                            }
                            let has_secrets = job.extra.get("has_secrets").and_then(Value::as_bool).unwrap_or(false);
                            if has_secrets {
                                exec_req.env.insert(node_runner::INTERNAL_SECRETS_ENV.to_owned(), "1".to_owned());
                            } else {
                                exec_req.env.remove(node_runner::INTERNAL_SECRETS_ENV);
                            }
                            match node_runner::box_node_argv(
                                &sandbox,
                                &node_root,
                                &keep,
                                &hide,
                                &repo_key,
                                &sandbox_net,
                                iso_net.as_deref(),
                                unsandboxed,
                                docker,
                                user_manager,
                                &exec_req.command,
                            ) {
                                Ok(boxed) => {
                                    exec_req.command = boxed;
                                    if sandbox == "bwrap" && !unsandboxed && !user_manager {
                                        let setting = |k: &str| snap.settings.get(k).or_else(|| config.extra.get(k)).and_then(Value::as_str).map(str::to_owned);
                                        let checkout = setting("job.checkout_mount").unwrap_or_default();
                                        let root = setting("job.sccache_mount").unwrap_or_else(|| node_runner::DEFAULT_SCCACHE_MOUNT.to_owned());
                                        exec_req.env.extend(node_runner::fixed_mounts(&checkout, &root, &exec_req.cargo_target));
                                    }
                                }
                                Err(err) => {
                                    let ts = now_ms();
                                    let msg = format!("refused before launch: {}", err.message);
                                    if let Some(att) = guard.snapshot_mut().attempts.get_mut(&exec_req.attempt_id) { att.state = JobState::Failed; att.reason = Some(msg.clone()); att.finished_ms = Some(ts); att.extra.insert(FAILURE_CLASS_KEY.to_owned(), json!(FailureClass::Infra.as_str())); }
                                    if let Some(j) = guard.snapshot_mut().jobs.get_mut(&exec_req.job_id) { j.state = JobState::Failed; j.finished_ms = Some(ts); j.updated_ms = ts; j.revision = j.revision.saturating_add(1); j.extra.insert("reason".to_owned(), json!(msg)); j.set_failure_class(Some(FailureClass::Infra)); }
                                    if let Ok(mut c) = memory_claims.lock() { c.unplace(&exec_req.job_id); }
                                    if let Ok(mut g) = grant_states.lock() { g.remove(&exec_req.job_id); }
                                    if let Ok(mut s) = cpu_samples.lock() { s.remove(&exec_req.job_id); }
                                    let _ = guard.commit();
                                    dispatch.ring();
                                    watchdog.ring();
                                    return;
                                }
                            }
                        }
                    }
                }
                let prepared = executor.prepare(&exec_req);
                let launch = match store.lock() {
                    Ok(mut guard) => {
                        let launch = Self::register_launch(guard.snapshot_mut(), &exec_req, prepared.is_ok(), draining.load(Ordering::SeqCst) || DispatchLease::in_force(&paused), now_ms());
                        if launch == Launch::Run && prepared.is_ok() {
                            if let Some(ref iso) = isolation {
                                if let Some(att) = guard.snapshot_mut().attempts.get_mut(&exec_req.attempt_id) { att.extra.insert("isolation".to_owned(), json!(iso)); }
                                if let Some(j) = guard.snapshot_mut().jobs.get_mut(&exec_req.job_id) { j.extra.insert("isolation".to_owned(), json!(iso)); }
                            } else if let Some(j) = guard.snapshot_mut().jobs.get_mut(&exec_req.job_id) {
                                j.extra.remove("isolation");
                            }
                        }
                        if launch == Launch::Run {
                            if let Ok(mut set) = in_flight.0.lock() { set.insert(exec_req.attempt_id.clone()); }
                        }
                        let _ = guard.commit();
                        if launch == Launch::Run { executor.expect_launch(&exec_req.attempt_id); }
                        launch
                    }
                    Err(_) => Launch::Withdrawn,
                };
                if launch == Launch::Withdrawn { return; }

                prepared.and_then(|()| executor.execute(&exec_req))
            };
            // What the run teaches the scratch book (book_sample) and what infra:disk_full reads (try_disk_full_requeue), read
            // before `settled` drops the attempt's route. 12-12: no live path read it (only the node.lookup rpc did, and
            // nothing called that), so no gen5 run ever taught the book and every gen5 land gate placed on its family's p90.
            let terminal_read = match &run_result {
                Ok(o) if !o.cancelled => executor.terminal_resources(&exec_req.host, &exec_req.attempt_id),
                _ => None,
            };
            // A node run's CPU rides its terminal record (cost-v1, the run's `.cost`): the executor's output carries none, and
            // 12-10 to 12-14 every node run's meter sample read used.cores null for it.
            let mut run_result = run_result;
            if let (Ok(o), Some(usec)) = (run_result.as_mut(), terminal_read.as_ref().and_then(|r| r.cpu_usec)) {
                if o.cpu_s.is_none() { o.cpu_s = Some(usec as f64 / 1e6); }
            }
            executor.settled(&exec_req.attempt_id);
            if let Ok(mut q) = quarantined.lock() {
                match &run_result {
                    Ok(_) => { q.remove(&exec_req.host); }
                    Err(err) if err.code == ErrorCode::Unavailable && config.node_quarantine_ms > 0 => { q.insert(exec_req.host.clone(), now_ms().saturating_add(config.node_quarantine_ms)); }
                    Err(_) => {}
                }
            }
            let allow_disk_requeue = disk_full_requeue.load(Ordering::SeqCst);
            let disk_full_hit = match &run_result {
                Ok(o) if !o.cancelled && !o.overrun && o.exit_code != 0
                    && (allow_disk_requeue || Self::hot_disk_below_floor(terminal_read.as_ref(), &config).is_some()) =>
                {
                    disk_full_line(&read_log_tail(&o.log_path, 65_536))
                }
                _ => None,
            };

            let mut meter_sample = None;
            // The run as fabd's resource meter file keeps it (resource_meter, gen3 Book.learn), written before
            // releasing the store lock so a caller observing the terminal job sees it and can tear down `data_dir`.
            let mut meter_run: Option<(PathBuf, crate::resource_meter::MeterRun)> = None;
            if let Ok(mut guard) = store.lock() {
                let ts = now_ms();
                let meter_path = crate::resource_meter::path_of(&config.data_dir, guard.snapshot().settings.get(crate::resource_meter::METER_FILE)
                    .or_else(|| config.extra.get(crate::resource_meter::METER_FILE)));
                match run_result {
                    Ok(output) => {
                        if let Some(r) = terminal_read.as_ref() {
                            if let Some(att) = guard.snapshot_mut().attempts.get_mut(&exec_req.attempt_id) {
                                att.extra.entry("terminal_resources".to_owned()).or_insert_with(|| json!(r));
                            }
                        }
                        let requeued = (output.cancelled && Self::try_yield_requeue(guard.snapshot_mut(), &exec_req, &output, &config, ts))
                            || (allow_disk_requeue && disk_full_hit.as_deref().is_some_and(|line| {
                            Self::try_disk_full_requeue(guard.snapshot_mut(), &exec_req, &output, line, executor.as_ref(), &config, ts)
                        })) || (output.overrun && !output.cancelled
                            && Self::try_overrun_requeue(guard.snapshot_mut(), &exec_req, &output, executor.as_ref(), &config, ts));
                        if !requeued {
                            let existing_reason = guard.snapshot().jobs.get(&exec_req.job_id)
                                .and_then(|j| j.extra.get("reason"))
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let is_silent = existing_reason.as_deref()
                                .is_some_and(|r| r.starts_with(crate::SILENT_REASON_PREFIX));
                            let final_state = if output.cancelled {
                                if is_silent { JobState::Failed } else { JobState::Cancelled }
                            } else if output.overrun { JobState::Failed } else if output.exit_code == 0 { JobState::Succeeded } else { JobState::Failed };
                            let (mut started_ms, mut terminal) = (None, None);
                            let mut resolved_failure_class: Option<FailureClass> = None;
                            if let Some(att) = guard.snapshot_mut().attempts.get_mut(&exec_req.attempt_id) {
                                terminal = att.extra.get("terminal_resources").and_then(|r| serde_json::from_value::<TerminalResources>(r.clone()).ok());
                                let is_disk_full_infra = final_state == JobState::Failed
                                    && !output.cancelled
                                    && !output.overrun
                                    && disk_full_hit.is_some()
                                    && Self::hot_disk_below_floor(terminal.as_ref(), &config).is_some();
                                resolved_failure_class = (final_state == JobState::Failed).then(|| {
                                    if (output.cancelled && is_silent) || (output.overrun && !output.cancelled) || is_disk_full_infra {
                                        FailureClass::Infra
                                    } else {
                                        classify_failure(Some(output.exit_code), existing_reason.as_deref())
                                    }
                                });
                                started_ms = Some(att.started_ms); att.state = final_state; att.exit_code = Some(output.exit_code);
                                att.log_path = Some(output.log_path.clone()); att.finished_ms = Some(ts);
                                if let Some(cpu) = output.cpu_s { att.extra.insert("cpu_s".to_owned(), json!(cpu)); }
                                if output.overrun { att.reason = Some(OVERRUN_REASON.to_owned()); }
                                match resolved_failure_class {
                                    Some(fc) => { att.extra.insert(FAILURE_CLASS_KEY.to_owned(), json!(fc.as_str())); }
                                    None => { att.extra.remove(FAILURE_CLASS_KEY); }
                                }
                            }
                            if resolved_failure_class.is_none() && final_state == JobState::Failed {
                                let is_disk_full_infra = !output.cancelled
                                    && !output.overrun
                                    && disk_full_hit.is_some()
                                    && Self::hot_disk_below_floor(terminal.as_ref().or(terminal_read.as_ref()), &config).is_some();
                                resolved_failure_class = Some(if (output.cancelled && is_silent) || (output.overrun && !output.cancelled) || is_disk_full_infra {
                                    FailureClass::Infra
                                } else {
                                    classify_failure(Some(output.exit_code), existing_reason.as_deref())
                                });
                            }
                            let (mut wall_meta, mut unmetered_run) = (None, false);
                            if let Some(job) = guard.snapshot_mut().jobs.get_mut(&exec_req.job_id) {
                                let why = if output.cancelled { "cancelled".to_owned() } else if output.overrun { OVERRUN_REASON.to_owned() } else { format!("exit {}", output.exit_code) };
                                Self::record_attempt_end(job, &exec_req.attempt_id, &exec_req.host, &why, Some(output.exit_code), ts, Self::attempt_history_max(&config));
                                wall_meta = Some((job.project.clone(), job.repo.clone(), job.extra.get(KIND_ID_KEY).and_then(Value::as_str).map(str::to_owned), job.expected_wall_ms,
                                    Self::kind_key(job).family, if job.allocated_cores > 0 { job.allocated_cores } else { exec_req.cores }));
                                if job.current_attempt_id.as_deref() == Some(&exec_req.attempt_id) {
                                    job.state = final_state; job.exit_code = Some(output.exit_code); job.finished_ms = Some(ts);
                                    job.set_failure_class(resolved_failure_class);
                                    match output.cpu_s { Some(cpu) => job.extra.insert("cpu_s".to_owned(), json!(cpu)), None => job.extra.remove("cpu_s") };
                                    if let Some(r) = terminal.as_ref() { job.extra.insert("terminal_resources".to_owned(), json!(r)); }
                                    if !output.cancelled {
                                        meter_sample = Self::book_sample(&config, job);
                                        let tr = terminal.as_ref().or(terminal_read.as_ref());
                                        unmetered_run = tr.is_some_and(|r| r.unmetered);
                                        meter_run = meter_path.clone().zip(started_ms.and_then(|s| crate::resource_meter::MeterRun::of(
                                            job, &Self::kind_key(job), &exec_req.host, s, ts, if job.allocated_cores > 0 { job.allocated_cores } else { exec_req.cores },
                                            output.cpu_s, tr.and_then(|r| r.memory_bytes), tr.and_then(|r| r.scratch_bytes),
                                            tr.and_then(|r| r.scratch_target).map(|t| t.as_str().to_owned()), tr.is_some_and(|r| r.unmetered),
                                        )));
                                    }
                                    if output.overrun && !output.cancelled {
                                        // The wall's verdict (try_overrun_requeue moved it no further): FAILED, holding no
                                        // cores, as a stop (cancel_job) leaves a job. Never UNKNOWN: nothing of it runs.
                                        let wall_s = Some(job.timeout_secs).filter(|&t| t > 0).or(exec_req.timeout_secs).unwrap_or(config.default_job_timeout_secs);
                                        job.extra.insert("reason".to_owned(), json!(Self::wall_exceeded_reason(job, &exec_req.host, wall_s, config.max_job_attempts)));
                                        job.allocated_cores = 0;
                                    }
                                    job.log_path = Some(output.log_path);
                                    if !output.reserved_cpus.is_empty() { job.reserved_cpus = output.reserved_cpus; }
                                    job.updated_ms = ts; job.revision = job.revision.saturating_add(1);
                                }
                            }
                            if !output.cancelled {
                                if let (Some(start_ts), Some((project, repo, kind, expected_ms, family, cores))) = (started_ms, wall_meta) {
                                    let actual_ms = ts.saturating_sub(start_ts).max(1);
                                    // Its CPU over its wall, as the resource meter reads it (resource_meter::MeterRun::of): what a
                                    // kind's learned width is read from (learned_width); an unmetered run's use is no evidence.
                                    let used_cores = output.cpu_s.filter(|c| c.is_finite() && *c >= 0.0 && !unmetered_run).map(|c| c / (actual_ms as f64 / 1000.0));
                                    let sample = WallSample { host: exec_req.host.clone(), project, repo, kind, actual_ms, expected_ms,
                                        finished_ms: ts, family, cores: Some(cores).filter(|&c| c > 0), used_cores };
                                    Self::record_wall_sample(guard.snapshot_mut(), sample, config.wall_ratio_max_samples, &crate::measured_speed::SpeedPolicy::of(&config));
                                }
                            }
                        }
                    }
                    Err(err) => Self::fail_attempt(guard.snapshot_mut(), &exec_req, err.message, ts, Self::attempt_history_max(&config)),
                }
                Self::advance_bookings(
                    guard.snapshot_mut(),
                    ts,
                    &config,
                );
                // Fold learned meter sample, write the resource meter file, and release live claims before
                // dropping `store` so any caller observing the terminal job via `job.wait` / `job.get` immediately
                // sees the updated book and meter file and no background write races with `data_dir` teardown.
                if let Some((key, sample, terminal)) = meter_sample.take() {
                    if let Ok(mut book) = scratch_book.lock() {
                        if terminal { book.learn_terminal(key, sample); } else { book.learn(key, sample); }
                    }
                }
                if let Some((path, run)) = meter_run.take() {
                    let policy = &config.book_policy;
                    if let Err(err) = crate::resource_meter::learn(&path, &run, policy.meter_runs.max(policy.learned_claim_runs), policy.meter_max_rows, config.state_file_mode) {
                        eprintln!("fabd: resource meter: cannot write {}: {err}", path.display());
                    }
                }
                if let Ok(mut c) = memory_claims.lock() { c.unplace(&exec_req.job_id); }
                if let Ok(mut g) = grant_states.lock() { g.remove(&exec_req.job_id); }
                if let Ok(mut s) = cpu_samples.lock() { s.remove(&exec_req.job_id); }
                if let Ok(mut q) = job_quiet.lock() { q.remove(&exec_req.attempt_id); }
                let _ = guard.commit();
                drop(in_flight);
            }
            dispatch.ring();
            watchdog.ring();
        });

        if let Err(err) = submit_res {
            if adopt { eprintln!("fabd: restart: adoption failed: {} attempt {} on {} (worker unavailable)", fail_req.job_id, fail_req.attempt_id, fail_req.host); }
            if let Ok(mut guard) = self.store.lock() {
                Self::fail_attempt(guard.snapshot_mut(), &fail_req, err.to_string(), now_ms(), Self::attempt_history_max(&self.config));
                let _ = guard.commit();
            }
            self.unplace_job_claims(&fail_req.job_id);
        }
    }

    fn persisted_stop_target(&self, snap: &StoreSnapshot, job: &JobRecord) -> Option<PersistedStopTarget> {
        let host = job.assigned_host.as_deref().filter(|h| !h.is_empty() && *h != crate::sqlite_store::UNPLACED_NODE)?;
        fn push_key(keys: &mut Vec<String>, k: &str) {
            if !k.is_empty() && !keys.iter().any(|e| e == k) { keys.push(k.to_owned()); }
        }
        let mut keys = Vec::new();
        if let Some(att) = job.current_attempt_id.as_deref() { push_key(&mut keys, att); }
        if let Some(ek) = job.extra.get("gen3_effect_key").and_then(Value::as_str) { push_key(&mut keys, ek); }
        let dom = if !self.config.domain_id.is_empty() { self.config.domain_id.as_str() } else { snap.domain_id.as_str() };
        if job.current_attempt_id.is_none() && keys.is_empty() && job.extra.contains_key("gen3_op_id") && !dom.is_empty() {
            push_key(&mut keys, &crate::sqlite_store::gen3_effect_key_for(dom, &job.job_id));
        }
        if keys.is_empty() { return None; }
        let executor_hint = job.extra.get("executor").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
            .or_else(|| if job.current_attempt_id.is_none() { snap.nodes.get(host).and_then(|n| n.executor.clone()).filter(|s| !s.is_empty()) } else { None });
        Some((host.to_owned(), keys, executor_hint))
    }

    fn stop_superseded_persisted(&self, items: Vec<(String, String, Vec<String>, Option<String>)>) {
        let finalized: Vec<String> = items.into_iter()
            .filter(|(_, h, keys, ex)| keys.iter().all(|k| self.executor.cancel_persisted_attempt(h, k, ex.as_deref()).is_ok()))
            .map(|(id, _, _, _)| id).collect();
        if finalized.is_empty() { return; }
        if let Ok(mut guard) = self.lock_store() {
            let ts = now_ms();
            for old_id in &finalized {
                if let Some(job) = guard.snapshot_mut().jobs.get_mut(old_id).filter(|j| j.state == JobState::CancelRequested) {
                    (job.state, job.finished_ms, job.assigned_host, job.allocated_cores, job.updated_ms) = (JobState::Cancelled, Some(ts), None, 0, ts);
                    job.revision = job.revision.saturating_add(1);
                }
            }
            Self::advance_bookings(guard.snapshot_mut(), ts, &self.config);
            let _ = guard.commit();
        }
        for old_id in &finalized { self.unplace_job_claims(old_id); }
    }

    /// Cancel a live job (kills active attempt if running).
    pub fn cancel_job(&self, job_id: &str) -> Result<JobRecord, FabError> {
        self.cancel_job_with_reason(job_id, None)
    }

    fn cancel_job_with_reason(&self, job_id: &str, reason: Option<String>) -> Result<JobRecord, FabError> {
        self.cancel_job_recording(job_id, |_| (reason, None))
    }

    /// Judge and name the stop under the launch lock: an accepted job can start between RPC authorization and here.
    pub(crate) fn cancel_job_recording(&self, job_id: &str,
        asked: impl FnOnce(&JobRecord) -> (Option<String>, Option<Value>),
    ) -> Result<JobRecord, FabError> {
        let (in_proc_att, persisted_target) = {
            let mut guard = self.lock_store()?;
            let (reason, cancel);
            let persisted_target = {
                let snap = guard.snapshot();
                let job = snap
                    .jobs
                    .get(job_id)
                    .ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
                if job.state.is_terminal() {
                    return Ok(job.clone());
                }
                (reason, cancel) = asked(job);
                let unlaunched_gen5 = job.current_attempt_id.is_some() && job.state == JobState::Dispatched;
                if !unlaunched_gen5
                    && matches!(job.state, JobState::Dispatched | JobState::Running | JobState::CancelRequested | JobState::Unknown)
                {
                    self.persisted_stop_target(snap, job)
                } else {
                    None
                }
            };
            let job = guard
                .snapshot_mut()
                .jobs
                .get_mut(job_id)
                .ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
            let ts = now_ms();
            // A job DISPATCHED has registered no launch (`register_launch`): the cancel wins the window under this same
            // lock, the attempt finds no launch to make, and there is nothing to kill. A launched one is killed.
            let att = job.current_attempt_id.clone().filter(|_| job.state != JobState::Dispatched);
            let unlaunched = job.current_attempt_id.clone().filter(|_| job.state == JobState::Dispatched);
            let needs_stop = att.is_some() || persisted_target.is_some();
            if needs_stop {
                job.state = JobState::CancelRequested;
            } else {
                job.state = JobState::Cancelled;
                job.set_failure_class(None);
                job.finished_ms = Some(ts);
            }
            if let Some(ref why) = reason {
                job.extra.insert("reason".to_owned(), json!(why));
            }
            if let Some(mut cancel) = cancel {
                // The snapshot store keeps this receipt. SQLite supplies its canonical bytes in the same commit.
                cancel["receipt"] = json!(json!({"verb": "job.cancel", "key": cancel["key"], "outcome": job.state,
                    "detail": cancel["detail"]}).to_string());
                job.extra.insert("cancel_request".to_owned(), cancel);
            }
            job.updated_ms = ts;
            job.revision = job.revision.saturating_add(1);
            if let Some(a) = unlaunched.and_then(|id| guard.snapshot_mut().attempts.get_mut(&id)) {
                a.state = JobState::Cancelled;
                a.reason = Some(reason.clone().unwrap_or_else(|| "cancelled before launch".to_owned()));
                a.finished_ms = Some(ts);
            } else if let (Some(ref why), Some(ref att_id)) = (&reason, &att) {
                if let Some(a) = guard.snapshot_mut().attempts.get_mut(att_id) {
                    a.reason = Some(why.clone());
                }
            }
            if !needs_stop {
                Self::advance_bookings(guard.snapshot_mut(), ts, &self.config);
            }
            guard.commit()?;
            (att, persisted_target)
        };

        if in_proc_att.is_some() || persisted_target.is_some() {
            let killed = match in_proc_att {
                Some(ref att_id) => self.executor.cancel_attempt(att_id)?,
                None => false,
            };
            if !killed {
                if let Some((ref host, ref keys, ref exec_hint)) = persisted_target {
                    for key in keys {
                        self.executor.cancel_persisted_attempt(host, key, exec_hint.as_deref())?;
                    }
                }
                let mut guard = self.lock_store()?;
                let ts = now_ms();
                if let Some(job) = guard.snapshot_mut().jobs.get_mut(job_id) {
                    if job.state == JobState::CancelRequested {
                        let is_silent = job.extra.get("reason").and_then(Value::as_str).is_some_and(|r| r.starts_with(crate::SILENT_REASON_PREFIX));
                        job.state = if is_silent { JobState::Failed } else { JobState::Cancelled };
                        job.set_failure_class(is_silent.then_some(FailureClass::Infra));
                        job.finished_ms = Some(ts);
                        job.assigned_host = None;
                        job.allocated_cores = 0;
                        job.updated_ms = ts;
                        job.revision = job.revision.saturating_add(1);
                    }
                }
                Self::advance_bookings(guard.snapshot_mut(), ts, &self.config);
                guard.commit()?;
            }
        }
        self.unplace_job_claims(job_id);

        let guard = self.lock_store()?;
        guard
            .snapshot()
            .jobs
            .get(job_id)
            .cloned()
            .ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))
    }

    /// A seat's resize pins the grant (gen3 _resize_row `grant_by`); a wall-only raise must not pin it.
    pub fn resize_job(&self, job_id: &str, requested_cores: u32, by: &str) -> Result<JobRecord, FabError> {
        self.resize_limits(job_id, Some(requested_cores), None, by).map(|(job, _)| job)
    }

    pub(crate) fn resize_limits(&self, job_id: &str, cores: Option<u32>, wall: Option<u64>, by: &str) -> Result<(JobRecord, Option<String>), FabError> {
        self.regrant_job(job_id, cores, wall, false, Some(by))
    }

    /// Gen3 Engine.raise_wall, staged on a copy: a refused regrant must not publish the wall either.
    /// Keep the first placement as the origin, even on a retry back in the queue (wave 2 E).
    fn raise_wall(&self, snap: &StoreSnapshot, job: &mut JobRecord, wall: u64) -> Result<(u64, String), FabError> {
        if !matches!(job.state, JobState::Accepted | JobState::Dispatched | JobState::Running) {
            return Err(FabError::new(ErrorCode::NotLive, format!("NOT_LIVE: {} is {:?}", job.job_id, job.state)));
        }
        let held = job.extra.get(WALL_KEY).and_then(Value::as_u64).or_else(|| declared_wall_ms(&job.extra))
            .filter(|&n| n > 0 && n < crate::sqlite_store::GEN3_NO_WALL_MS as u64)
            .ok_or_else(|| FabError::new(ErrorCode::WallRefused, "NO_WALL: no wall to raise"))?;
        if job.extra.get("gate").and_then(|g| g.get("execution_ms")).is_some_and(|v| !v.is_null()) {
            return Err(FabError::new(ErrorCode::WallRefused, "GATE_BUDGET: execution budget fixed at submit"));
        }
        if job.command.first().is_some_and(|s| s == "fab-step-plan") {
            return Err(FabError::new(ErrorCode::WallRefused, "STEP_PLAN: wall fixed at launch"));
        }
        let max_min = self.config.extra.get("job.wall_extend_max_min").and_then(Value::as_u64).unwrap_or(2880);
        if wall > max_min.saturating_mul(60_000) || wall >= crate::sqlite_store::GEN3_NO_WALL_MS as u64 {
            return Err(FabError::new(ErrorCode::WallRefused, format!("OVER_MAX: job.wall_extend_max_min is {max_min}")));
        }
        if wall < held {
            return Err(FabError::new(ErrorCode::WallRefused, format!("LOWER: {} holds a {held} ms wall", job.job_id)));
        }
        let start = job.extra.get(WALL_BY_KEY).and_then(Value::as_u64).map(|by| by.saturating_sub(held))
            .or_else(|| job.current_attempt_id.as_ref().and_then(|id| snap.attempts.get(id)).map(|a| a.started_ms));
        if start.is_some_and(|s| s.saturating_add(wall) <= now_ms()) {
            return Err(FabError::new(ErrorCode::WallRefused, "PASSED: the job has already run that long"));
        }
        if wall == held {
            return Ok((held, format!("UNCHANGED: {} already holds a {wall} ms wall", job.job_id)));
        }
        if let Some(start) = start { job.extra.insert(WALL_BY_KEY.to_owned(), json!(start.saturating_add(wall))); }
        job.extra.insert(WALL_KEY.to_owned(), json!(wall));
        job.extra.insert("wall_ms".to_owned(), json!(wall));
        let res = job.extra.entry("resources".to_owned()).or_insert_with(|| json!({}));
        if let Some(res) = res.as_object_mut() {
            let asked = res.get("wall_ms").and_then(Value::as_u64).unwrap_or(held);
            res.entry("wall_ms_asked").or_insert(json!(asked));
            res.insert("wall_ms".to_owned(), json!(wall));
        }
        job.timeout_secs = wall.div_ceil(1000);
        job.deadline_ms = Some(start.unwrap_or(job.queued_ms).saturating_add(wall));
        Ok((held, format!("WALL_RAISED {held} -> {wall} ms from its start: {}", job.job_id)))
    }

    /// Take a running job's own door ask (`Executor::door_ask`) through the regrant `fab job resize` takes, and hand the
    /// answer back to the job (`Executor::answer_door`): gen3 nodejob.resize_door's line, `RESIZED was -> n cores`,
    /// `RELEASED ...` or the refusal.
    fn answer_door_ask(&self, job_id: &str, attempt_id: &str, ask: &DoorAsk) {
        let was = self.lock_store().ok().and_then(|g| g.snapshot().jobs.get(job_id).map(|j| j.allocated_cores));
        let line = match self.regrant_job(job_id, Some(ask.cores), None, ask.release, None) {
            Ok((j, _)) => format!("{} {} -> {} cores", if ask.release { "RELEASED" } else { "RESIZED" }, was.unwrap_or(j.allocated_cores), j.allocated_cores),
            Err(e) => format!("REFUSED {}", e.message),
        };
        eprintln!("fabd: {job_id} asked its resize door for {}{} cores: {line}", if ask.release { "release " } else { "" }, ask.cores);
        self.executor.answer_door(attempt_id, ask, &line);
    }

    /// The one regrant of a live job (`resize_job`, `answer_door_ask`). `release` also lowers the attempt's ceiling
    /// (`placed_cores`) to the grant it takes, as gen3's `release N` did (nodejob.regrant, `.release`).
    fn regrant_job(&self, job_id: &str, cores: Option<u32>, wall: Option<u64>, release: bool, by: Option<&str>) -> Result<(JobRecord, Option<String>), FabError> {
        let mut guard = self.lock_store()?;
        let mut job = guard.snapshot().jobs.get(job_id).cloned()
            .ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
        // Judge the wall before any executor or grant change, under the same lock as the one commit.
        let mut wall_said = None;
        let mut raised = None;
        if let Some(ms) = wall {
            let (was, said) = self.raise_wall(guard.snapshot(), &mut job, ms)?;
            wall_said = Some(said);
            if ms != was { raised = Some((was, ms)); }
        }
        if let Some(n) = cores {
            self.move_grant(guard.as_mut(), &mut job, n, release)?;
        } else if raised.is_none() {
            return Ok((job, wall_said));
        }
        let ts = now_ms();
        if let Some((was, ms)) = raised {
            // The SQLite writer appends this detail to the submit operation in the wall's transaction.
            job.extra.insert("wall_raise".to_owned(), json!({"job_id": job_id, "was_ms": was, "wall_ms": ms, "by": by}));
        }
        job.updated_ms = ts;
        job.revision = job.revision.saturating_add(1);
        guard.snapshot_mut().jobs.insert(job_id.to_owned(), job.clone());
        guard.commit()?;
        if cores.is_none() { return Ok((job, wall_said)); }
        if let Ok(mut states) = self.grant_states.lock() {
            if let Some(st) = states.get_mut(job_id) {
                let moment_s = ts as f64 / 1000.0;
                let applied = job.allocated_cores;
                if release { grant_release::release_claim(st, applied, moment_s); } else { grant_release::move_claim(st, applied, moment_s); }
                if let Some(by) = by { st.grant_by = Some(by.to_owned()); }
            }
        }
        Ok((job, wall_said))
    }

    fn move_grant(&self, guard: &mut dyn FabStore, job: &mut JobRecord, requested_cores: u32, release: bool) -> Result<(), FabError> {
        let job_id = &job.job_id;
        if !job.state.is_live() {
            return Err(FabError::conflict(format!(
                "cannot resize terminal job '{job_id}' in state {:?}",
                job.state
            )));
        }
        // Gen3 node_grant uses the placed grant for a running attempt, not the submitted ask.
        // Older attempt records lack that immutable ceiling; do not infer extra cores from the ask.
        // A seat's own resize stays within that, or within what the grant round grew it to past it (asks are ceilings):
        // only the round, which reads the node's queue and claim room, widens a grant past its placement.
        let ceiling = if let Some(id) = &job.current_attempt_id {
            // A running job always has its attempt record: a restart writes back one it re-adopts without one
            // (recover_orphans, RESTART_REGAINED_REASON).
            let attempt = guard.snapshot().attempts.get(id)
                .filter(|a| a.job_id == job.job_id)
                .ok_or_else(|| FabError::conflict("current attempt record is missing"))?;
            Self::extract_u64_extra(&attempt.extra, "placed_cores", "placed_cores")
                .and_then(|n| u32::try_from(n).ok()).filter(|&n| n > 0)
                .unwrap_or(attempt.cores).max(if release { 0 } else { job.allocated_cores }).min(job.max_cores)
        } else {
            job.max_cores
        };
        if requested_cores < 1 || requested_cores > ceiling {
            return Err(FabError::bad_request(format!(
                "requested cores {requested_cores} outside 1..={ceiling}: the grant cannot exceed its placement (or ask before placement)"
            )));
        }

        if let Some(host) = &job.assigned_host {
            if let Some(node) = guard.snapshot().nodes.get(host) {
                if requested_cores > job.allocated_cores {
                    let bar = self.stall_bar(guard.snapshot());
                    let mut ps = Vec::new();
                    if let Some(p) = node.io_pressure_full_pct.filter(|p| p.is_finite() && *p > bar) { ps.push(format!("I/O pressure {}", format_stall_pct(p))); }
                    if let Some(p) = node.memory_pressure_full_pct.filter(|p| p.is_finite() && *p > bar) { ps.push(format!("memory pressure {}", format_stall_pct(p))); }
                    if !ps.is_empty() { return Err(FabError::conflict(format!("{} is past placement.admit_io_pressure_max_pct {bar}", ps.join(" and ")))); }
                    let max_allowed = self.grow_room(guard, job).unwrap_or(0);
                    if requested_cores > max_allowed {
                        return Err(FabError::conflict(format!(
                            "node '{host}' only has {max_allowed} cores available for resize (requested {requested_cores})"
                        )));
                    }
                }
            }
        }

        let applied = if let Some(att_id) = &job.current_attempt_id {
            self.executor.resize_attempt(att_id, requested_cores)?
        } else {
            requested_cores
        };

        let phys_ram = job.assigned_host.as_deref().and_then(|h| guard.snapshot().nodes.get(h)).map(|n| n.memory_total_bytes).unwrap_or(0);
        let refreshed_props = self.build_memory_props(&job.extra, phys_ram);
        let gate_min = self.gate_minimum(guard.snapshot());
        Self::apply_grant_resize(job, applied, None, gate_min);
        job.extra.insert("memory_props".to_owned(), json!(refreshed_props));
        if let Some(att_id) = &job.current_attempt_id {
            if let Some(a) = guard.snapshot_mut().attempts.get_mut(att_id) {
                // Preserve the conservative ceiling on pre-upgrade attempts before replacing their current grant.
                if !a.extra.get("placed_cores").and_then(Value::as_u64).is_some_and(|n| n > 0 && n <= u32::MAX as u64) {
                    a.extra.insert("placed_cores".to_owned(), json!(ceiling));
                }
                if release { a.extra.insert("placed_cores".to_owned(), json!(applied)); }
                a.cores = applied;
            }
        }
        Ok(())
    }

    /// gen3's job.wait (fabd/server.py op_job_wait, b0f0e5a8): a CHANGE wait. It returns the job as soon as its state is
    /// terminal, its revision differs from `seen` (the revision the caller last saw; `None`, a first call, never matches,
    /// so it answers at once), service drain begins, or `timeout_ms` elapses. A follower loops, passing back the revision
    /// it was handed, so it sees every state the job passes through; one call is never a wait for the end.
    pub fn wait_job(&self, job_id: &str, seen: Option<u64>, timeout_ms: u64) -> Result<JobRecord, FabError> {
        if let Ok(mut map) = self.followers.lock() {
            let entry = map.entry(job_id.to_owned()).or_insert((0, None));
            entry.0 = entry.0.saturating_add(1);
        }
        let mut follower = FollowerGuard { followers: &self.followers, job_id: job_id.to_owned(), terminal: false };
        let deadline = Instant::now() + fleetd_infra::time::safe_duration_secs(timeout_ms as f64 / 1000.0);
        let poll = Duration::from_millis(self.config.job_wait_poll_ms.max(1));
        loop {
            let job = {
                let guard = self.lock_store()?;
                guard
                    .snapshot()
                    .jobs
                    .get(job_id)
                    .cloned()
                    .ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?
            };
            let draining = self.wait_wake.0.lock().map(|g| *g).unwrap_or(true);
            if job.state.is_terminal() || seen != Some(job.revision) || draining || Instant::now() >= deadline {
                follower.terminal = job.state.is_terminal();
                return Ok(job);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                follower.terminal = job.state.is_terminal();
                return Ok(job);
            }
            if let Ok(guard) = self.wait_wake.0.lock() {
                if *guard {
                    follower.terminal = job.state.is_terminal();
                    return Ok(job);
                }
                let _ = self.wait_wake.1.wait_timeout(guard, left.min(poll));
            }
        }
    }

    fn job_class(&self, job: &JobRecord) -> &'static str {
        self.job_class_of(job.land_priority, &job.extra)
    }

    /// Work `fab.land_reserve` (cores and `fab.land_disk_reserve_gb`) keeps room for: a reserve priority (`is_reserve_job`)
    /// or a land class (`land_work`: `job_class_of` not bulk, gen3 policy.reserve_classes). The reserve's owner
    /// (crate::reserves): it takes the reserve, and no other work borrows it while such work waits short of cores
    /// (12-11 14:33Z: a node kept for push-proof pre-gate job_b8dac13f while its capacity check refused that pre-gate the
    /// node's 12 reserved cores, "land_reserve", and 11 ordinary jobs waited on both).
    fn takes_land_reserve(&self, land_priority: bool, priority: &str, land_work: bool) -> bool {
        land_work || is_reserve_job(land_priority, priority, &self.config.reserve_priorities)
    }

    /// `takes_land_reserve` of a recorded job.
    fn job_takes_land_reserve(&self, job: &JobRecord) -> bool { Self::land_reserve_job(&self.config, job) }

    /// `job_takes_land_reserve` where no engine is at hand: what a scratch book sample says of its job, at boot and at a
    /// run's end (ScratchBook::land_need).
    fn land_reserve_job(config: &FabConfig, job: &JobRecord) -> bool {
        Self::class_under(config, job.land_priority, &job.extra) != "bulk" || is_reserve_job(job.land_priority, &job.priority, &config.reserve_priorities)
    }

    /// The class a job's record names (gen3 policy.reserve_classes and the bulk rest): `land`, `gate-authority`,
    /// `keeper`, `push-proof` (the land work `fab.land_reserve` keeps cores for) or `bulk`.
    fn job_class_of(&self, land_priority: bool, extra: &BTreeMap<String, Value>) -> &'static str { Self::class_under(&self.config, land_priority, extra) }

    fn class_under(config: &FabConfig, land_priority: bool, extra: &BTreeMap<String, Value>) -> &'static str {
        if land_priority || extra.get("kind").and_then(Value::as_str) == Some("LAND") { return "land"; }
        if extra.get("gate").and_then(|g| g.get("class")).and_then(Value::as_str) == Some("land-authority") { return "gate-authority"; }
        let op_key = extra.get("idempotency_key").and_then(Value::as_str);
        if op_key.is_some_and(|k| k.starts_with(KEEPER_KEY_PREFIX)) { return "keeper"; }
        let prefix = config.push_proof_key_prefix.as_str();
        if !prefix.is_empty() && op_key.is_some_and(|k| k.starts_with(prefix)) { return "push-proof"; }
        "bulk"
    }

    fn client_lost_reason(&self, job: &JobRecord, now: u64, grace: u64, keep_kinds: &[String]) -> Option<String> {
        if grace == 0 || !job.state.is_live() || job.extra.get("custody").and_then(Value::as_str) != Some("attached") {
            return None;
        }
        let (active, last) = self.followers.lock().ok()
            .and_then(|m| m.get(&job.job_id).copied())
            .unwrap_or((0, None));
        if active > 0 { return None; }
        let since = last.unwrap_or(0).max(self.started_at_ms).max(job.created_ms);
        let gone_s = now.saturating_sub(since) / 1000;
        if gone_s < grace { return None; }
        let cls = self.job_class(job);
        if keep_kinds.iter().any(|k| k == cls) { return None; }
        Some(format!("CLIENT_LOST: client lost for {gone_s}s (client.lost_grace_s {grace}); kind {cls} not in client.keep_kinds"))
    }

    /// Reap attached live jobs whose follower has been absent for `client.lost_grace_s`
    /// and whose class is not protected by `client.keep_kinds` (gen3 `fabd/engine.py:_client_lost`).
    pub fn reap_client_lost(&self) -> Result<Vec<String>, FabError> {
        let grace = self.config.effective_client_lost_grace_s();
        if grace == 0 { return Ok(Vec::new()); }
        let now = now_ms();
        if let Ok(mut map) = self.followers.lock() {
            let cutoff = now.saturating_sub(grace.saturating_mul(1000));
            map.retain(|_, (active, last)| *active > 0 || last.is_some_and(|t| t >= cutoff));
        }
        let keep_kinds = self.config.effective_client_keep_kinds();
        let victims: Vec<(String, String)> = {
            let guard = self.lock_store()?;
            guard.snapshot().jobs.values()
                .filter_map(|j| self.client_lost_reason(j, now, grace, &keep_kinds).map(|r| (j.job_id.clone(), r)))
                .collect()
        };
        let mut reaped = Vec::with_capacity(victims.len());
        for (job_id, reason) in victims {
            if self.cancel_job_with_reason(&job_id, Some(reason)).is_ok() {
                reaped.push(job_id);
            }
        }
        Ok(reaped)
    }

    /// Shared requeue transition helper: stamps fresh `queued_ms`, `deadline_ms`, `requeue_count`,
    /// and `revision` for displaced and reconciled jobs alike.
    fn requeue_job_record(
        job: &mut JobRecord,
        ts: u64,
        default_timeout_secs: u64,
        displaced_by: Option<String>,
    ) {
        let t_secs = if job.timeout_secs > 0 {
            job.timeout_secs
        } else {
            default_timeout_secs
        };
        job.state = JobState::Accepted;
        job.assigned_host = None;
        job.allocated_cores = 0;
        job.displaced_by = displaced_by;
        job.queued_ms = ts;
        job.deadline_ms = Some(ts.saturating_add(t_secs.saturating_mul(1000)));
        job.requeue_count = job.requeue_count.saturating_add(1);
        job.revision = job.revision.saturating_add(1);
        job.updated_ms = ts;
        // The attempt that ended is not the run the book learns from (book_sample): the next one's reading replaces it.
        job.extra.remove("terminal_resources");
        job.set_failure_class(None);
    }

    /// What a restart left behind (read-after 85c32c8b P1-2, 12-09), run once at open before the first dispatch round and
    /// before any request, when no attempt of this process exists: every DISPATCHED, RUNNING or CANCEL_REQUESTED job is
    /// an attempt of the last process, which no thread of this one will ever end, and no round or sweep judged it (a
    /// DISPATCHED job was never placed again; a RUNNING one gen3 placed had no attempt for the stuck sweep to read).
    ///
    /// - A job gen5 placed (it names a gen5 attempt): a RUNNING one whose node still runs its attempt (its lost lifeline
    ///   keeps it node.lifeline_adopt_grace_s, node_runner LIFELINE_SH) or holds its exit is RE-ADOPTED, as gen3 re-read
    ///   its node jobs at boot (fleet-rebuild fabd/engine.py:3530 `_watch_exits`, fabd/executors.py:6728 `lookup`): it stays
    ///   RUNNING on the same attempt and claim, and an attempt thread follows it to its end (`Executor::adopt_attempt`), so
    ///   a restart costs the job nothing. Otherwise its executors ended the attempt with the process that ran it (a local
    ///   one with fabd's own unit, a node one gone or stopped), so DISPATCHED (its command never started: `register_launch`
    ///   writes RUNNING before the spawn) goes back to the queue as the drain's withdraw sends it, RUNNING is requeued
    ///   (`job.restart_requeue`, default true; false reads it UNKNOWN for `job.reconcile`), and CANCEL_REQUESTED ends
    ///   CANCELLED. An attempt a restart ended never counts toward
    ///   max_job_attempts, so a job that rides through restarts is never left ACCEPTED past the cap.
    /// - A job gen3 placed (no gen5 attempt; the cutover refuses this unless --allow-active): gen3's node job may still run
    ///   and gen5 can neither see nor stop it, so it reads UNKNOWN on its node, its claim kept (gen3: uncertainty never
    ///   frees its place), for `job.reconcile` once that process is gone.
    pub fn recover_orphans(&self) -> Result<Value, FabError> {
        let plans: Vec<(String, Option<PersistedStopTarget>, Option<String>)> = {
            let guard = self.lock_store()?;
            let snap = guard.snapshot();
            // Unknown stays out: an Unknown job is already what this pass makes of an orphan, and gen3's boot pass
            // re-judges none either; job.reconcile answers it.
            snap.jobs.values()
                .filter(|j| matches!(j.state, JobState::Dispatched | JobState::Running | JobState::CancelRequested))
                .map(|j| {
                    let target = if j.current_attempt_id.is_some() && j.state == JobState::Dispatched {
                        None
                    } else {
                        self.persisted_stop_target(snap, j)
                    };
                    // A RUNNING job gen5 launched may still run on its node (its lifeline's adopt grace): re-adopted, not stopped.
                    let adoptable = j.current_attempt_id.clone().filter(|_| restart_may_adopt(j));
                    (j.job_id.clone(), target, adoptable)
                })
                .collect()
        };
        let mut stop_confirmed_map: BTreeMap<String, bool> = BTreeMap::new();
        let mut adopt: BTreeSet<String> = BTreeSet::new();
        let mut failed_probes = Vec::new();
        for (job_id, target, adoptable) in &plans {
            if let (Some((host, _, exec_hint)), Some(att)) = (target, adoptable) {
                if matches!(self.executor.probe_persisted_attempt(host, att, exec_hint.as_deref()), Ok(PersistedAttempt::Alive | PersistedAttempt::Exited(_))) {
                    adopt.insert(job_id.clone());
                    continue;
                }
                failed_probes.push(job_id.as_str());
            }
            if let Some((ref host, ref keys, ref exec_hint)) = target {
                let ok = keys.iter().all(|k| self.executor.cancel_persisted_attempt(host, k, exec_hint.as_deref()).is_ok());
                stop_confirmed_map.insert(job_id.clone(), ok);
            }
        }
        let mut guard = self.lock_store()?;
        let ts = now_ms();
        let (mut requeued, mut unknown, mut cancelled, mut freed) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut adopted: Vec<(ExecutionRequest, JobRecord, u32)> = Vec::new();
        for (job_id, _, _) in &plans {
            let snap = guard.snapshot_mut();
            let Some(job) = snap.jobs.get_mut(job_id) else { continue };
            if !matches!(job.state, JobState::Dispatched | JobState::Running | JobState::CancelRequested) { continue; }
            if adopt.contains(job_id) && job.state == JobState::Running {
                // Same job, attempt and fence: RUNNING still, its claim kept; the attempt thread follows it to its end.
                let (Some(att), Some(host)) = (job.current_attempt_id.clone(), job.assigned_host.clone()) else { continue };
                // gen3 kept every attempt in its store across a restart (engine.py:3530 _watch_exits re-read its node jobs
                // from their attempts rows): one the node still runs but this store has no record of gets its record back,
                // so resize, job.get and gen3's attempts row read it as they read any running attempt.
                if !snap.attempts.contains_key(&att) {
                    let job = job.clone();
                    let placed = job.min_cores.max(job.allocated_cores).min(job.max_cores);
                    let extra = self.attempt_extra(snap, &job, &host, &att, placed, None);
                    snap.attempts.insert(att.clone(), AttemptRecord {
                        attempt_id: att.clone(), job_id: job_id.clone(), attempt_num: job.attempt_seq().max(1), host: host.clone(),
                        cores: job.allocated_cores, state: JobState::Running, exit_code: None,
                        reason: Some(RESTART_REGAINED_REASON.to_owned()), log_path: None,
                        // Preserve the missing-record timeout fallback. Queue wait is not runtime;
                        // persist the first recovery time so later restarts do not reset this budget.
                        started_ms: ts, finished_ms: None, extra,
                    });
                }
                let attempt = snap.attempts.get(&att);
                let started = attempt.map_or(ts, |a| a.started_ms);
                let Some(job) = snap.jobs.get(job_id).cloned() else { continue };
                // A gate may have grown since placement. Only the starting grant is protected after restart.
                let placed = attempt.and_then(|a| a.extra.get("placed_cores")).and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok()).filter(|&n| n > 0).unwrap_or(job.allocated_cores);
                let mut req = self.execution_request(&job, att, host, job.allocated_cores, None, LinkBounds::default());
                // The attempt's own wall less what it has run, and never past what is left of a declared wall: wall_left_s
                // already counts from the first start, so it is not debited the run again (read-after 2b6d22e1).
                let timeout = if job.timeout_secs > 0 { job.timeout_secs } else { self.config.default_job_timeout_secs };
                let left = timeout.saturating_sub(ts.saturating_sub(started) / 1000).min(self.wall_left_s(&job, ts));
                req.timeout_secs = Some(left.max(1));
                adopted.push((req, job, placed));
                continue;
            }
            let attempt = job.current_attempt_id.clone();
            let ended_on = job.assigned_host.clone().unwrap_or_default();
            let stop_confirmed = stop_confirmed_map.get(job_id).copied().unwrap_or(true);
            let tries = job.attempt_count;
            let (attempt_state, why) = match (job.state, attempt.is_some(), stop_confirmed) {
                (JobState::CancelRequested, _, true) => {
                    (job.state, job.finished_ms, job.assigned_host, job.allocated_cores) = (JobState::Cancelled, Some(ts), None, 0);
                    // A restart confirms the stop; it is not the sender of an attributed cancel.
                    if !job.extra.contains_key("cancel_request") {
                        job.extra.insert("reason".to_owned(), json!(RESTART_CANCELLED_REASON));
                    }
                    cancelled.push(job_id.clone());
                    freed.push(job_id.clone());
                    (JobState::Cancelled, RESTART_CANCELLED_REASON)
                }
                (_, false, true) => {
                    (job.state, job.assigned_host, job.allocated_cores) = (JobState::Unknown, None, 0);
                    job.extra.insert("last_reason".to_owned(), json!(RESTART_GEN3_STOPPED_REASON));
                    unknown.push(job_id.clone());
                    freed.push(job_id.clone());
                    (JobState::Unknown, RESTART_GEN3_STOPPED_REASON)
                }
                (_, false, false) => {
                    job.state = JobState::Unknown;
                    job.extra.insert("last_reason".to_owned(), json!(RESTART_GEN3_ATTEMPT_REASON));
                    unknown.push(job_id.clone());
                    (JobState::Unknown, RESTART_GEN3_ATTEMPT_REASON)
                }
                (JobState::Running | JobState::CancelRequested, true, false) => {
                    job.state = JobState::Unknown;
                    job.extra.insert("last_reason".to_owned(), json!(RESTART_STOP_UNCONFIRMED_REASON));
                    unknown.push(job_id.clone());
                    (JobState::Unknown, RESTART_STOP_UNCONFIRMED_REASON)
                }
                (JobState::Dispatched, true, _) => {
                    job.state = JobState::Accepted;
                    (job.assigned_host, job.allocated_cores, job.current_attempt_id) = (None, 0, None);
                    job.attempt_count = job.attempt_count.saturating_sub(1);
                    if job.attempt_count == 0 && !Self::prior_attempt_ran(&snap.attempts, job, attempt.as_deref()) {
                        job.extra.remove(WALL_BY_KEY);
                    }
                    job.extra.insert("last_reason".to_owned(), json!(RESTART_WITHDRAWN_REASON));
                    requeued.push(job_id.clone());
                    freed.push(job_id.clone());
                    (JobState::Cancelled, RESTART_WITHDRAWN_REASON)
                }
                (_, true, true) if self.config.restart_requeue => {
                    Self::requeue_job_record(job, ts, self.config.default_job_timeout_secs, None);
                    job.current_attempt_id = None;
                    job.attempt_count = job.attempt_count.saturating_sub(1); // the restart's, not the job's: never toward max_job_attempts
                    job.extra.insert("last_reason".to_owned(), json!(RESTART_REQUEUED_REASON));
                    requeued.push(job_id.clone());
                    freed.push(job_id.clone());
                    (JobState::Unknown, RESTART_REQUEUED_REASON)
                }
                (_, true, true) => {
                    job.state = JobState::Unknown;
                    (job.assigned_host, job.allocated_cores) = (None, 0);
                    job.attempt_count = job.attempt_count.saturating_sub(1);
                    job.extra.insert("last_reason".to_owned(), json!(RESTART_UNKNOWN_REASON));
                    unknown.push(job_id.clone());
                    freed.push(job_id.clone());
                    (JobState::Unknown, RESTART_UNKNOWN_REASON)
                }
                _ => continue,
            };
            if let Some(a) = attempt.as_deref() { Self::record_attempt_end(job, a, &ended_on, why, None, ts, Self::attempt_history_max(&self.config)); }
            job.updated_ms = ts;
            job.revision = job.revision.saturating_add(1);
            let refunded = job.attempt_count < tries;
            if let Some(att) = attempt.as_ref().and_then(|a| snap.attempts.get_mut(a)).filter(|a| !a.state.is_terminal()) {
                (att.state, att.reason, att.finished_ms) = (attempt_state, Some(why.to_owned()), Some(ts));
            }
            if let Some(a) = attempt.as_deref().filter(|_| refunded) { Self::refund_attempt(&mut snap.attempts, a); }
        }
        let candidates: Vec<String> = adopted.iter().map(|(r, _, _)| r.job_id.clone()).collect();
        if !plans.is_empty() {
            guard.commit()?;
            eprintln!(
                "fabd: restart: {} job(s) of the last process: pending adoption {candidates:?}, probe did not confirm {failed_probes:?}, requeued {requeued:?}, unknown {unknown:?}, cancelled {cancelled:?} (job.restart_requeue {})",
                plans.len(), self.config.restart_requeue
            );
        }
        drop(guard);
        for job_id in freed { self.unplace_job_claims(&job_id); }
        for (req, job, placed) in adopted {
            self.record_placed_claims(&req.host, &job, job.allocated_cores, placed, ts);
            self.spawn_attempt(req, true);
        }
        Ok(json!({ "pending_adoption": candidates, "unconfirmed_probes": failed_probes, "requeued": requeued, "unknown": unknown, "cancelled": cancelled }))
    }

    /// Reconcile `Unknown` / overrun / displaced `Accepted` jobs by attempting re-placement (`job.reconcile`).
    pub fn reconcile_jobs(&self) -> Result<Value, FabError> {
        self.place_queued(true)
    }

    /// One dispatch round: place every queued job no node holds yet (ACCEPTED, unassigned, not displaced), as gen3's
    /// round does (fabd/engine.py:1939 `_dispatch_loop`). A job the placement refused at submit (a node measured busy,
    /// booked or full) waits in the queue for this, not for a manual `job.reconcile`. Unlike reconcile it is no
    /// requeue: the job keeps its queue clock and count.
    pub fn dispatch_queued(&self) -> Result<Value, FabError> {
        let placed = self.place_queued(false)?;
        if !self.is_draining() { self.start_booking_notices(); }
        Ok(placed)
    }

    /// Whether a submit not yet recorded is land work (`job_class_of` over the fields its record would keep).
    fn preview_land_work(&self, req: &SubmitRequest) -> bool {
        let mut extra = BTreeMap::new();
        kept_submit_fields(req, &mut extra);
        self.job_class_of(req.land_priority, &extra) != "bulk"
    }

    /// Gen3 `fabd/engine.py` monitor pass: observe every running job's log growth and CPU use. Each CPU reading
    /// feeds the job's busy window (`sample_busy`, gen3 engine.py:3714), whatever `job.silence_s` says. Gen3
    /// `_went_silent` + `nodejob.py:capture`: if log and CPU both stay quiet past `silence_limit_s` (`job.silence_s` or
    /// `$FAB_JOB_SCRATCH/expect` bounded by `job.silence_declared_max_s`), capture a process
    /// snapshot into `.fab-silent/process-snapshot.txt` BEFORE cancelling it (final state `FAILED`).
    /// The same look answers each attempt's resize door ask (`answer_door_ask`), so a job's own ask moves its grant within
    /// one sweep interval. `only` limits the look to those attempts. Returns the jobs it stopped and the attempts it found
    /// still launching.
    fn silence_sweep(&self, only: Option<&BTreeSet<String>>, now: u64) -> Result<(Vec<String>, BTreeSet<String>), FabError> {
        let (silence_s, busy_cpu_s, declared_max_s, snap_cap, running): (u64, u64, u64, usize, Vec<(String, String)>) = {
            let guard = self.lock_store()?;
            let snap = guard.snapshot();
            let s = snap.settings.get("job.silence_s").and_then(Value::as_u64).unwrap_or(self.config.job_silence_s);
            let b = snap.settings.get("job.silence_busy_cpu_s").and_then(Value::as_u64).unwrap_or(self.config.job_silence_busy_cpu_s);
            let dm = snap.settings.get("job.silence_declared_max_s").and_then(Value::as_u64).unwrap_or(self.config.job_silence_declared_max_s);
            let cap = snap.settings.get("job.silent_snapshot_bytes").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).filter(|&n| n >= 1024).unwrap_or(self.config.job_silent_snapshot_bytes);
            let jobs = snap.jobs.values()
                .filter(|j| j.state == JobState::Running)
                .filter_map(|j| j.current_attempt_id.as_ref().map(|a| (j.job_id.clone(), a.clone())))
                .filter(|(_, a)| only.is_none_or(|o| o.contains(a)))
                .collect();
            (s, b, dm, cap, jobs)
        };
        let mut launching = BTreeSet::new();
        let busy_usec = busy_cpu_s.saturating_mul(1_000_000);
        let mut victims: Vec<(String, String, String)> = Vec::new();
        let mut readings: Vec<(String, String, DiskObservation)> = Vec::new();
        let mut writes = Vec::new();
        for (job_id, att_id) in running {
            let obs = match self.executor.observe_attempt(&att_id) {
                AttemptSight::Seen(obs) => obs,
                AttemptSight::Launching => { launching.insert(att_id); continue; }
                AttemptSight::Unread => continue,
            };
            self.mark_unmetered(&job_id, &obs.unmetered);
            if let Some(w) = obs.write_io { writes.push((job_id.clone(), att_id.clone(), *w)); }
            if let Some(d) = &obs.disk { readings.push((job_id.clone(), att_id.clone(), d.clone())); }
            let _ = self.sample_busy(&job_id, now as f64 / 1000.0, obs.cpu_usec);
            if let Some(ask) = self.executor.door_ask(&att_id) { self.answer_door_ask(&job_id, &att_id, &ask); }
            let limit = silence_limit_s(silence_s, declared_max_s, obs.expect_min);
            if limit == 0 { continue; }
            let went_silent = if let Ok(mut q) = self.job_quiet.lock() {
                if obs.waiting_on.is_some() {
                    q.insert(att_id.clone(), (obs.log_bytes, obs.cpu_usec, now));
                    false
                } else {
                    match q.get(&att_id).copied() {
                        Some((prev_log, prev_cpu, since)) if prev_log == obs.log_bytes && obs.cpu_usec.saturating_sub(prev_cpu) < busy_usec => {
                            now.saturating_sub(since) > limit.saturating_mul(1000)
                        }
                        _ => {
                            q.insert(att_id.clone(), (obs.log_bytes, obs.cpu_usec, now));
                            false
                        }
                    }
                }
            } else { false };
            if went_silent {
                victims.push((job_id, att_id, silent_reason_text(silence_s, declared_max_s, obs.expect_min)));
            }
        }
        self.record_disk_readings(&readings, &writes, now);
        let mut stopped = Vec::with_capacity(victims.len());
        for (job_id, att_id, reason) in victims {
            // Capture process snapshot BEFORE cancel signals the process group.
            if let Some(raw) = self.executor.capture_attempt_snapshot(&att_id, snap_cap, " before the silence watchdog's stop") {
                let snap_path = self.config.data_dir.join("artifacts").join(&job_id).join(crate::SNAPSHOT_ARTIFACT);
                if let Some(parent) = snap_path.parent() { let _ = fs::create_dir_all(parent); }
                let tmp = snap_path.with_extension("txt.tmp");
                if fs::write(&tmp, &raw).is_ok() && fs::rename(&tmp, &snap_path).is_ok() {
                    if let Ok(mut guard) = self.lock_store() {
                        if let Some(job) = guard.snapshot_mut().jobs.get_mut(&job_id) {
                            if !job.artifacts.iter().any(|a| a == crate::SNAPSHOT_ARTIFACT) {
                                job.artifacts.push(crate::SNAPSHOT_ARTIFACT.to_owned());
                            }
                            job.extra.insert("silent_snapshot_path".to_owned(), json!(snap_path.to_string_lossy()));
                        }
                        let _ = guard.commit();
                    }
                }
            }
            if let Ok(mut q) = self.job_quiet.lock() { q.remove(&att_id); }
            if self.cancel_job_with_reason(&job_id, Some(reason)).is_ok() {
                stopped.push(job_id);
            }
        }
        Ok((stopped, launching))
    }

    /// Store the hot-disk readings one silence sweep took, each on its job while that attempt still runs it: observations
    /// beside its claim (`record_disk_reading`).
    fn record_disk_readings(&self, readings: &[(String, String, DiskObservation)], writes: &[(String, String, crate::write_rate::AttemptSample)], now: u64) {
        if readings.is_empty() && writes.is_empty() { return; }
        let Ok(mut guard) = self.lock_store() else { return };
        let mut updated = false;
        let policy = self.write_policy(guard.snapshot());
        for (job_id, att, obs) in writes {
            updated |= policy.observe(guard.snapshot_mut(), job_id, att, obs, now);
        }
        // Compute each family's floor once per observation pass, never in the job × node placement loop.
        let measured = self.live_setting(guard.snapshot(), MEASURED_CLAIM).and_then(Value::as_bool) == Some(true);
        let mut medians = BTreeMap::new();
        for (job_id, att, obs) in readings {
            if let Some(job) = guard.snapshot_mut().jobs.get_mut(job_id).filter(|j| j.state == JobState::Running && j.current_attempt_id.as_deref() == Some(att.as_str())) {
                let changed = Self::record_disk_reading(job, att, obs, now);
                updated |= changed;
                if changed && measured && !job.extra.contains_key(SLOT_LEASE_KEY) && obs.target_kind != "slot" {
                    let family = job.extra.get("scratch_program_family").or_else(|| job.extra.get("family")).and_then(Value::as_str);
                    let median = family.and_then(|f| *medians.entry(f.to_owned()).or_insert_with(|| {
                        self.scratch_book.lock().ok()?.cold_family_median(f)
                    }));
                    job.extra.insert("disk_family_p50_bytes".into(), json!(median));
                }
                updated |= self.record_slot_lease(job, att, obs);
            }
        }
        if updated { let _ = guard.commit(); }
    }

    /// The silence watchdog's turn (`run_watchdog_loop`): a full sweep when one is due
    /// (`silence_watchdog_due`), and between sweeps a look at only the attempts the last look found still launching. A
    /// sweep that lands between `register_launch` and the executor's spawn so never costs those attempts a whole sweep
    /// interval: each gets its first look the round after it starts. Returns the jobs it stopped.
    pub fn silence_watchdog_round(&self, now_cur: u64) -> Vec<String> {
        let Some((last_sweep_ms, owed)) = self.silence_clock.lock().ok().map(|c| (c.last_sweep_ms, c.owed.clone())) else { return Vec::new() };
        let full = self.silence_watchdog_due(now_cur, last_sweep_ms);
        if !full && owed.is_empty() { return Vec::new(); }
        let Ok((stopped, launching)) = self.silence_sweep((!full).then_some(&owed), now_cur) else { return Vec::new() };
        if let Ok(mut clock) = self.silence_clock.lock() {
            if full { clock.last_sweep_ms = now_cur; }
            clock.owed = launching;
        }
        stopped
    }

    fn silence_watchdog_due(&self, now_cur: u64, last_ms: u64) -> bool {
        let Ok(guard) = self.lock_store() else { return false };
        let snap = guard.snapshot();
        let silence_s = snap.settings.get("job.silence_s").and_then(Value::as_u64).unwrap_or(self.config.job_silence_s);
        if !snap.jobs.values().any(|j| j.state == JobState::Running && j.current_attempt_id.is_some()) {
            return false;
        }
        // Off (`job.silence_s` 0) the sweep still reads every attempt's CPU for the busy meter, at the longest interval.
        let every_ms = if silence_s == 0 { 15_000 } else { silence_s.saturating_mul(500).clamp(250, 15_000) };
        now_cur.saturating_sub(last_ms) >= every_ms
    }

    /// Run dispatch rounds until `stop_dispatch`: one each time capacity may have come free (`ring_dispatch`), and
    /// at least every `dispatch_poll_ms` (gen3 `dispatch.inventory_poll_s`), which picks up readings that changed.
    /// The thread holds the engine only for a round, so a dropped service closes its store as soon as the round ends.
    pub fn run_dispatch_loop(engine: std::sync::Weak<Self>) {
        let Some((wake, poll)) = engine.upgrade().map(|e| {
            let poll_ms = if e.config.placement_health.enabled && e.config.placement_health.interval_s > 0 {
                e.config.dispatch_poll_ms.min(e.config.placement_health.interval_s.saturating_mul(1000))
            } else { e.config.dispatch_poll_ms };
            (Arc::clone(&e.dispatch_wake), Duration::from_millis(poll_ms.max(10)))
        }) else { return };
        while wake.wait(poll) {
            let Some(engine) = engine.upgrade() else { return };
            let now_cur = now_ms();
            let now_s = now_cur as f64 / 1000.0;
            let _ = engine.dispatch_queued();
            let _ = engine.reap_client_lost();
            let _ = engine.run_grant_release_round(now_s, now_s);
            let _ = engine.maybe_run_placement_health(now_cur);
            engine.project_maint_markers(now_cur);
        }
    }

    /// Write each held node's maintenance marker under `node.maint_marker_dir` (crate::node_drain::project_markers), when
    /// the holds in force changed or `node.maint_marker_check_s` passed since the last projection (a marker deleted by
    /// hand comes back; 12-12 19:20Z dogfood: a cache keyed on the holds alone never rewrote it); empty projects nothing.
    pub fn project_maint_markers(&self, now: u64) {
        let Ok(guard) = self.lock_store() else { return };
        let snap = guard.snapshot();
        let dir = self.live_setting(snap, "node.maint_marker_dir").and_then(Value::as_str).unwrap_or("").to_owned();
        if dir.is_empty() { return; }
        let check_ms = crate::node_drain::setting(snap, &self.config, "node.maint_marker_check_s").as_u64().unwrap_or(30).saturating_mul(1000);
        let want = crate::node_drain::marker_lines(snap, now);
        drop(guard);
        let Ok(mut last) = self.maint_markers.lock() else { return };
        if last.as_ref().is_some_and(|(d, w, at)| *d == dir && *w == want && now.saturating_sub(*at) < check_ms) { return; }
        match crate::node_drain::project_markers(&crate::node_drain::expand_home(&dir), &want) {
            Ok(_) => *last = Some((dir, want, now)),
            Err(e) => eprintln!("fabd: maintenance markers under {dir}: {e}"),
        }
    }

    /// Run silence watchdog sweeps until `stop_dispatch`, off `fabd-dispatch` so a slow or dead host's
    /// `observe_attempt` SSH probe (`probe_timeout_ms`) can never stall `dispatch_queued`.
    pub(crate) fn run_watchdog_loop(engine: std::sync::Weak<Self>) {
        let Some((wake, poll)) = engine.upgrade().map(|e| {
            (Arc::clone(&e.watchdog_wake), Duration::from_millis(e.config.dispatch_poll_ms.max(10)))
        }) else { return };
        while wake.wait(poll) {
            let Some(engine) = engine.upgrade() else { return };
            let _ = engine.silence_watchdog_round(now_ms());
        }
    }

    /// Wake the dispatch round now (a node came up or freed, a job ended or was cancelled).
    pub fn ring_dispatch(&self) {
        self.dispatch_wake.ring();
        self.watchdog_wake.ring();
    }

    pub fn stop_dispatch(&self) {
        self.dispatch_wake.stop();
        self.watchdog_wake.stop();
        self.attempt_pool.shutdown(false);
    }

    /// gen3 research_deferrals' `higher`: a land row (land_rank 0) or one whose priority class ranks above research.
    fn outranks_research(job: &JobRecord) -> bool {
        job.land_priority || Self::job_gate_class(&job.extra) == "land-authority"
            || crate::priority_rank(&job.priority) < crate::priority_rank(crate::RESEARCH_PRIORITY)
    }

    /// gen3 engine.py's passed-over reason for a withheld research row.
    /// The pass-over table's limits as the settings stand now (store settings over the config).
    fn pass_over_policy(&self, snap: &StoreSnapshot) -> crate::pass_overs::Policy {
        crate::pass_overs::Policy::read(|k| self.live_setting(snap, k).and_then(Value::as_u64))
    }

    /// Record this pass's refusals of `job` (host, rule key, cores short) in the pass-over table.
    fn note_pass_overs(&self, snap: &StoreSnapshot, job: &JobRecord, refusals: &[(Option<String>, String, u32)], now: u64) {
        let policy = self.pass_over_policy(snap);
        let Ok(mut table) = self.pass_overs.lock() else { return };
        for (host, rule, short) in refusals {
            table.note(policy, now, &job.job_id, &job.project, rule, host.as_deref(), *short);
        }
    }

    /// What a job starting now waited on, when it waited `placement.pass_over_note_s` or longer: kept on its record.
    fn waited_on(&self, snap: &StoreSnapshot, job: &JobRecord, now: u64) -> Option<Value> {
        let least_s = self.live_setting(snap, crate::pass_overs::NOTE_S).and_then(Value::as_u64).unwrap_or(crate::pass_overs::DEFAULT_NOTE_S);
        if now.saturating_sub(job.created_ms) < least_s.saturating_mul(1000) { return None; }
        self.pass_overs.lock().ok()?.waited_on(&job.job_id)
    }

    /// The pass-over rows whose last pass is at or after `since_ms` that `readable` passes, with each rule's minutes.
    pub fn read_pass_overs(&self, since_ms: u64, readable: impl Fn(&crate::pass_overs::PassOver) -> bool) -> Value {
        self.pass_overs.lock().map_or_else(|_| json!({ "rows": [], "by_rule": {} }), |t| t.read(since_ms, readable))
    }

    fn research_hold_reason() -> String {
        format!("{}a higher class was left behind this pass (dispatch.research_priority {})", grant_release::PASSED_OVER, crate::RESEARCH_PRIORITY)
    }

    /// Gen3's selectability snapshot uses project and caller caps only, before
    /// placements in this pass change either count. Pool/worker caps are pass-wide.
    fn research_cap_snapshot<'a>(&self, snap: &'a StoreSnapshot) -> impl Fn(&JobRecord) -> bool + 'a {
        let caps = self.config.dispatch_caps;
        let (mut projects, mut callers) = (HashMap::<&str, usize>::new(), HashMap::<&str, usize>::new());
        for job in snap.jobs.values().filter(|j| Self::counts_toward_dispatch_caps(j)) {
            *projects.entry(job.project.as_str()).or_default() += 1;
            *callers.entry(job.submitted_by.as_str()).or_default() += 1;
        }
        move |job| {
            let own = Self::counts_toward_dispatch_caps(job) as usize;
            projects.get(job.project.as_str()).copied().unwrap_or(0).saturating_sub(own) >= caps.max_inflight_per_project
                || callers.get(job.submitted_by.as_str()).copied().unwrap_or(0).saturating_sub(own) >= caps.max_inflight_per_caller
        }
    }

    /// A research submit places only while no queued land or higher-class row is held by its own caps (the arrival's
    /// pass in gen3, where research_deferrals withholds it behind such a row).
    fn research_held_at_submit(&self, snap: &StoreSnapshot, job_id: &str, land: bool, priority: &str) -> Option<String> {
        if land || crate::priority_rank(priority) != crate::priority_rank(crate::RESEARCH_PRIORITY) { return None; }
        let capped = self.research_cap_snapshot(snap);
        snap.jobs.values().any(|j| j.job_id != job_id
            && j.state == JobState::Accepted && j.assigned_host.is_none()
            && j.attempt_count < self.config.max_job_attempts && j.displaced_by.is_none()
            && !requirements::has_pair_marker(&j.extra) && Self::outranks_research(j) && capped(j))
            .then(Self::research_hold_reason)
    }

    fn dispatch_class_rank(&self, job: &JobRecord) -> usize {
        if job.land_priority { return 0; }
        let op_key = job.extra.get("idempotency_key").and_then(Value::as_str);
        let gate_class = job.extra.get("gate").and_then(|g| g.get("class")).and_then(Value::as_str).unwrap_or("");
        let serves_land_head = job.extra.get("serves").and_then(|s| s.get("land")).and_then(|l| l.get("head")).is_some_and(|v| !v.is_null());
        let prefix = self.config.push_proof_key_prefix.as_str();
        for (idx, cls) in self.config.dispatch_class_first.iter().enumerate() {
            let matched = match cls.as_str() {
                "gate-authority" => gate_class == "land-authority",
                "keeper" => op_key.is_some_and(|k| k.starts_with(KEEPER_KEY_PREFIX)),
                // A pre-push proof (the land's push-proof-land-*, a project hook's push-proof-*), never a proof-keyed release
                // build (gen3 engine.py _class_test; gen5 nightly keys those {prefix}release-), which serves no land.
                "push-proof" => gate_class != "land-authority" && !prefix.is_empty() && op_key.is_some_and(|k| k.starts_with(prefix) && !k.starts_with(KEEPER_KEY_PREFIX)
                    && (serves_land_head || !k[prefix.len()..].starts_with("release-"))),
                _ => false,
            };
            if matched { return idx + 1; }
        }
        self.config.dispatch_class_first.len() + 1
    }

    /// What leads dispatch order whatever the job's class: a reserve-class ask first, then the priority.
    fn dispatch_urgency(&self, land: bool, priority: &str) -> (bool, usize) {
        (!is_reserve_job(land, priority, &self.config.reserve_priorities), crate::priority_rank(priority))
    }

    /// Where a queued job stands in a dispatch pass, first lowest: the order place_queued places in and finish_hold
    /// promises cores in.
    fn dispatch_order(&self, j: &JobRecord, now_s: f64) -> DispatchOrder {
        let (bulk, priority) = self.dispatch_urgency(j.land_priority || Self::job_gate_class(&j.extra) == "land-authority", &j.priority);
        (bulk, self.dispatch_class_rank(j), priority, self.blocked_wait_key(j, now_s), j.queued_ms, j.job_id.clone())
    }

    fn blocked_wait_key(&self, job: &JobRecord, now_s: f64) -> u64 {
        if !self.config.dispatch_blocked_wait_rank { return u64::MAX; }
        let Some(raw) = job.extra.get("serves").and_then(|s| s.get("blocks")).and_then(Value::as_str) else { return u64::MAX; };
        let Some((n_s, t_s)) = raw.split_once('@') else { return u64::MAX; };
        let (Ok(n), Ok(t)) = (n_s.parse::<f64>(), t_s.parse::<f64>()) else { return u64::MAX; };
        let w = (n * (now_s - t).max(0.0)).max(0.0);
        u64::MAX.saturating_sub((w * 1000.0) as u64)
    }

    fn place_queued(&self, reconcile: bool) -> Result<Value, FabError> {
        if self.config.effective_scheduler_role() == SchedulerRole::Worker {
            return Err(FabError::new(ErrorCode::Unavailable, "scheduler role is worker; reconcile disabled on this host"));
        }
        let (mut replaced, mut to_spawn, mut refused, mut pass_over_updated, mut source_less_receipts) = (Vec::new(), Vec::new(), false, false, None);
        {
            let mut guard = self.lock_store()?;
            // Only this placement pass can establish a core-short wait. A still-queued job may now be
            // passed over by a cap or a shadow withdrawal instead of being eligible for those cores.
            let mut previous = self.claim_waits.lock().map(|mut waits| std::mem::take(&mut *waits)).unwrap_or_default();
            if let Ok(mut credit) = self.wait_credit.lock() {
                *credit = previous.iter().flat_map(|(id, w)| w.reclaim_asks.iter().map(move |(h, c)| ((id.clone(), h.clone()), *c))).collect();
            }
            let now_cur = now_ms();
            let now_s = now_cur as f64 / 1000.0;
            let bookings_changed = Self::advance_bookings(guard.snapshot_mut(), now_cur, &self.config);
            let mut candidates: Vec<(DispatchOrder, bool)> = {
                let snap = guard.snapshot();
                let capped = self.research_cap_snapshot(snap);
                snap.jobs.values()
                    .filter(|j| {
                        let queued = if reconcile { j.state == JobState::Unknown || j.state == JobState::Accepted }
                            else { j.state == JobState::Accepted && j.assigned_host.is_none() };
                        // Restored and retried rows must not take the solo path around the submit guard.
                        queued && j.attempt_count < self.config.max_job_attempts && j.displaced_by.is_none()
                            && !requirements::has_pair_marker(&j.extra)
                    })
                    .map(|j| (self.dispatch_order(j, now_s), Self::outranks_research(j) && capped(j)))
                    .collect()
            };
            // As in gen3, page from the queue's last refusals before this round replaces them.
            if !reconcile && !self.is_draining() && !self.is_dispatch_paused() {
                self.escalate_unplaced(candidates.iter().filter_map(|c| guard.snapshot().jobs.get(&c.0.5)), now_cur);
            }
            candidates.sort();

            // gen3 engine.research_deferrals (hl/157): a research row is admitted only while no higher class was left
            // behind this pass. A land or higher-priority row stopped by something about itself (its caps, a shadow's
            // withdrawal) holds the research rows after it; a placement that found no room holds nothing (work-conserving).
            let mut higher_left_behind = false;
            for ((.., job_id), initially_capped) in candidates {
                // The drain fence and a rollback's pause: read under the store lock this whole round holds, so a pause
                // that returned (it waits for this lock) is seen by every round after it.
                if self.is_draining() || self.is_dispatch_paused() { break; }
                let Some(job) = guard.snapshot().jobs.get(&job_id).cloned() else { continue };
                let higher = Self::outranks_research(&job);
                higher_left_behind |= initially_capped;
                if !higher && crate::priority_rank(&job.priority) == crate::priority_rank(crate::RESEARCH_PRIORITY) && higher_left_behind {
                    let reason = Self::research_hold_reason();
                    self.note_pass_overs(guard.snapshot(), &job, &[(None, crate::pass_overs::rule_key(&reason, false, false, false, false), 0)], now_cur);
                    if let Some(row) = guard.snapshot_mut().jobs.get_mut(&job_id) {
                        if grant_release::should_write_pass_over(row.extra.get("last_reason").and_then(Value::as_str), &reason) {
                            row.extra.insert("last_reason".to_owned(), json!(reason)); row.updated_ms = now_ms(); pass_over_updated = true;
                        }
                    }
                    continue;
                }
                if Self::job_gate_class(&job.extra) == "land-authority"
                    && !Self::gate_occupants(guard.snapshot(), Self::job_executor_id(&job.extra), "shadow", None).is_empty()
                {
                    higher_left_behind |= higher;
                    self.note_pass_overs(guard.snapshot(), &job, &[(None, "shadow_withdrawal".to_owned(), 0)], now_cur);
                    if let Some(row) = guard.snapshot_mut().jobs.get_mut(&job_id) {
                        row.extra.insert("last_reason".to_owned(), json!("waiting for exact shadow withdrawal"));
                        pass_over_updated = true;
                    }
                    continue;
                }
                if let Some(reason) = self.check_pass_over(guard.snapshot(), &job.project, &job.submitted_by, Some(&job_id)) {
                    self.note_pass_overs(guard.snapshot(), &job, &[(None, crate::pass_overs::rule_key(&reason, false, false, false, false), 0)], now_cur);
                    if grant_release::should_write_pass_over(job.extra.get("last_reason").and_then(Value::as_str), &reason) {
                        if let Some(row) = guard.snapshot_mut().jobs.get_mut(&job_id) {
                            row.extra.insert("last_reason".to_owned(), json!(reason)); row.updated_ms = now_ms(); pass_over_updated = true;
                        }
                    }
                    continue;
                }
                let mem_ask = job.extra.get("memory_ask_bytes").and_then(Value::as_u64).unwrap_or(0);
                let mem_need = job.extra.get("memory_need_bytes").or_else(|| job.extra.get("memory_ask_bytes")).and_then(Value::as_u64).unwrap_or(0);
                let scratch_ask = job.extra.get("scratch_ask_bytes").and_then(Value::as_u64).unwrap_or(job.scratch_bytes);
                // The any-node need as submitted: job.scratch_bytes is the claim, netted on the node a placement chose.
                let scratch_cold = job.extra.get("scratch_need_bytes").and_then(Value::as_u64).unwrap_or(job.scratch_bytes).max(job.scratch_bytes);
                let scratch_by_host = self.scratch_by_host(guard.snapshot(), &job_id, &Self::slot_key(&job), &CargoTarget::for_job(&job), scratch_ask, scratch_cold);
                let requires = requirements::recorded(&job.extra);
                let queued_base = if job.queued_ms > 0 { job.queued_ms } else { job.created_ms };
                let job_kind = Self::kind_key(&job);
                let learned = self.learned_width(guard.snapshot(), &Self::kind_key(&job), job.max_cores, now_cur);
                let needs = PlacementNeeds {
                    pin: PinSide::Neither,
                    learned: learned.as_ref().map(|(w, why)| (*w, why.as_str())),
                    write_bps: Some(self.write_policy(guard.snapshot()).demand(guard.snapshot(), &Self::kind_key(&job), now_cur)),
                    scratch_ask, scratch_need: scratch_cold, scratch_family: job.extra.get("scratch_family_prior").and_then(Value::as_str),
                    scratch_unseen: job.extra.get(SCRATCH_UNSEEN_KEY).and_then(Value::as_bool).unwrap_or(false),
                    mem_ask, mem_need, mem_family: job.extra.get("memory_family_prior").and_then(Value::as_str),
                    exclude_key: &job_id, tmp_ask: tmp_ask_from_extra(&job.extra, scratch_ask), requires: &requires,
                    pin_waited_ms: now_cur.saturating_sub(queued_base),
                    min_core_speed_milli: job.extra.get("min_core_speed_milli").and_then(Value::as_u64).filter(|&v| v > 0).map(|v| u32::try_from(v).unwrap_or(u32::MAX)),
                    floor_hard: job.extra.get("floor_hard").and_then(Value::as_bool).unwrap_or(job.strict),
                    waited_s: now_cur.saturating_sub(queued_base) / 1000,
                    land_work: self.job_class(&job) != "bulk",
                    gate: self.declared_gate(&job.extra),
                    finish: Some(FinishOf { project: &job.project, repo: &job.repo, kind: Some(&job_kind.kind), family: job_kind.family.as_deref(), follow: follow_build(job.extra.get("kind").and_then(Value::as_str), &job.extra, &job.artifacts, &job.command),
                        wall_s: Some(self.wall_left_s(&job, now_cur)), bound: job.extra.contains_key(WALL_KEY), retry: job.attempt_count > 0 || job.extra.contains_key(WALL_BY_KEY) }),
                    quiet: crate::gate_calm::asks_quiet(&job.extra),
                    scratch_by_host: Some(&scratch_by_host),
                    elastic: self.shrinkable(job.land_priority, job.min_cores, job.max_cores, job.strict, &job.extra),
                    restartable: self.restartable(guard.snapshot(), &job),
                    executor: job.extra.get("executor").and_then(Value::as_str),
                    drain_canary: crate::node_drain::canary_of(&job),
                };
                let eff_land = job.land_priority || Self::job_gate_class(&job.extra) == "land-authority";
                let Placement { decision, note: placement_note, calm, borrow } = self.plan_placement_with_needs_note(
                    guard.as_ref(), &job.submitted_by, job.min_cores, job.max_cores, job.pin_host.as_deref(), job.strict, &job.exclude_hosts, eff_land, &job.priority, needs,
                );
                // Wave 2 E (case 12): a job whose declared wall has passed, or whose retry no node could finish in what is left
                // of it, gets no attempt: it ends FAILED with NO_VERDICT at once, before its caller's own deadline cancels a run.
                let spent = (job.extra.contains_key(WALL_BY_KEY) && self.wall_left_s(&job, now_cur) == 0)
                    .then(|| format!("{NO_VERDICT}: its declared wall ({} s from its first start) has passed", job.extra.get(WALL_KEY).and_then(Value::as_u64).unwrap_or(0) / 1000));
                let no_verdict = spent.or_else(|| match &decision {
                    PlacementDecision::Blocked(b) if b.reason.starts_with(NO_VERDICT) => Some(b.reason.clone()),
                    _ => None,
                });
                if let Some(reason) = no_verdict {
                    if let Ok(mut waits) = self.claim_waits.lock() { waits.remove(&job_id); }
                    let ts = now_ms();
                    if let Some(row) = guard.snapshot_mut().jobs.get_mut(&job_id) {
                        row.state = JobState::Failed; row.extra.insert("reason".to_owned(), json!(reason));
                        row.extra.remove("last_reason");
                        row.set_failure_class(Some(FailureClass::Infra));
                        row.updated_ms = ts; row.finished_ms = Some(ts); row.revision = row.revision.saturating_add(1);
                    }
                    eprintln!("fabd: {job_id}: {reason}");
                    refused = true;
                    continue;
                }
                match decision {
                    PlacementDecision::Blocked(mut blocker) => {
                        let passed_over = if blocker.pass_overs.is_empty() { vec![blocker.pass_over()] } else { std::mem::take(&mut blocker.pass_overs) };
                        self.note_pass_overs(guard.snapshot(), &job, &passed_over, now_cur);
                        if let Ok(mut waits) = self.claim_waits.lock() {
                            if blocker.claims_short.is_empty() { waits.remove(&job_id); } else {
                                // A later start may take room a reclaim made: a fresh whole-grant debt carries no past return,
                                // only a continuing measured wait does.
                                let mut reclaim_asks = previous.remove(&job_id).map(|w| w.reclaim_asks).unwrap_or_default();
                                reclaim_asks.retain(|h, _| !blocker.grant_debt.contains(h) && blocker.claims_short.iter().any(|s| s.host == *h));
                                waits.insert(job_id.clone(), ClaimWait {
                                    reclaim_asks, asked: BTreeMap::new(),
                                    rank: crate::priority_rank(&job.priority), priority: job.priority.clone(), queued_ms: queued_base,
                                    shorts: std::mem::take(&mut blocker.claims_short),
                                    land: job.land_priority || self.job_class(&job) != "bulk", land_reserve: self.job_takes_land_reserve(&job), least: job.min_cores,
                                    project: job.project.clone(),
                                });
                            }
                        }
                        // Gen3 49c7495b7e: carry the pin's own verdict into queue status and the unplaced page.
                        // Keep the original refusal and pass-over key; the hold is not what blocked the pin itself.
                        if let Some(host) = job.pin_host.as_deref().filter(|_| job.strict && job.queued_ms != 0) {
                            let snap = guard.snapshot();
                            let waited = now_cur.saturating_sub(job.queued_ms);
                            if let Some(drain) = self.pin_drain(snap).filter(|d| waited >= d.patience_ms) {
                                if drain.ended(waited) || snap.nodes.get(host).is_some_and(|n| self.pin_can_drain(guard.as_ref(), n, &job, now_cur)) {
                                    blocker.reason.push_str(PIN_NOTE);
                                    blocker.reason.push_str(&drain.words(host, waited, job.min_cores.max(1)));
                                }
                            }
                        }
                        if let Some(row) = guard.snapshot_mut().jobs.get_mut(&job_id) {
                            row.extra.insert("last_reason".to_owned(), json!(blocker.reason));
                            if let Some(hold) = blocker.finish_hold { row.extra.insert(FINISH_HOLD_KEY.to_owned(), json!(hold)); }
                            if let Some(dr) = blocker.disk_refusal { row.extra.insert("placement_disk".to_owned(), json!([dr])); }
                            else { row.extra.remove("placement_disk"); }
                            pass_over_updated = true;
                        }
                    }
                    PlacementDecision::Selected { host, cores } => {
                        if let Ok(mut waits) = self.claim_waits.lock() { waits.remove(&job_id); }
                        let legacy_source_less = job.workdir.is_none() && !job.extra.contains_key("tip") && !job.extra.contains_key("source_bare_dir")
                            && source_less_receipts.get_or_insert_with(|| {
                                guard.snapshot().receipts.values().filter_map(|receipt| {
                                    if receipt.op != "job.submit" || receipt.response.get("tip") != Some(&Value::Null) { return None; }
                                    Some((receipt.response.get("job")?.as_str()?.to_owned(), receipt.principal.clone()))
                                }).collect::<BTreeSet<_>>()
                            }).contains(&(job_id.clone(), job.submitted_by.clone()));
                        let ts = now_ms();
                        let checkout = match self.checkout_provenance(&job, legacy_source_less) {
                            Ok(checkout) => checkout,
                            Err(err) => {
                                let row = guard.snapshot_mut().jobs.get_mut(&job_id).unwrap();
                                row.state = JobState::Failed; row.extra.insert("reason".to_owned(), json!(err.message));
                                row.set_failure_class(Some(FailureClass::Infra));
                                row.updated_ms = ts; row.finished_ms = Some(ts); row.revision = row.revision.saturating_add(1);
                                refused = true; continue;
                            }
                        };
                        let att_id = Self::new_id("att")?;
                        // A refund gave back a try, never a number: this attempt's is past every one the job issued.
                        let next_num = guard.snapshot_mut().jobs.get_mut(&job_id).map_or(1, JobRecord::issue_attempt_num);
                        let mut att_extra = self.attempt_extra(guard.snapshot(), &job, &host, &att_id, cores, calm.as_ref());
                        let links = self.link_bounds(guard.snapshot(), &job, &host, cores);
                        if let Some(n) = links.jobs { att_extra.insert(LINK_JOBS_KEY.to_owned(), json!(n)); }
                        guard.snapshot_mut().attempts.insert(att_id.clone(), AttemptRecord {
                            attempt_id: att_id.clone(), job_id: job_id.clone(), attempt_num: next_num, host: host.clone(),
                            cores, state: JobState::Dispatched, exit_code: None,
                            reason: Some(if reconcile { "reconcile_replacement" } else { "dispatch" }.to_owned()),
                            log_path: None, started_ms: ts, finished_ms: None,
                            extra: att_extra,
                        });
                        let gate_min = self.gate_minimum(guard.snapshot());
                        let waited_on = self.waited_on(guard.snapshot(), &job, ts);
                        if let Some(j) = guard.snapshot_mut().jobs.get_mut(&job_id) {
                            if let Some(why) = waited_on { j.extra.insert(crate::pass_overs::WAITED_ON_KEY.to_owned(), why); }
                            Self::record_grant(j, cores, gate_min);
                            if reconcile { Self::requeue_job_record(j, ts, self.config.default_job_timeout_secs, None); }
                            else { j.revision = j.revision.saturating_add(1); j.updated_ms = ts; }
                            j.state = JobState::Dispatched; j.assigned_host = Some(host.clone()); j.allocated_cores = cores;
                            Self::stamp_wall_by(j, ts);
                            FinishHold::spend(j, ts);
                            Self::claim_scratch_on(j, &host, &scratch_by_host);
                            j.current_attempt_id = Some(att_id.clone());
                            j.extra.remove("last_reason"); j.extra.remove("placement_disk");
                            if let Some(note) = placement_note { j.extra.insert("placement_note".to_owned(), json!(note)); }
                            else { j.extra.remove("placement_note"); }
                            // What reserves lent this attempt (crate::reserves): the yield round takes it back for their owners.
                            j.extra.remove(crate::reserves::YIELD_KEY);
                            match borrow { Some((ref kinds, least)) => { j.extra.insert(crate::reserves::BORROW_KEY.to_owned(), crate::reserves::borrow_doc(&host, kinds, least)); }
                                           None => { j.extra.remove(crate::reserves::BORROW_KEY); } }
                            // this attempt's calm outcome replaces any earlier attempt's: a proof never outlives its attempt
                            match calm { Some(ref c) => { j.extra.insert(crate::gate_calm::CALM_KEY.to_owned(), c.doc(Some(&att_id))); }
                                         None => { j.extra.remove(crate::gate_calm::CALM_KEY); } }
                        }
                        self.record_placed_claims(&host, &job, cores, cores, ts);
                        replaced.push(json!({ "job_id": job_id, "host": host, "cores": cores }));
                        to_spawn.push(self.execution_request(&job, att_id, host, cores, checkout, links));
                    }
                }
            }
            if bookings_changed || refused || pass_over_updated || !replaced.is_empty() {
                guard.commit()?;
            }
        }

        for exec_req in to_spawn {
            self.spawn_attempt_thread(exec_req);
        }

        Ok(json!({ "replaced": replaced }))
    }

    fn booking_drain_max_ms(&self) -> u64 {
        self.config.booking_drain_max_secs.saturating_mul(1000)
    }

    /// Unknown stays out, as in gen3's book_round drain query (engine.py, DISPATCHED/RUNNING/CANCEL_REQUESTED only):
    /// an Unknown job's process may be gone, and counting it would hold a booking's drain to its bound.
    fn has_other_principal_live_jobs(snapshot: &StoreSnapshot, host: &str, owner: &str) -> bool {
        snapshot.jobs.values().any(|job| {
            matches!(
                job.state,
                JobState::Dispatched | JobState::Running | JobState::CancelRequested
            ) && job.assigned_host.as_deref() == Some(host)
                && job.submitted_by != owner
        })
    }

    fn booking_hours(b: &NodeBooking) -> u64 {
        b.extra.get("hours").and_then(Value::as_u64).unwrap_or_else(|| b.ttl_secs.div_ceil(3600).max(1))
    }

    pub fn booking_doc(b: &NodeBooking) -> Value {
        let mut doc = serde_json::Map::new();
        doc.insert("id".to_owned(), json!(b.book_id().unwrap_or("?")));
        doc.insert("holder".to_owned(), json!(b.owner));
        doc.insert("state".to_owned(), json!(b.state));
        doc.insert("at".to_owned(), json!(b.extra.get("at").and_then(Value::as_u64).unwrap_or(b.created_ms / 1000)));
        doc.insert("hours".to_owned(), json!(Self::booking_hours(b)));
        doc.insert("prio".to_owned(), json!(b.extra.get("prio").and_then(Value::as_u64).unwrap_or(0)));
        doc.insert("purpose".to_owned(), json!(b.extra.get("purpose").and_then(Value::as_str).unwrap_or("")));
        for key in ["cores", "mem_gb", "whole", "start", "started", "yielded", "touched", "touchwhy", "touched_by"] {
            if let Some(v) = b.extra.get(key) { doc.insert(key.to_owned(), v.clone()); }
        }
        Value::Object(doc)
    }

    /// `by` takes `host` from the booking in force (a hold over it): a node keeps one displaced booking, so one it already
    /// kept ends here, if still live, by gen3's rule displaced_dropped (server.py _displace).
    pub(crate) fn drop_displaced(snap: &mut StoreSnapshot, host: &str, by: &str, ts_ms: u64) {
        if let Some(kept) = snap.displaced_bookings.remove(host).filter(|k| k.is_live_at(ts_ms)) {
            Self::record_booking_end(snap, host, &kept, by, &format!("{by} took {host} while this booking was already displaced"), "displaced_dropped", ts_ms);
        }
    }

    fn record_booking_end(snap: &mut StoreSnapshot, node: &str, booking: &NodeBooking, by: &str, why: &str, rule: &str, ts_ms: u64) -> String {
        let notice = if rule == "own" || rule == "planned" { "none" } else { "pending" };
        snap.booking_ends.push(crate::store::BookingEndRecord {
            node: node.to_owned(),
            book_id: booking.book_id().unwrap_or("?").to_owned(),
            holder: booking.owner.clone(),
            ended_at: ts_ms / 1000,
            by: by.chars().take(200).collect(),
            why: why.chars().take(500).collect(),
            rule: rule.to_owned(),
            book: Self::booking_doc(booking),
            notice: notice.to_owned(),
        });
        notice.to_owned()
    }

    /// Gen3 `fabd/server.py:op_node_book` (3566-3835) + `purpose` action:
    /// `set`, `purpose`, `started`, `yield`, `end`, `touch`.
    pub fn book_node_action(&self, host: &str, actor: &str, params: &Value) -> Result<Value, FabError> {
        let action = params.get("action").and_then(Value::as_str).unwrap_or("set");
        let ts = now_ms();
        let now_s = ts / 1000;
        match action {
            "set" => {
                let explicit_set = params.get("action").and_then(Value::as_str) == Some("set");
                let limit_h = self.config.book_max_hours.max(1);
                let cores = match params.get("cores").filter(|v| !v.is_null()) {
                    Some(v) => {
                        let c = v.as_u64().filter(|&n| n >= 1).and_then(|n| u32::try_from(n).ok())
                            .ok_or_else(|| FabError::bad_request("--cores must be a whole number of cores from 1"))?;
                        Some(c)
                    }
                    None => None,
                };
                let mem_gb = match params.get("mem_gb").filter(|v| !v.is_null()) {
                    Some(v) => Some(v.as_u64().filter(|&n| n >= 1).ok_or_else(|| FabError::bad_request("--mem-gb must be a whole number of GiB from 1"))?),
                    None => None,
                };
                let whole = match params.get("whole").filter(|v| !v.is_null()) {
                    Some(v) => {
                        let s = v.as_str().map(str::trim).filter(|s| !s.is_empty())
                            .ok_or_else(|| FabError::bad_request("--whole takes why the run needs every core of the node"))?;
                        Some(s.chars().take(200).collect::<String>())
                    }
                    None => None,
                };
                let purpose = match params.get("purpose").filter(|v| !v.is_null()) {
                    Some(v) => v.as_str().ok_or_else(|| FabError::bad_request("purpose must be a string"))?.to_owned(),
                    None => String::new(),
                };
                let holder = match params.get("holder").filter(|v| !v.is_null()) {
                    Some(v) => v.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| FabError::bad_request("holder must be a string"))?.to_owned(),
                    None => actor.to_owned(),
                };
                let prio = match params.get("prio").filter(|v| !v.is_null()) {
                    Some(v) => v.as_u64().ok_or_else(|| FabError::bad_request("--prio must be a whole number"))?,
                    None => 0,
                };
                let raw_start = params.get("start").and_then(Value::as_str);
                if (cores.is_some() || mem_gb.is_some()) && raw_start == Some("drained") {
                    return Err(FabError::bad_request("a core or memory booking starts now; --start drained waits for the whole node"));
                }
                let start = if cores.is_some() || mem_gb.is_some() { "now" } else { raw_start.unwrap_or("drained") };
                if !matches!(start, "now" | "drained") {
                    return Err(FabError::bad_request("--start must be now or drained"));
                }
                let ttl_secs = if let Some(v) = params.get("hours").filter(|v| !v.is_null()) {
                    let h = v.as_u64().filter(|&n| n >= 1 && n <= limit_h)
                        .ok_or_else(|| FabError::bad_request(format!("--hours must be a whole number of hours from 1 to node.book_max_hours={limit_h}")))?;
                    h.saturating_mul(3600)
                } else {
                    params.get("ttl_secs").and_then(Value::as_u64).unwrap_or(self.config.default_booking_ttl_secs)
                };
                let hours = ttl_secs.div_ceil(3600).max(1);
                if explicit_set && cores.is_none() && mem_gb.is_none() && whole.is_none() && params.get("reason").is_none() {
                    return Err(FabError::bad_request(format!(
                        "WHOLE_NODE: a whole-node booking takes every core of {host} from fleet work. Book what the run needs: fab book {host} --hours {hours} --cores N --purpose 'cards=CARD,CARD WHAT' or fab book {host} --hours {hours} --whole WHY"
                    )));
                }
                let mut guard = self.lock_store()?;
                let (total_cores, ram_gb) = {
                    let node = guard.snapshot().nodes.get(host).ok_or_else(|| FabError::not_found(format!("node '{host}' not found")))?;
                    (node.total_cores, (node.memory_total_bytes > 0).then_some(node.memory_total_bytes / crate::BYTES_PER_GIB))
                };
                if let Some(c) = cores {
                    // gen3 judges the ask only against a node whose threads it knows (inventory `threads`): gen3's rows carry none.
                    if total_cores > 0 && c > total_cores { return Err(FabError::bad_request(format!("--cores {c} is more than {host}'s {total_cores} threads"))); }
                }
                if let (Some(m), Some(ram)) = (mem_gb, ram_gb) {
                    if m > ram { return Err(FabError::bad_request(format!("--mem-gb {m} is more than {host}'s {ram} GB of RAM"))); }
                }
                // gen3 op_node_book: a hold in force is never replaced, and the booking in force only by a higher prio,
                // which displaces it, on every set, an implicit one too (a silent replace loses a live booking unrecorded).
                if let Some(h) = guard.snapshot().node_holds.get(host).filter(|h| h.expires_ms.is_none_or(|e| e > ts)) {
                    return Err(FabError::conflict(format!("HELD: {host} is held by {} ({}); a booking never replaces a hold. Wait for its end, or its setter clears it first", h.holder, h.reason)));
                }
                {
                    if let Some(existing) = guard.snapshot().bookings.get(host).filter(|b| b.is_live_at(ts)).cloned() {
                        let cur_prio = existing.extra.get("prio").and_then(Value::as_u64).unwrap_or(0);
                        if prio <= cur_prio {
                            return Err(FabError::conflict(format!("HELD: {host} is already booked by {} (prio={cur_prio}); only a higher --prio displaces it", existing.owner)));
                        }
                        if let Some(prev_disp) = guard.snapshot_mut().displaced_bookings.insert(host.to_owned(), existing) {
                            if prev_disp.is_live_at(ts) {
                                Self::record_booking_end(guard.snapshot_mut(), host, &prev_disp, &holder, &format!("{holder} took {host} while this booking was already displaced"), "displaced_dropped", ts);
                            }
                        }
                    }
                }
                let busy = cores.is_none() && mem_gb.is_none() && start == "drained" && Self::has_other_principal_live_jobs(guard.snapshot(), host, &holder);
                let ttl_ms = ttl_secs.saturating_mul(1000);
                let (state, active_since_ms, drain_until_ms, expires_ms) = if busy {
                    let drain_until = ts.saturating_add(self.booking_drain_max_ms());
                    (BookingState::Draining, None, Some(drain_until), drain_until.saturating_add(ttl_ms))
                } else {
                    (BookingState::Active, Some(ts), None, ts.saturating_add(ttl_ms))
                };
                let reason = if !purpose.is_empty() {
                    format!("book: {purpose}")
                } else {
                    params.get("reason").and_then(Value::as_str).unwrap_or("book").to_owned()
                };
                let book_id = format!("b{}-{}", now_s, &Self::new_id("b")?[2..8]);
                let mut extra = BTreeMap::from([
                    ("id".to_owned(), json!(book_id)), ("holder".to_owned(), json!(holder)),
                    ("prio".to_owned(), json!(prio)), ("start".to_owned(), json!(start)),
                    ("purpose".to_owned(), json!(purpose)), ("hours".to_owned(), json!(hours)),
                    ("at".to_owned(), json!(now_s)),
                ]);
                if let Some(c) = cores { extra.insert("cores".to_owned(), json!(c)); }
                if let Some(m) = mem_gb { extra.insert("mem_gb".to_owned(), json!(m)); }
                if let Some(w) = whole { extra.insert("whole".to_owned(), json!(w)); }
                let booking = NodeBooking { host: host.to_owned(), owner: holder, reason, state, ttl_secs, created_ms: ts, active_since_ms, drain_until_ms, expires_ms, displaced_jobs: Vec::new(), extra };
                // The booking's displaced list leaves Unknown out, as gen3's node.book does (server.py:3712).
                let jobs: Vec<String> = guard.snapshot().jobs.values()
                    .filter(|j| j.assigned_host.as_deref() == Some(host) && matches!(j.state, JobState::Dispatched | JobState::Running | JobState::CancelRequested))
                    .map(|j| j.job_id.clone()).collect();
                guard.snapshot_mut().bookings.insert(host.to_owned(), booking.clone());
                guard.commit()?;
                let book = Self::booking_doc(&booking);
                Ok(json!({ "ok": true, "node": host, "host": host, "until": expires_ms / 1000, "booking": booking, "book": book, "jobs": jobs, "drain_until": ts.saturating_add(self.booking_drain_max_ms()) / 1000 }))
            }
            "purpose" => {
                let purpose = params.get("purpose").and_then(Value::as_str)
                    .ok_or_else(|| FabError::bad_request("purpose action needs a string 'purpose'"))?;
                let req_id = params.get("id").and_then(Value::as_str);
                let mut guard = self.lock_store()?;
                let booking = guard.snapshot_mut().bookings.get_mut(host)
                    .filter(|b| b.is_live_at(ts))
                    .ok_or_else(|| FabError::not_found(format!("{host} has no live booking")))?;
                if let Some(id) = req_id {
                    if booking.book_id() != Some(id) {
                        return Err(FabError::conflict(format!("booking {id} is not the booking in force on {host}")));
                    }
                }
                booking.extra.insert("purpose".to_owned(), json!(purpose));
                booking.reason = if purpose.is_empty() { "book".to_owned() } else { format!("book: {purpose}") };
                let updated = booking.clone();
                guard.commit()?;
                let book = Self::booking_doc(&updated);
                Ok(json!({ "ok": true, "node": host, "host": host, "until": updated.expires_ms / 1000, "booking": updated, "book": book }))
            }
            "started" => {
                let mut guard = self.lock_store()?;
                let booking = guard.snapshot_mut().bookings.get_mut(host)
                    .filter(|b| b.is_live_at(ts))
                    .ok_or_else(|| FabError::not_found(format!("{host} has no booking to mark started")))?;
                booking.extra.entry("started".to_owned()).or_insert_with(|| json!(now_s));
                let updated = booking.clone();
                guard.commit()?;
                let book = Self::booking_doc(&updated);
                Ok(json!({ "ok": true, "node": host, "host": host, "until": updated.expires_ms / 1000, "booking": updated, "book": book }))
            }
            "yield" => {
                let book_id = params.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())
                    .ok_or_else(|| FabError::bad_request("yield names the booking it judged: --id B"))?;
                let why = params.get("why").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
                    .ok_or_else(|| FabError::bad_request("yield needs --why, what took the cores back"))?;
                let by = match params.get("by").filter(|v| !v.is_null()) {
                    Some(v) => v.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| FabError::bad_request("--by takes a name"))?.to_owned(),
                    None => actor.to_owned(),
                };
                let mut guard = self.lock_store()?;
                let booking = guard.snapshot_mut().bookings.get_mut(host)
                    .filter(|b| b.is_live_at(ts))
                    .ok_or_else(|| FabError::conflict(format!("not the booking in force on {host}")))?;
                if booking.book_id() != Some(book_id) {
                    return Err(FabError::conflict(format!("not the booking in force on {host}")));
                }
                if booking.is_yielded() {
                    return Err(FabError::conflict(format!("fab book {host} yield --id {book_id}: already yielded")));
                }
                let mut yielded = serde_json::Map::new();
                for key in ["cores", "mem_gb", "whole"] {
                    if let Some(v) = booking.extra.remove(key) { yielded.insert(key.to_owned(), v); }
                }
                yielded.insert("at".to_owned(), json!(now_s));
                yielded.insert("by".to_owned(), json!(by.chars().take(200).collect::<String>()));
                yielded.insert("why".to_owned(), json!(why.chars().take(500).collect::<String>()));
                booking.extra.insert("yielded".to_owned(), Value::Object(yielded));
                booking.state = BookingState::Active;
                if booking.active_since_ms.is_none() { booking.active_since_ms = Some(ts); }
                booking.drain_until_ms = None;
                let updated = booking.clone();
                guard.commit()?;
                self.ring_dispatch();
                let book = Self::booking_doc(&updated);
                Ok(json!({ "ok": true, "node": host, "host": host, "until": updated.expires_ms / 1000, "booking": updated, "book": book }))
            }
            "touch" => {
                let why = params.get("why").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
                    .ok_or_else(|| FabError::bad_request(format!("touch needs --why, what uses {host} outside fab")))?;
                let mut guard = self.lock_store()?;
                let booking = guard.snapshot_mut().bookings.get_mut(host)
                    .filter(|b| b.is_live_at(ts))
                    .ok_or_else(|| FabError::not_found(format!("{host} has no booking to touch")))?;
                booking.extra.insert("touched".to_owned(), json!(now_s));
                booking.extra.insert("touchwhy".to_owned(), json!(why));
                booking.extra.insert("touched_by".to_owned(), json!(actor));
                let updated = booking.clone();
                guard.commit()?;
                let book = Self::booking_doc(&updated);
                Ok(json!({ "ok": true, "node": host, "host": host, "until": updated.expires_ms / 1000, "booking": updated, "book": book }))
            }
            "end" => {
                let req_id = match params.get("id").filter(|v| !v.is_null()) {
                    Some(v) => Some(v.as_str().filter(|s| !s.is_empty()).ok_or_else(|| FabError::bad_request("--id takes a booking id"))?.to_owned()),
                    None => None,
                };
                let why = match params.get("why").filter(|v| !v.is_null()) {
                    Some(v) => Some(v.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| FabError::bad_request("--why takes text"))?.to_owned()),
                    None => None,
                };
                let by = match params.get("by").filter(|v| !v.is_null()) {
                    Some(v) => Some(v.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| FabError::bad_request("--by takes text"))?.to_owned()),
                    None => None,
                };
                let holder = match params.get("holder").filter(|v| !v.is_null()) {
                    Some(v) => Some(v.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| FabError::bad_request("--holder takes text"))?.to_owned()),
                    None => None,
                };
                let force = match params.get("force").filter(|v| !v.is_null()) {
                    Some(v) => v.as_bool().ok_or_else(|| FabError::bad_request("force is true or false"))?,
                    None => false,
                };
                let mut guard = self.lock_store()?;
                let mut candidates: Vec<(NodeBooking, bool)> = Vec::new();
                if let Some(b) = guard.snapshot().bookings.get(host).filter(|b| b.is_live_at(ts)).cloned() {
                    candidates.push((b, false));
                }
                if let Some(d) = guard.snapshot().displaced_bookings.get(host).filter(|b| b.is_live_at(ts)).cloned() {
                    candidates.push((d, true));
                }
                if candidates.is_empty() {
                    return Err(FabError::not_found(format!("fab book {host} end: not booked")));
                }
                let listed = candidates.iter().map(|(b, disp)| format!(
                    "  book={}  holder={}  {}  purpose: {}",
                    b.book_id().unwrap_or("?"), b.owner,
                    if *disp { "displaced".to_owned() } else { format!("{:?}", b.state).to_uppercase() },
                    b.extra.get("purpose").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("(none)")
                )).collect::<Vec<_>>().join("\n");
                let matched: Vec<(NodeBooking, bool)> = if let Some(ref id) = req_id {
                    let m: Vec<_> = candidates.into_iter().filter(|(b, _)| b.book_id() == Some(id.as_str())).collect();
                    if m.is_empty() {
                        return Err(FabError::not_found(format!("fab book {host} end --id {id}: not booked ({host} does not carry that booking)")));
                    }
                    m
                } else if let Some(ref h) = holder {
                    let m: Vec<_> = candidates.into_iter().filter(|(b, _)| b.owner == *h).collect();
                    if m.len() != 1 {
                        let code = if m.is_empty() { "NOT_YOURS" } else { "AMBIGUOUS" };
                        return Err(FabError::conflict(format!("{code}: {host} carries {} booking of holder {h}; name it: fab book {host} end --id B\n{listed}", if m.is_empty() { "no" } else { "more than one" })));
                    }
                    m
                } else {
                    return Err(FabError::bad_request(format!("NAME_IT: fab book {host} end names the booking it ends: --id B, or --holder NAME:\n{listed}")));
                };
                let (booking, displaced) = matched.into_iter().next().expect("matched one");
                let claim = holder.as_deref().unwrap_or(actor);
                let own = booking.owner == claim;
                if !own && !(force && why.as_deref().is_some_and(|w| !w.is_empty())) {
                    return Err(FabError::new(ErrorCode::Forbidden, format!("NOT_YOURS: {host}'s booking {} is {}'s, not {claim}'s: ending another's booking takes --force --why TEXT", booking.book_id().unwrap_or("?"), booking.owner)));
                }
                let (rule, end_by, end_why) = (if own { "own" } else { "operator" }, by.as_deref().unwrap_or(claim), why.as_deref().unwrap_or("fab book end by its holder"));
                let notice = if displaced {
                    guard.snapshot_mut().displaced_bookings.remove(host);
                    Self::record_booking_end(guard.snapshot_mut(), host, &booking, end_by, end_why, rule, ts)
                } else {
                    Self::end_active_booking(guard.snapshot_mut(), host, &booking, end_by, end_why, rule, ts).1
                };
                guard.commit()?;
                self.ring_dispatch();
                let book = Self::booking_doc(&booking);
                Ok(json!({ "ok": true, "node": host, "host": host, "book": book, "displaced": displaced, "released": true, "rule": rule, "notice": notice }))
            }
            _ => Err(FabError::bad_request("action is set, end, yield, touch, started or purpose")),
        }
    }

    /// Clear `booking:<host>` from any legacy displaced jobs so they rejoin the queue; their ids.
    fn restore_booked(snapshot: &mut StoreSnapshot, host: &str, ts: u64) -> Vec<String> {
        let tag = format!("booking:{host}");
        let mut restored = Vec::new();
        for job in snapshot.jobs.values_mut().filter(|j| j.displaced_by.as_deref() == Some(tag.as_str())) {
            job.displaced_by = None; job.updated_ms = ts; job.revision = job.revision.saturating_add(1);
            restored.push(job.job_id.clone());
        }
        restored
    }

    fn restore_displaced_booking(snapshot: &mut StoreSnapshot, host: &str, now: u64) -> bool {
        let Some(disp) = snapshot.displaced_bookings.remove(host) else { return false; };
        if disp.is_live_at(now) { snapshot.bookings.insert(host.to_owned(), disp); }
        else { Self::record_booking_end(snapshot, host, &disp, "fabd/book_round", "its booked hours ran out while another record held the node", "displaced_expired", now); }
        true
    }

    fn end_active_booking(snapshot: &mut StoreSnapshot, host: &str, booking: &NodeBooking, by: &str, why: &str, rule: &str, now: u64) -> (Vec<String>, String) {
        snapshot.bookings.remove(host);
        let restored = Self::restore_booked(snapshot, host, now);
        Self::restore_displaced_booking(snapshot, host, now);
        (restored, Self::record_booking_end(snapshot, host, booking, by, why, rule, now))
    }

    /// gen3 book_round (fabd/engine.py:1669-1725): DRAINING turns ACTIVE once idle, ends past drain cap
    /// (`drain_cap`), ACTIVE/draining past until ends (`planned`); records `booking_ends` and restores displaced.
    fn advance_bookings(snapshot: &mut StoreSnapshot, now: u64, config: &FabConfig) -> bool {
        let drain_max_ms = config.booking_drain_max_secs.saturating_mul(1000);
        let mut changed = false;
        for host in snapshot.bookings.keys().cloned().collect::<Vec<_>>() {
            let Some(booking) = snapshot.bookings.get(&host).cloned() else { continue; };
            let end_planned = |s: &mut StoreSnapshot| {
                let why = format!("its booked {} h ran out", Self::booking_hours(&booking));
                Self::end_active_booking(s, &host, &booking, "fabd/book_round", &why, "planned", now);
                // end_active_booking appends the active end last, after any displaced expiry.
                if booking_notice::planned(config) {
                    if let Some(end) = s.booking_ends.last_mut() { end.notice = "pending".to_owned(); }
                }
            };
            match booking.state {
                BookingState::Draining if !Self::has_other_principal_live_jobs(snapshot, &host, &booking.owner) => {
                    let expires = now.saturating_add(booking.ttl_secs.saturating_mul(1000));
                    if expires <= now { end_planned(snapshot); }
                    else if let Some(e) = snapshot.bookings.get_mut(&host) { e.state = BookingState::Active; e.active_since_ms = Some(now); e.drain_until_ms = None; e.expires_ms = expires; }
                    changed = true;
                }
                BookingState::Draining => {
                    let drain_deadline = booking.drain_until_ms.unwrap_or_else(|| booking.created_ms.saturating_add(drain_max_ms));
                    if now >= drain_deadline {
                        let why = format!("still running fab work {} h after it was booked (node.book_drain_max_hours={})", now.saturating_sub(booking.created_ms) / 3_600_000, drain_max_ms / 3_600_000);
                        Self::end_active_booking(snapshot, &host, &booking, "fabd/book_round", &why, "drain_cap", now);
                        changed = true;
                    } else if booking.expires_ms <= now { end_planned(snapshot); changed = true; }
                }
                BookingState::Active if booking.expires_ms <= now => { end_planned(snapshot); changed = true; }
                BookingState::Active => {}
            }
        }
        for host in snapshot.displaced_bookings.keys().cloned().collect::<Vec<_>>() {
            let disp_live = snapshot.displaced_bookings.get(&host).is_some_and(|d| d.is_live_at(now));
            let active_live = snapshot.bookings.get(&host).is_some_and(|b| b.is_live_at(now));
            if (!disp_live || !active_live) && Self::restore_displaced_booking(snapshot, &host, now) { changed = true; }
        }
        changed
    }

    /// Release a node booking, record `booking_ends`, and restore displaced jobs and bookings.
    pub fn release_booking(&self, host: &str, by: &str, why: Option<&str>, rule_override: Option<&str>) -> Result<Value, FabError> {
        let (mut guard, ts) = (self.lock_store()?, now_ms());
        let (released, restored, rule, notice) = if let Some(booking) = guard.snapshot().bookings.get(host).cloned() {
            let rule = rule_override.unwrap_or(if booking.owner == by { "own" } else { "operator" });
            let default_why = if rule == "own" { "fab book end by its holder" } else { "fab book release by operator" };
            let (restored, notice) = Self::end_active_booking(guard.snapshot_mut(), host, &booking, by, why.unwrap_or(default_why), rule, ts);
            (true, restored, Some(rule), Some(notice))
        } else { (false, Self::restore_booked(guard.snapshot_mut(), host, ts), None, None) };
        guard.commit()?;
        if released { self.ring_dispatch(); }
        Ok(json!({ "host": host, "released": released, "restored_jobs": restored, "rule": rule, "notice": notice }))
    }

    /// Toggle node maintenance mode: entering displaces live jobs; leaving restores node & jobs.
    pub fn set_maintenance(
        &self,
        host: &str,
        enabled: bool,
        reason: Option<String>,
    ) -> Result<Value, FabError> {
        let mut attempts_to_kill: Vec<StopPlan> = Vec::new();
        let mut persisted_to_kill: Vec<PersistedStopTarget> = Vec::new();
        let result = {
            let mut guard = self.lock_store()?;
            let ts = now_ms();
            {
                let node = guard
                    .snapshot_mut()
                    .nodes
                    .get_mut(host)
                    .ok_or_else(|| FabError::not_found(format!("node '{host}' not found")))?;
                if enabled {
                    node.status = NodeStatus::Maintenance;
                    node.maintenance_reason = reason.clone();
                } else {
                    node.status = NodeStatus::Online;
                    node.maintenance_reason = None;
                }
                node.last_seen_ms = ts;
            }

            let tag = format!("maintenance:{host}");
            let mut affected = Vec::new();
            if enabled {
                let live_targets: Vec<StopPlan> = {
                    let snap = guard.snapshot();
                    snap.jobs.values()
                        .filter(|j| j.state.is_live() && j.assigned_host.as_deref() == Some(host))
                        .map(|j| {
                            let target = (j.current_attempt_id.is_none() || j.state != JobState::Dispatched)
                                .then(|| self.persisted_stop_target(snap, j)).flatten();
                            (j.job_id.clone(), target)
                        })
                        .collect()
                };
                for (jid, target) in live_targets {
                    if let Some(job) = guard.snapshot_mut().jobs.get_mut(&jid) {
                        if let Some(att_id) = job.current_attempt_id.take() {
                            attempts_to_kill.push((att_id, target));
                        } else if let Some(t) = target {
                            persisted_to_kill.push(t);
                        }
                        Self::requeue_job_record(
                            job,
                            ts,
                            self.config.default_job_timeout_secs,
                            Some(tag.clone()),
                        );
                        affected.push(jid);
                    }
                }
            } else {
                for job in guard.snapshot_mut().jobs.values_mut() {
                    if job.displaced_by.as_deref() == Some(tag.as_str()) {
                        job.displaced_by = None;
                        job.updated_ms = ts;
                        affected.push(job.job_id.clone());
                    }
                }
            }
            if enabled {
                Self::advance_bookings(guard.snapshot_mut(), ts, &self.config);
            }
            guard.commit()?;
            json!({
                "host": host,
                "maintenance": enabled,
                "displaced_or_restored_jobs": affected,
            })
        };

        for (att_id, target) in attempts_to_kill {
            if !self.executor.cancel_attempt(&att_id).unwrap_or(false) {
                if let Some((h, keys, ex)) = target {
                    for k in keys { let _ = self.executor.cancel_persisted_attempt(&h, &k, ex.as_deref()); }
                }
            }
        }
        for (h, keys, ex) in persisted_to_kill {
            for k in keys { let _ = self.executor.cancel_persisted_attempt(&h, &k, ex.as_deref()); }
        }
        if enabled {
            if let Some(arr) = result.get("displaced_or_restored_jobs").and_then(Value::as_array) {
                for id in arr.iter().filter_map(Value::as_str) {
                    self.unplace_job_claims(id);
                }
            }
        }
        Ok(result)
    }
}

impl JobEngine {
    /// The engine's per-job memory (grant states and CPU samples, dropped as each job ends) and its quarantine list.
    pub fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        use fleetd_infra::heap::{shallow_tree, shallow_vec, Reading};
        vec![
            Reading::new("fab.engine.grant_states", "engine.rs:JobEngine::grant_states", "running jobs")
                .read(&self.grant_states, |r, states| r.entries(states.len()).bytes(shallow_tree(states) as u64)),
            Reading::new("fab.engine.cpu_samples", "engine.rs:JobEngine::cpu_samples", "running jobs").read(&self.cpu_samples, |r, samples| {
                let n: usize = samples.values().map(Vec::len).sum();
                r.entries(n).bytes((shallow_tree(samples) + samples.values().map(|v| shallow_vec(v)).sum::<usize>()) as u64)
            }),
            Reading::new("fab.engine.quarantined", "engine.rs:JobEngine::quarantined_nodes", "nodes").read(&self.quarantined_nodes, |r, q| r.of(q.len(), q)),
        ]
    }
}


#[cfg(test)]
mod core_reservation_tests {
    use super::CoreReservation;
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    #[test]
    fn independent_executors_spread_single_core_reservations_across_effective_cpus() {
        let cpus = [10u32, 11, 12, 13, 14, 15, 16, 17];
        let mut chosen = BTreeSet::new();
        let mut guards = Vec::new();
        for _ in 0..4 {
            let pool = Arc::new(Mutex::new(BTreeSet::new()));
            let res = CoreReservation::acquire(pool, &cpus, 1).expect("acquire 1 core");
            assert_eq!(res.cores.len(), 1);
            assert!(cpus.contains(&res.cores[0]));
            chosen.insert(res.cores[0]);
            guards.push(res);
        }
        assert_eq!(
            chosen.len(),
            4,
            "four independent executors must not all pile onto effective_cpus[0]: got {chosen:?}"
        );
    }

    #[test]
    fn single_executor_remains_strictly_disjoint_and_refuses_over_allocation() {
        let cpus = [2u32, 5, 9];
        let pool = Arc::new(Mutex::new(BTreeSet::new()));
        let a = CoreReservation::acquire(Arc::clone(&pool), &cpus, 1).expect("first");
        let b = CoreReservation::acquire(Arc::clone(&pool), &cpus, 2).expect("second");
        let combined: BTreeSet<u32> = a.cores.iter().chain(b.cores.iter()).copied().collect();
        assert_eq!(combined, BTreeSet::from([2, 5, 9]));
        assert!(CoreReservation::acquire(Arc::clone(&pool), &cpus, 1).is_err());
        drop(a);
        assert!(CoreReservation::acquire(Arc::clone(&pool), &cpus, 2).is_err());
        assert_eq!(pool.lock().unwrap().len(), 2, "failed acquire must not partially reserve");
    }
}

#[cfg(test)]
mod hang_timeout_wave2_tests {
    use super::{ExecutionRequest, LocalProcessExecutor};
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    fn kill_pid_if_present(pid_file: &Path) {
        if let Ok(text) = fs::read_to_string(pid_file) {
            if let Ok(pid) = text.trim().parse::<i32>() {
                let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
            }
        }
    }

    fn wait_pid(pid_file: &Path, limit: Duration) -> Option<i32> {
        let until = Instant::now() + limit;
        while Instant::now() < until {
            if let Some(pid) = fs::read_to_string(pid_file).ok().and_then(|t| t.trim().parse().ok()) {
                return Some(pid);
            }
            thread::sleep(Duration::from_millis(10));
        }
        None
    }

    fn proc_dead(pid: i32, limit: Duration) -> bool {
        let until = Instant::now() + limit;
        while Instant::now() < until {
            let state = fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next()));
            if matches!(state, None | Some('Z') | Some('X')) {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn prepare_checkout_bounds_stalling_git_and_kills_grandchild() {
        let dir = std::env::temp_dir().join(format!("engine-prepare-wave2-sentinel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let bare = dir.join("bare.git");
        fs::create_dir_all(&bare).unwrap();
        fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let pid_file = dir.join("git.pid");
        let stub = dir.join("fake-git");
        fs::write(
            &stub,
            format!("#!/bin/sh\nsleep 60 & echo $! > {}\nwait\n", pid_file.display()),
        )
        .unwrap();
        let mut perms = fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&stub, perms).unwrap();
        let stub_str = stub.to_string_lossy().into_owned();

        let exec = LocalProcessExecutor::new(dir.join("results"), 1);
        let req = ExecutionRequest {
            job_id: "job-1".into(),
            attempt_id: "att-1".into(),
            host: "local".into(),
            cores: 1,
            command: vec!["true".into()],
            workdir: None,
            source_bare_dir: Some(bare),
            tip: Some("deadbeef".into()),
            env: BTreeMap::new(),
            timeout_secs: Some(1),
            memory_props: Vec::new(),
            cpu_claim: Default::default(),
            cargo_target: Default::default(),
            input: None,
            artifacts: Vec::new(),
        };
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(exec.prepare_with_git(&req, &stub_str));
        });
        let res = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(r) => r,
            Err(_) => {
                kill_pid_if_present(&pid_file);
                let _ = fs::remove_dir_all(&dir);
                panic!("LocalProcessExecutor::prepare hung >2s past 1s timeout");
            }
        };
        let pid = wait_pid(&pid_file, Duration::from_secs(1)).expect("grandchild pid recorded");
        let dead = proc_dead(pid, Duration::from_secs(1));
        if !dead {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        let _ = fs::remove_dir_all(&dir);
        assert!(res.is_err(), "timed-out prepare git must fail, got {res:?}");
        assert!(dead, "stalling prepare git grandchild {pid} must be killed");
    }
}

#[cfg(all(test, unix))]
mod fail_open_wave7_tests {
    use super::*;

    #[test]
    fn fail_open_wave7_engine_refuses_symlink_cpuset() {
        let dir = std::env::temp_dir().join(format!("fleetd-fab-engine-w7-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cg = dir.join("cg");
        fs::create_dir_all(&cg).unwrap();
        let outside = dir.join("outside_cpus");
        fs::write(&outside, "0-1\n").unwrap();
        std::os::unix::fs::symlink(&outside, cg.join("cpuset.cpus.effective")).unwrap();

        let exec = LocalProcessExecutor::new(dir.join("res"), 10)
            .with_local_cgroup_root(Some(cg));
        let res = exec.effective_cpu_set();

        let _ = fs::remove_dir_all(&dir);
        assert!(res.is_err(), "effective_cpu_set must refuse symlink cpuset.cpus.effective: {res:?}");
    }
}

#[cfg(test)]
mod pass_over_row_tests {
    use super::QueueBlocker;

    /// 12-13 (codex read 9eff2f07): a job a node's `fab want` refused was recorded short 0 cores; it was short the ask less
    /// what the want left free, as any core refusal is.
    #[test]
    fn a_fab_want_refusal_records_the_cores_it_was_short() {
        let (host, rule, short) = QueueBlocker::for_want("node-a", 24, 2, 8, Vec::new()).pass_over();
        assert_eq!((host.as_deref(), rule.as_str(), short), (Some("node-a"), "fab_want", 6));
        let mut held = QueueBlocker::for_node("node_held", "node-b", 8, 0, Vec::new());
        held.hold_holder = Some("bob".into());
        assert_eq!(held.pass_over().2, 0, "a hold is no core count");
    }
}
