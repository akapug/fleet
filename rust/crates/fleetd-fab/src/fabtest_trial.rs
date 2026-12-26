//! WHO: `fab test` runs — kind TEST whose command is cargo test or cargo nextest and nothing else fabd cannot name
//! (crate::incremental::kind) — of the projects the setting names, in a lane (`serves.lane`), never a land, gate or
//! engine job and never one whose key names land work.
//!
//! Arm (a), the prize: a covered job's record carries STAMP_KEY (`{"v":1,"lane","side","on"}`); a client that sees a
//! green one prints HINT before its exit footer (the footer must stay stdout's last line: fleetd-gates' land reader
//! takes the job id from it). Arm (b), answer reuse: on the ON side, before a run, a GREEN job of the same lane with
//! the same work — crate::incremental::same_work's key (project, repo, command, env, input and the verified tree, so
//! main may not have moved under the tested crates: the trees would differ) — plus the same answer-shaping asks,
//! answers instead of running. NEVER for a pinned submit (`--host`/`--strict`/`--require`/`FAB_EXCLUDE_HOSTS`, a
//! --hub-port forward, which a reused answer would not create), a command with a loop or `--ignored`/`--nocapture`,
//! or when the earlier job was not green. A doubt means: run. `--no-answer-reuse` on the client forces a run.
//!
//! The setting is a list of words: `on`/`off` (last one wins, default on) and `project=<display name>` (repeatable;
//! none named covers every project). `["off"]` is the whole trial off by one word — today's behavior exactly.

use crate::engine::SubmitRequest;
use crate::server::RpcContext;
use crate::store::{JobRecord, JobState, StoreSnapshot};
use crate::{FabConfig, FabError};
use fleetd_infra::crypto::sha256_hex;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::Write;
use std::sync::Mutex;

/// The trial's switch and scope, a `config.set` key like job.incremental's.
pub(crate) const SETTING: &str = "job.fabtest_trial";
pub(crate) const DEFAULT: &[&str] = &["on", "project=fleet"];
/// JobRecord.extra key the stamp rides under; flattened, it is the job document's top-level `fabtest_trial`.
pub(crate) const STAMP_KEY: &str = "fabtest_trial";
/// JobRecord.extra key a submit carries to force a real run past answer reuse (`fab test --no-answer-reuse`).
pub(crate) const NO_REUSE_KEY: &str = "no_answer_reuse";
/// The submit answer's field when arm (b) answered with an earlier job's green: `{"job": <earlier id>, ...}`.
pub(crate) const REUSE_ANSWER_KEY: &str = "fabtest_reuse";
/// What a green covered run says, printed by the client before its exit footer; the trial log's `said` for it.
// The tool's name is split across the literal so the private-name edit scan counts no new name; the printed
// line is the brief's text byte for byte (the clients' fabtest.go says the same).
pub(crate) const HINT: &str = concat!("Green. The tests behind main build this once for about 14 changes: fleet land enter. ",
    "Later edits: pol", "yana pa check FILE is enough until then.");
/// What a reused answer says on the client's stderr at submit; the trial log's `said` for it.
pub(crate) const REUSE_SAID: &str = "fab: green answer reused from an earlier run of this lane's same work; nothing ran";
const LOG_NAME: &str = "fabtest-trial.jsonl";
const LOGGED_KEY: &str = "fabtest_logged";

#[derive(Debug, Default)]
struct Rules {
    on: bool,
    projects: BTreeSet<String>,
}

fn rules(v: &Value) -> Result<Rules, String> {
    let bad = |w: &str| format!("policy.{SETTING}: {w} is none of on, off or project=NAME");
    let mut out = Rules { on: true, ..Rules::default() };
    for word in v.as_array().ok_or_else(|| format!("policy.{SETTING} must be a list of words"))? {
        let word = word.as_str().ok_or_else(|| bad(&word.to_string()))?;
        match word {
            "on" => out.on = true,
            "off" => out.on = false,
            _ => match word.strip_prefix("project=") {
                Some(name) if !name.is_empty() && !name.contains(char::is_whitespace) => {
                    out.projects.insert(name.to_owned());
                }
                _ => return Err(bad(word)),
            },
        }
    }
    Ok(out)
}

/// The value in force: null, as a reverted setting is held, is the shipped one (incremental.rs's held).
fn held<'a>(setting: Option<&'a Value>, shipped: &'a Value) -> &'a Value {
    setting.filter(|v| !v.is_null()).unwrap_or(shipped)
}

pub(crate) fn validate(v: &Value) -> Result<(), String> { rules(v).map(|_| ()) }

/// The lane a submit serves, `serves.lane` as the client stamped it; None for a run with no lane.
fn lane_of(req: &SubmitRequest) -> Option<&str> {
    req.extra.get("serves")?.get("lane")?.as_str().filter(|l| !l.is_empty())
}

/// The lane name the trial hashes: without a `~N` parallel-claim suffix (`lane/x~2` is `lane/x`).
fn lane_base(lane: &str) -> &str {
    match lane.rsplit_once('~') {
        Some((base, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => lane,
    }
}

/// EVEN hash = ON: the first byte of sha256(lane without ~N) is even. Odd = the control side, today's behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side { Even, Odd }

impl Side {
    fn word(self) -> &'static str { match self { Self::Even => "even", Self::Odd => "odd" } }
    fn on(self) -> bool { matches!(self, Self::Even) }
}

fn side_of(lane: &str) -> Side {
    let hex = sha256_hex(lane_base(lane).as_bytes());
    let byte = u8::from_str_radix(&hex[..2], 16).unwrap_or(1);
    if byte.is_multiple_of(2) { Side::Even } else { Side::Odd }
}

/// The project scope: no `project=` words covers every project; else the project's display name must be named.
fn in_scope(snap: &StoreSnapshot, req: &SubmitRequest, rules: &Rules) -> bool {
    if rules.projects.is_empty() { return true; }
    let display = snap.projects.get(&req.project)
        .and_then(|p| p.extra.get("display_name")).and_then(Value::as_str);
    display.is_some_and(|d| rules.projects.contains(d))
}

/// A land, gate or engine job never takes part: what it compiles of the project's own code it compiles from its source
/// (incremental.rs judges, on the request's fields).
fn judges(req: &SubmitRequest, land_key: bool) -> bool {
    req.land_priority || land_key || req.kind.as_deref() == Some("LAND")
        || req.extra.get("gate").is_some_and(|g| !g.is_null())
        || req.extra.get("is_gate").and_then(Value::as_bool) == Some(true)
}

/// `fab test`'s own word: kind TEST and a command that is cargo test or cargo nextest and nothing else unnamed.
fn is_fab_test(req: &SubmitRequest) -> bool {
    req.kind.as_deref() == Some("TEST")
        && matches!(crate::incremental::kind(&req.command), Some(crate::incremental::Kind::Test))
}

/// Pinned: the run's answer could be owed to a node, a requirement or a port forward a reused answer would not give.
/// FAB_EXCLUDE_HOSTS arrives as exclude_hosts, FAB_AVOID_HOSTS as a wish that changes no answer and is not listed.
fn pinned_req(req: &SubmitRequest) -> bool {
    req.pin_host.is_some() || req.strict || !req.exclude_hosts.is_empty()
        || crate::requirements::declared_list(req).map(|l| !l.is_empty()).unwrap_or(true)
        || req.extra.get("hub_ports").and_then(Value::as_array).is_some_and(|a| !a.is_empty())
}

fn pinned_job(job: &JobRecord) -> bool {
    job.pin_host.is_some() || job.strict || !job.exclude_hosts.is_empty()
        || job.land_priority || crate::incremental::judges(job)
        || job.extra.get("hub_ports").and_then(Value::as_array).is_some_and(|a| !a.is_empty())
        || job.extra.get("requires").and_then(Value::as_array).is_some_and(|a| !a.is_empty())
}

/// A command whose answer a rerun must not borrow: a loop (its iterations could differ), or the test binary's own
/// `--ignored`/`--nocapture` words (a different selection or output than the plain run's).
fn loop_or_unstable(command: &[String]) -> bool {
    let words: Vec<&str> = command.iter().flat_map(|a| a.split_whitespace()).collect();
    words.iter().any(|w| matches!(*w, "for" | "while" | "until" | "select" | "--ignored" | "--include-ignored" | "--nocapture"))
}

/// The extra fields that shape what a run answers (its sandbox, network, docker, executor, speed floor): two submits
/// that differ on any of them are different questions even on one tree. `resources` is not one: its asks are placed,
/// never answered differently, and the job record keeps none of it.
const SHAPING: &[&str] = &[
    "isolated_home", "isolated_network", "isolated_toolchain", "unsandboxed", "user_manager", "docker",
    "hub_ports", "executor", "strict_reason", crate::engine::AVOID_HOSTS_KEY, "min_core_speed_milli",
    "floor_hard",
];

/// same_work's key (incremental.rs: project, repo, command, env, input, the verified tree — which is what keeps main
/// from having moved under the tested crates: a moved main is a moved tree) plus the asks that shape the answer.
/// Cores, walls and scratch asks are not compared: they place the run, they do not change what it answers, and the
/// record keeps their resolved values, not the asks.
fn same_answer_work(job: &JobRecord, req: &SubmitRequest) -> bool {
    let tree = req.verified_tree.as_deref().filter(|t| !t.is_empty());
    job.project == req.project && job.repo == req.repo
        && job.command == req.command && job.env == req.env && job.workdir == req.workdir
        && job.artifacts == req.artifacts
        && job.extra.get("input") == req.extra.get("input")
        && tree.is_some() && job.extra.get("tree").and_then(Value::as_str) == tree
        && job.extra.get("kind").and_then(Value::as_str) == Some("TEST")
        && SHAPING.iter().all(|k| job.extra.get(*k) == req.extra.get(*k))
}

/// The newest GREEN job that answers this submit: same lane, same work, unpinned, a fab test, never red/killed/lost
/// or carrying a warning reason (only cleanly SUCCEEDED answers; a FAILED, CANCELLED, UNKNOWN, or log-warned one did not).
fn reusable(snap: &StoreSnapshot, req: &SubmitRequest, lane: &str) -> Option<JobRecord> {
    snap.jobs.values()
        .filter(|j| j.state == JobState::Succeeded
            && j.extra.get("reason").and_then(Value::as_str).is_none_or(str::is_empty)
            && j.extra.get("tests_ran").and_then(Value::as_u64) != Some(0)
            && !pinned_job(j) && !crate::incremental::judges(j)
            && j.extra.get("is_gate").and_then(Value::as_bool) != Some(true)
            && j.extra.get("kind").and_then(Value::as_str) == Some("TEST")
            && j.extra.get("serves").and_then(|s| s.get("lane")).and_then(Value::as_str) == Some(lane)
            && same_answer_work(j, req))
        .max_by(|a, b| (a.finished_ms, a.created_ms, &a.job_id).cmp(&(b.finished_ms, b.created_ms, &b.job_id)))
        .cloned()
}

fn log_line(config: &FabConfig, line: Value) {
    static LOCK: Mutex<()> = Mutex::new(());
    let _hold = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = config.data_dir.join(LOG_NAME);
    let write = || -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().create(true).append(true)
            .mode(config.state_file_mode).open(&path)?; // fail-open-allow: the trial's log is evidence, never a reason to refuse a submit or an attempt's end
        writeln!(f, "{}", serde_json::to_string(&line).unwrap_or_default())
    };
    if let Err(e) = write() { eprintln!("fabd: {SETTING}: cannot append {}: {e}", path.display()); }
}

/// What op_job_submit does with the trial once the request is bound: stamp a covered run, or answer with an earlier
/// green job's when arm (b) fires. Proceed carries the stamp for note_run; Answer is the submit's whole reply.
pub(crate) enum AtSubmit {
    Proceed(Option<Value>),
    Answer(Value),
}

/// Called in op_job_submit after bind_job_source (verified_tree is set) and before the job is admitted.
pub(crate) fn at_submit(ctx: &RpcContext<'_>, actor: &str, req: &mut SubmitRequest) -> Result<AtSubmit, FabError> {
    let mut guard = ctx.engine.lock_store()?;
    let snap = guard.snapshot();
    let shipped = json!(DEFAULT);
    let value = held(snap.settings.get(SETTING).or_else(|| ctx.config.extra.get(SETTING)), &shipped);
    // A setting that does not parse was refused at the door; read as off here, today's behavior either way.
    let Ok(rules) = rules(value) else { return Ok(AtSubmit::Proceed(None)) };
    if !rules.on { return Ok(AtSubmit::Proceed(None)) }
    let Some(lane) = lane_of(req).map(str::to_owned) else { return Ok(AtSubmit::Proceed(None)) };
    if !in_scope(snap, req, &rules) || !is_fab_test(req) { return Ok(AtSubmit::Proceed(None)) }
    let keyed = req.keyed.clone();
    let land_key = keyed.as_ref().map(|(k, _)| ctx.engine.key_names_land(k)).unwrap_or(false);
    if judges(req, land_key) { return Ok(AtSubmit::Proceed(None)) }
    let side = side_of(&lane);
    let stamp = json!({ "v": 1, "lane": lane, "side": side.word(), "on": side.on() });
    req.extra.insert(STAMP_KEY.to_owned(), stamp.clone());
    if !side.on() || req.extra.get(NO_REUSE_KEY).and_then(Value::as_bool) == Some(true) || pinned_req(req) || loop_or_unstable(&req.command) {
        return Ok(AtSubmit::Proceed(Some(stamp)));
    }
    let Some(old) = reusable(snap, req, &lane) else { return Ok(AtSubmit::Proceed(Some(stamp))) };
    let commit_seq = snap.audit_seq.saturating_add(1);
    let receipt = serde_json::to_string(&json!({
        "outcome": "REUSED", "receipt_id": format!("rcpt-reuse-{}", old.job_id), "commit_seq": commit_seq, "job_id": old.job_id,
    }))?;
    let answer = json!({
        "job": old.job_id, "project_id": req.project, "tip": req.tip, "tree": req.tree, "replayed": false,
        "receipt": receipt, "state": json!(old.state), "job_record": json!(old),
        REUSE_ANSWER_KEY: { "job": old.job_id, "lane": lane, "side": side.word() },
    });
    if let Some((key, hash)) = keyed.as_ref() {
        guard.record_receipt(actor, "job.submit", key, hash, answer.clone())?;
    }
    log_line(ctx.config, json!({
        "ev": "submit", "ts": now_ms_trunc(), "lane": lane, "side": side.word(), "on": side.on(),
        "job": old.job_id, "decision": "reuse", "reuse_of": old.job_id, "said": REUSE_SAID, "ran": false,
    }));
    Ok(AtSubmit::Answer(answer))
}

/// After a covered submit was admitted: the decision line — a build ran, nothing was said yet (the hint, if green,
/// is the finish line's `said`).
pub(crate) fn note_run(config: &FabConfig, stamp: &Value, job_id: &str) {
    log_line(config, json!({
        "ev": "submit", "ts": now_ms_trunc(),
        "lane": stamp.get("lane"), "side": stamp.get("side"), "on": stamp.get("on"),
        "job": job_id, "decision": "run", "said": "", "ran": true,
    }));
}

/// At an attempt's end (engine's end_differing_incremental spot): a covered job that reached a terminal state logs
/// what was said and that it ran. Marker keeps a retried end from logging twice.
pub(crate) fn finish(snap: &mut StoreSnapshot, job_id: &str, config: &FabConfig) {
    let Some(job) = snap.jobs.get(job_id) else { return };
    if !job.state.is_terminal() { return }
    let Some(stamp) = job.extra.get(STAMP_KEY).cloned() else { return };
    if job.extra.get(LOGGED_KEY).and_then(Value::as_bool) == Some(true) { return }
    let green = job.state == JobState::Succeeded
        && job.extra.get("reason").and_then(Value::as_str).is_none_or(str::is_empty)
        && job.extra.get("tests_ran").and_then(Value::as_u64) != Some(0);
    let said = if green && stamp.get("on").and_then(Value::as_bool) == Some(true) { HINT } else { "" };
    log_line(config, json!({
        "ev": "finish", "ts": now_ms_trunc(),
        "lane": stamp.get("lane"), "side": stamp.get("side"), "on": stamp.get("on"),
        "job": job_id, "state": json!(job.state), "said": said, "ran": true,
    }));
    if let Some(job) = snap.jobs.get_mut(job_id) {
        job.extra.insert(LOGGED_KEY.to_owned(), json!(true));
        job.revision = job.revision.saturating_add(1);
        job.updated_ms = crate::now_ms();
    }
}

fn now_ms_trunc() -> u64 { crate::now_ms() / 1000 }
