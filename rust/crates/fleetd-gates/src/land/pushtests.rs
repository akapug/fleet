//! The push-tests rung (gen3 land/pushhook/pushtests.py, the rung a trunk push's pre-push hook runs; the lander reads its
//! verdict lines through `lander::rung_refusal`): a trunk push whose diff-selected tests show a NEW red is refused.
//!
//! What it does, each from gen3's own words (pushtests.py's doc :1-150):
//!   * ONLY A TRUNK PUSH IS JUDGED: of git's ref lines, the one updating the destination's trunk ref; anything else passes
//!     with no line. A land is the push `fleet land` marks (LAND_ENV); every other push is a plain push.
//!   * SELECTION (select.rs): the units the push's diff reaches, mandatory first (touched tests, the changed crates' own
//!     tests, the tree audit), then one level of importers. gen5's units are its own runner's: one cargo test target each
//!     (`-p CRATE --lib` or `-p CRATE --test NAME`, run by the tree's `scripts/test-workspace --only`), and the tree audit
//!     the repository's tree audit (gen3's tree-audit tier: a land runs every audit its change reaches): the path its
//!     project's push.checks_path names, else gen5's shipped `checks/run` when the tip or main's tip holds it; a
//!     repository with neither runs no audit and the rung says UNPROVEN by name, never a fleet path in another tree.
//!   * RUN ONCE ON FAB (job.rs): one module job runs every selected unit on the pushed commit, asking the cores its units'
//!     measured seconds keep busy (gen3 a6c857f225 rung_cores under rung_least). A red is ANSWERED BY RUNS, NEVER A LOG: one
//!     answer job runs each red unit alone on the tip up to push.tests_reruns times, and, still red, alone on main's tip in
//!     the same job, so both answers meet one load (fleet/702).
//!   * NO NEW RED (judge.rs): a test red alone on the tip and green or absent on main's tip is CAUSED and refuses; red on
//!     both it is INHERITED and the push proceeds; green alone on the tip it is a flake; a unit whose target neither the
//!     tip nor main's tip holds is UNPROVEN, named, and the push proceeds. A red no answer reached holds a
//!     land (RED UNANSWERED) and is the keeper's for a plain push.
//!   * A PROJECT WHOSE PROOF IS ITS DECLARED COMMAND (gen3 run_declared, the gate_reuse module): a tree whose own
//!     `gate.json` declares a gate command is proved for a land by one completed, clean, green whole-command receipt that
//!     `fab gate` wrote for that exact tree, this checkout's project and this declared command, read before any selection;
//!     a missing, red, foreign or changed receipt refuses, and no module runs in its place. A declaration that names its
//!     shards (gate_shards.rs, under gate.shard_reuse) may instead stand on every shard's newest receipt at this tree's
//!     inputs being green, whichever trees and jobs wrote them: gen3's kept-verdict reuse, keyed by inputs. A repository whose proof is its
//!     trusted `land.gate_cmd` keeps it (the lander runs that gate before its push), so its tree's `gate.json` is never
//!     asked; a plain push of a declared tree runs nothing here and is answered by push.plain_unchecked_answer.
//!   * A PUSH THAT RAN NOTHING is answered by push.zero_run_answer (a land) or push.plain_unchecked_answer (a plain push),
//!     except a Fab client that refused the rung's own arguments, which refuses a land whatever the answer says (gen3
//!     36fc2e2e11: a usage error is the rung's defect and repeats on every land, never an honest race).
//!
//! Not ported here, each named so the next reader meets it (pending row pending:push-tests-unported in ledger/duty4.jsonl):
//! the module selection's aggregate green verdicts and lane receipts' PASS (retry.rs retains only refused runs' clean units; the declared
//! gate's own kept verdicts are ported, by inputs, in gate_shards.rs), the budget fit and parts
//! (fit_budget, rung_parts), sharding, the stop at the first CAUSED red, the item rule (push.tests_itemise), the keeper's
//! red list, the fix door, the trusted repository gate's own run in the rung (the lander runs it), the rung admission slots, the queue stamps, and
//! the wait broker (push.tests_wait_mux, default off in gen3, and d07b0191's rule of which calls get its socket): passing
//! a socket to the client needs SCM_RIGHTS, which belongs in fleetd-infra with its other unsafe code.

mod job;
mod judge;
pub mod piecefork;
pub mod retry;
mod select;

use super::git;
use super::lander::{over, override_doc, readycost, repogate};
use crate::gate_reuse;
use fleetd_infra::time::UtcTimestamp;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use job::{rung_cores, rung_least, SCRIPT};
pub use judge::{judge, Receipt, Verdict};
pub use select::{audit_of, select, Audit, Unit, CHECKS_KEY};

/// gen3 TEST_RUNG: the prefix of every verdict line (the lander reads it, `lander::RUNG`).
pub const TEST_RUNG: &str = "[fab push-tests]";
/// gen3 LAND_ENV: `fleet land` marks its push so the rung judges it as a land.
pub const LAND_ENV: &str = "FAB_PUSH_IS_LAND";
/// gen3 TRAIN_ENV (74cba97cd872): the land train's push under the station lock marks itself, so its rung jobs ask
/// push.train_min_core_speed; a lane's proof and a plain push never carry it.
pub const TRAIN_ENV: &str = "FAB_PUSH_TRAIN";
/// gen3 REPLACED: the prefix of the line the rung relays when fabd puts its job back in the queue after RUNNING; the
/// lander's push wall restarts at the RUNNING line that follows it (gen3 8bbbad8e4c6b).
pub const REPLACED_PREFIX: &str = "PUSH-REPLACED";
/// gen3 HOLD_END_ENV: the end of the land train driver's hold on this host's monotonic clock, in ns, as the lander stamps it
/// on a train's push; a rung job fabd re-places mid-run restarts its wall from the new RUNNING line, and that fresh wall
/// never runs past the hold (`job::run`). Unset, nothing bounds the fresh wall but its own budget.
pub const HOLD_END_ENV: &str = "FAB_PUSH_HOLD_END_NS";
/// gen3 TRAIN_SPEED_KEY: the least core speed a land train's rung jobs may start on (`train_floor`).
pub const TRAIN_SPEED_KEY: &str = "push.train_min_core_speed";
/// gen3 ZERO_RUN and its answers; gen3 PLAIN_KEY's plain-push answer key and its answers.
pub const ZERO_RUN: &str = "push.zero_run_answer";
const ZERO_RUN_REFUSE: &str = "refuse";
const ZERO_RUN_KEEPER: &str = "keeper";
const PLAIN_UNCHECKED: &str = "push.plain_unchecked_answer";
/// gen3 CASE_CLIENT_ARGS and CLIENT_ARGS (36fc2e2e11): the Fab client refused the rung's own command line.
const CASE_CLIENT_ARGS: &str = "client-args";
const CLIENT_ARGS: [&str; 4] = [
    "unknown argument(s)",
    "unrecognized argument",
    "invalid rung wait client invocation",
    "invalid rung wait broker invocation",
];
/// gen3 CASE_NOT_THE_TREE and NOT_THE_TREE: the clients' words when `--tree` meets a different snapshot.
const CASE_NOT_THE_TREE: &str = "not-the-tree";
const NOT_THE_TREE_KEY: &str = "push.not_the_tree_answer";
const NOT_THE_TREE: [&str; 2] = ["does not match the exact shipped tree", "this snapshot's tree is"];
/// gen3 BUDGET_ENDED.
const BUDGET_ENDED: &str = "BUDGET ENDED, NO VERDICT ON THE CHANGE:";
/// git's zero object id: a ref the push deletes, or one the destination does not hold yet.
const ZERO: &str = "0000000000000000000000000000000000000000";

/// The rung's settings (gen3 fleetd/fab-defaults.json; each read from the fab home's host override, its law's value or the
/// default, as the lander reads its own).
#[derive(Clone, Debug)]
pub struct RungSettings {
    /// push.tests_cores (16): the most cores a module job asks.
    pub cores: u32,
    /// push.tests_cores_min (8): the least a module job may START on.
    pub cores_min: u32,
    /// push.tests_cores_follow_seconds (true, a6c857f225): a job whose units' seconds keep fewer cores busy asks only those.
    pub cores_follow: bool,
    /// push.tests_reruns (1): how many times a red unit runs again alone on the tip.
    pub reruns: u32,
    /// push.tests_rust_test_threads (4, gen3 1317d19c60c7): RUST_TEST_THREADS and NEXTEST_TEST_THREADS inside
    /// each rung job, never past the cores the job holds; 0 is the cores held.
    pub rust_test_threads: u32,
    /// push.tests_fab ("fab"): the dispatcher.
    pub fab: String,
    /// push.tests_runner ([]: the tree's own runner, `scripts/test-workspace --only`): the words that run one unit.
    pub runner: Vec<String>,
    /// push.tests_budget_s (150) and push.tests_audits_budget_s (360): a job's wall, and a land's when it runs the tree audit.
    pub budget_s: u64,
    pub audits_budget_s: u64,
    /// push.tests_progress_s (60): seconds between module progress lines on stderr, 0 for none.
    pub progress_s: u64,
    /// push.red_answer_s (180): the answer job's wall.
    pub answer_s: u64,
    /// push.tests_seconds_memo_s (86400) and push.tests_seconds_memo_bytes (4194304): the seconds memo's age and size.
    pub memo_age_s: u64,
    pub memo_bytes: usize,
    /// push.zero_run_answer ("refuse"), push.plain_unchecked_answer ("allow"), push.not_the_tree_answer ("refuse").
    pub zero_run: String,
    pub plain_unchecked: String,
    pub not_the_tree: String,
    /// push.tests_key_prefix ("push-proof-"): every job's fresh key, in fab's push-proof namespace.
    pub key_prefix: String,
    /// push.tests_input (gen5, ""): a directory every job gets as `--input` (gen5: none; its black-box tests build the tree's own go/client).
    pub input: Option<String>,
    /// A refused run can lend clean units only to another push of this change (Gen3 fd5dd442d7f7).
    pub reuse: bool,
    pub reuse_age_s: u64,
    /// Opaque digest of the hook's remote and URL, never the URL itself. None for local in-process calls.
    pub destination: Option<String>,
    /// push.train_min_core_speed (0.3, gen3 74cba97cd872): the least core speed a land TRAIN's rung jobs may start on,
    /// asked as `fab test --min-core-speed` only when the push carries FAB_PUSH_TRAIN; 0 asks none.
    pub train_min_core_speed: f64,
    /// push.gate_priority ("p0"): fabd priority class for a land's or lease holder's rung ("default" omits --priority).
    pub gate_priority: String,
    /// push.lease_gate_priority (true, gen3 849172b2bcb3): whether the live BNW lease holder's plain push runs in gate_priority.
    pub lease_gate_priority: bool,
    /// push.tests_declare_blocks (false, gen3 a29c00bde142): whether a land's or lease holder's rung passes `--serves blocks=N@T`.
    pub declare_blocks: bool,
    /// Fab home passed to `RungSettings::read`, if any (reused by `rung_blocks` before falling back to `FAB_HOME`).
    pub fab_home: Option<PathBuf>,
    /// Fleet home the hook's request names, if any (the registry the declared gate's project is read from; else FLEET_HOME).
    pub fleet_home: Option<PathBuf>,
    /// Resolved per-push priority passed to `fab test --priority` (computed by `push_tests`).
    pub run_priority: Option<String>,
    /// Resolved per-push `serves.blocks` value passed to `fab test --serves blocks=...` (computed by `push_tests`).
    pub run_serves_blocks: Option<String>,
    /// land.fast.fab_cancel_wait_s (30): the seconds the rung waits for its client to settle a cancellation; twice it is
    /// kept between a re-placed job's fresh wall and the land train hold's end (gen3 `2 * self.wait`, 8bbbad8e4c6b).
    pub cancel_wait_s: u64,
    /// HOLD_END_ENV as the hook's environment carries it (gen3 Runner.hold_end): the land train hold's end, this host's
    /// monotonic ns; None when the push carries no hold.
    pub hold_end_ns: Option<u64>,
    /// push.tests_parts_max (0: slots alone; 1: never split): max speed-sized parts (gen3 c8ebedb1b405).
    pub parts_max: usize,
    /// push.tests_exclude_hosts ([]): hosts excluded from every rung job (joined with caller & per-part avoid).
    pub exclude_hosts: Vec<String>,
    /// push.tests_replace_x (2.0): expected-finish multiplier declared as FAB_REPLACE_X beside FAB_EXPECT_S.
    pub replace_x: f64,
    /// push.tests_quiet_speed_share (0.5, gen3 41681135dba1): least share of the fastest node's core speed
    /// a quiet part may start on; 0 avoids nothing.
    pub quiet_speed_share: f64,
    /// push.tests_select_job_scratch_gb (1.0, gen3 6bb5c6edd739): scratch GiB claimed by the selection job;
    /// 0 omits `--scratch-gb`.
    pub select_job_scratch_gb: f64,
    /// push.tests_retry_sibling_limit (2, gen3 d2a23fbd3dc3): max authenticated sibling proofs considered
    /// after a lost race (0..=4; 0 disables).
    pub retry_sibling_limit: usize,
    /// Units declared `FLEET_TEST_QUIET` for this push (run in quiet-node parts under `QUIET_CORES`).
    pub quiet_units: BTreeSet<String>,
    /// Units declared wide (`FAB_PUSH_WIDE`) for this push (retain `QUIET_CORES` through tail release and answers).
    pub wide_units: BTreeSet<String>,
}

impl Default for RungSettings {
    fn default() -> Self {
        RungSettings {
            cores: 16,
            cores_min: 8,
            cores_follow: true,
            reruns: 1,
            rust_test_threads: 4,
            fab: "fab".into(),
            runner: Vec::new(),
            budget_s: 150,
            audits_budget_s: 360,
            progress_s: 60,
            answer_s: 180,
            memo_age_s: 86_400,
            memo_bytes: 4_194_304,
            zero_run: ZERO_RUN_REFUSE.into(),
            plain_unchecked: "allow".into(),
            not_the_tree: ZERO_RUN_REFUSE.into(),
            key_prefix: "push-proof-".into(),
            input: None,
            reuse: true,
            reuse_age_s: 3600,
            destination: None,
            train_min_core_speed: 0.3,
            gate_priority: "p0".into(),
            lease_gate_priority: true,
            declare_blocks: false,
            fab_home: None,
            fleet_home: None,
            run_priority: None,
            run_serves_blocks: None,
            cancel_wait_s: 30,
            hold_end_ns: None,
            parts_max: 0,
            exclude_hosts: Vec::new(),
            replace_x: 2.0,
            quiet_speed_share: 0.5,
            select_job_scratch_gb: crate::pushhook::select::SELECT_SCRATCH_DEFAULT_GB,
            retry_sibling_limit: crate::pushhook::select::RETRY_SIBLING_LIMIT_DEFAULT,
            quiet_units: BTreeSet::new(),
            wide_units: BTreeSet::new(),
        }
    }
}

impl RungSettings {
    /// The settings the fab home's host override (`<fab home>/_global/settings.json`) names, each within its law.
    pub fn read(fab_home: &Path, at: f64) -> RungSettings {
        let doc = override_doc(fab_home);
        let mut s = RungSettings { fab_home: Some(fab_home.to_path_buf()), ..RungSettings::default() };
        let int = |key: &str, min: i64, max: i64| over(&doc, key, at).and_then(Value::as_i64).filter(|n| (min..=max).contains(n));
        let text = |key: &str| over(&doc, key, at).and_then(Value::as_str).map(str::to_owned);
        let choice = |key: &str, from: &[&str]| text(key).filter(|v| from.contains(&v.as_str()));
        if let Some(n) = int("push.tests_cores", 1, 64) {
            s.cores = n as u32;
        }
        if let Some(n) = int("push.tests_cores_min", 1, 64) {
            s.cores_min = n as u32;
        }
        if let Some(on) = over(&doc, "push.tests_cores_follow_seconds", at).and_then(Value::as_bool) {
            s.cores_follow = on;
        }
        if let Some(n) = int("push.tests_reruns", 1, 5) {
            s.reruns = n as u32;
        }
        if let Some(n) = int("push.tests_rust_test_threads", 0, 256) {
            s.rust_test_threads = n as u32;
        }
        if let Some(fab) = text("push.tests_fab").filter(|f| !f.trim().is_empty()) {
            s.fab = fab;
        }
        if let Some(words) = over(&doc, "push.tests_runner", at).and_then(Value::as_array) {
            if words.iter().all(Value::is_string) {
                s.runner = words.iter().filter_map(Value::as_str).map(str::to_owned).collect();
            }
        }
        for (key, slot, max) in [("push.tests_budget_s", &mut s.budget_s, 3600), ("push.tests_audits_budget_s", &mut s.audits_budget_s, 3600), ("push.red_answer_s", &mut s.answer_s, 3600)] {
            if let Some(n) = int(key, 1, max) {
                *slot = n as u64;
            }
        }
        if let Some(n) = int("push.tests_progress_s", 0, 3600) {
            s.progress_s = n as u64;
        }
        if let Some(n) = int("push.tests_seconds_memo_s", 60, 604_800) {
            s.memo_age_s = n as u64;
        }
        if let Some(n) = int("push.tests_seconds_memo_bytes", 65_536, 67_108_864) {
            s.memo_bytes = n as usize;
        }
        if let Some(v) = choice(ZERO_RUN, &[ZERO_RUN_REFUSE, ZERO_RUN_KEEPER]) {
            s.zero_run = v;
        }
        if let Some(v) = choice(PLAIN_UNCHECKED, &["allow", ZERO_RUN_REFUSE]) {
            s.plain_unchecked = v;
        }
        if let Some(v) = choice(NOT_THE_TREE_KEY, &[ZERO_RUN_REFUSE, ZERO_RUN_KEEPER]) {
            s.not_the_tree = v;
        }
        if let Some(p) = text("push.tests_key_prefix").filter(|p| (2..=96).contains(&p.len()) && p.ends_with('-')) {
            s.key_prefix = p;
        }
        s.input = text("push.tests_input").map(|i| i.trim().to_owned()).filter(|i| !i.is_empty());
        s.reuse = ["push.tests_reuse", "push.tests_module_cone_reuse"].iter()
            .all(|key| over(&doc, key, at).is_none_or(|v| v.as_bool() == Some(true)));
        if over(&doc, "push.tests_reuse_max_age_s", at).is_some() {
            s.reuse_age_s = int("push.tests_reuse_max_age_s", 1, 86400).unwrap_or(0) as u64;
        }
        if let Some(floor) = over(&doc, TRAIN_SPEED_KEY, at).and_then(Value::as_f64).filter(|f| f.is_finite() && (0.0..=100.0).contains(f)) {
            s.train_min_core_speed = floor;
        }
        if let Some(p) = choice(
            super::pushhook::export::GATE_PRIORITY_KEY,
            &["p0", "normal", "background", super::pushhook::export::PRIORITY_KEEP],
        ) {
            s.gate_priority = p;
        }
        if let Some(on) = over(&doc, "push.lease_gate_priority", at).and_then(Value::as_bool) {
            s.lease_gate_priority = on;
        }
        if let Some(on) = over(&doc, "push.tests_declare_blocks", at).and_then(Value::as_bool) {
            s.declare_blocks = on;
        }
        if let Some(n) = int("land.fast.fab_cancel_wait_s", 1, 600) {
            s.cancel_wait_s = n as u64;
        }
        if let Some(n) = int("push.tests_parts_max", 0, 64) {
            s.parts_max = n as usize;
        }
        if let Some(hosts) = over(&doc, "push.tests_exclude_hosts", at).and_then(Value::as_array) {
            if hosts.iter().all(Value::is_string) {
                s.exclude_hosts = hosts.iter().filter_map(Value::as_str).map(str::to_owned).collect();
            }
        }
        if let Some(rx) = over(&doc, "push.tests_replace_x", at)
            .and_then(Value::as_f64)
            .filter(|f| f.is_finite() && (0.0..=100.0).contains(f))
        {
            s.replace_x = rx;
        }
        if let Some(qs) = over(&doc, "push.tests_quiet_speed_share", at)
            .and_then(Value::as_f64)
            .filter(|f| f.is_finite() && (0.0..=1.0).contains(f))
        {
            s.quiet_speed_share = qs;
        }
        if let Some(sg) = over(&doc, "push.tests_select_job_scratch_gb", at)
            .and_then(Value::as_f64)
            .filter(|f| f.is_finite() && (0.0..=100.0).contains(f))
        {
            s.select_job_scratch_gb = sg;
        }
        if let Some(n) = int("push.tests_retry_sibling_limit", 0, 4) {
            s.retry_sibling_limit = n as usize;
        }
        s.hold_end_ns = std::env::var(HOLD_END_ENV).ok().and_then(|v| v.trim().parse::<u64>().ok());
        s
    }
}

/// gen3 train_floor (74cba97cd872): the core-speed floor a land train's rung jobs ask, else None — a lane's proof, a
/// plain push, or push.train_min_core_speed below fab's 0.001 minimum (including 0) asks none.
fn train_floor(s: &RungSettings, train: bool) -> Option<f64> {
    if !train {
        return None;
    }
    let floor = s.train_min_core_speed;
    (floor.is_finite() && floor >= 0.001).then_some(floor)
}

pub(super) fn env_home(var: &str, dot: &str) -> PathBuf {
    std::env::var(var)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(dot))
}

/// The fleet home (the registry) and fab home (project settings) the rung reads: the request's, else the environment's.
fn homes(s: &RungSettings) -> (PathBuf, PathBuf) {
    let fleet_home = s.fleet_home.clone().unwrap_or_else(|| env_home("FLEET_HOME", ".fleet"));
    let fab_home = s.fab_home.clone().or_else(fleetd_infra::fabhome::fab_home).unwrap_or_else(|| env_home("FAB_HOME", ".fab"));
    (fleet_home, fab_home)
}

/// The repository's configured tree audit path (push.checks_path, project scope): read from the fab home's settings of
/// the registered projects whose checkout shares `root`'s git common dir, never from the pushed tree. None when no project
/// sets it; projects that disagree, or a value that is not a safe in-tree path or `none`, are an error.
pub fn checks_setting(root: &Path, fleet_home: &Path, fab_home: &Path) -> Result<Option<String>, String> {
    let found = repogate::registered_settings(root, fleet_home, fab_home, &[CHECKS_KEY])?;
    let mut seen = BTreeSet::new();
    for (name, doc) in &found {
        let Some(v) = doc.get(CHECKS_KEY) else { continue };
        let Some(text) = v.as_str().map(str::trim) else {
            return Err(format!("project {name} sets {CHECKS_KEY} to a non-text value"));
        };
        if text.is_empty() {
            continue;
        }
        if text != select::CHECKS_NONE && !select::valid_audit_path(text) {
            return Err(format!("project {name} sets {CHECKS_KEY} to {text:?}, neither a path inside the tree nor {}", select::CHECKS_NONE));
        }
        seen.insert(text.to_owned());
    }
    if seen.len() > 1 {
        return Err(format!("projects of this repository disagree on {CHECKS_KEY}"));
    }
    Ok(seen.into_iter().next())
}

/// The tree audit of the push `base..head` from `root` (select::audit_of over checks_setting).
pub fn audit(root: &Path, base: &str, head: &str, fleet_home: &Path, fab_home: &Path, bound: Duration) -> Result<Audit, String> {
    let configured = checks_setting(root, fleet_home, fab_home)?;
    Ok(audit_of(root, base, head, configured.as_deref(), bound))
}

fn gate_priority(s: &RungSettings) -> Option<String> {
    (s.gate_priority != super::pushhook::export::PRIORITY_KEEP && !s.gate_priority.is_empty())
        .then(|| s.gate_priority.clone())
}

/// Live BNW lease holder check (gen3 `land/pushhook/bnwlease.py::live` + `pushtests.py::rung_priority`).
fn live_bnw_lease_holder(fleet_home: &Path, pusher: &str, now: f64) -> Option<String> {
    if pusher.is_empty() {
        return None;
    }
    let doc = override_doc(fleet_home);
    let raw = over(&doc, "land.bnw_lease", now).and_then(Value::as_str)?.trim();
    if raw.is_empty() {
        return None;
    }
    let (mut seat, mut expires) = (None, None);
    for part in raw.split(';') {
        let Some((k, v)) = part.split_once('=') else { continue };
        match k.trim() {
            "seat" => seat = Some(v.trim()),
            "expires" => expires = Some(v.trim()),
            _ => {}
        }
    }
    let exp = UtcTimestamp::parse_iso_utc(expires?)?.as_unix_f64();
    if exp <= now {
        return None;
    }
    let holder = seat?;
    (holder == pusher).then(|| holder.to_owned())
}

fn rung_priority(push: &Push<'_>, s: &RungSettings, now: f64) -> (Option<String>, Option<String>) {
    if push.land {
        return (gate_priority(s), None);
    }
    if !s.lease_gate_priority {
        return (None, None);
    }
    let fleet_home = env_home("FLEET_HOME", ".fleet");
    let pusher = std::env::var("FLEET_CHAT_NAME").unwrap_or_default();
    match live_bnw_lease_holder(&fleet_home, pusher.trim(), now) {
        Some(holder) => (gate_priority(s), Some(holder)),
        None => (None, None),
    }
}

fn rung_blocks(push: &Push<'_>, s: &RungSettings, now: f64) -> Option<String> {
    if !s.declare_blocks {
        return None;
    }
    let fleet_home = env_home("FLEET_HOME", ".fleet");
    let fab_home = s.fab_home.clone().unwrap_or_else(|| env_home("FAB_HOME", ".fab"));
    let cost = readycost::read(push.root, &fleet_home, &fab_home, now, &[]);
    readycost::serves_blocks(&cost.tips)
}

/// One push the rung judges: the checkout it runs in (the hook's cwd), the destination's trunk ref
/// (`refs/heads/<trunk>`, lander::trunk_of), and whether `fleet land` marked it.
pub struct Push<'a> {
    pub root: &'a Path,
    pub trunk_ref: &'a str,
    pub land: bool,
    /// gen3 TRAIN_ENV read by the hook's environment: this push is a land train's under the station lock, so its rung
    /// jobs ask push.train_min_core_speed. A lane's proof and a plain push carry no mark.
    pub train: bool,
}

/// What the rung said: every line (each opens with TEST_RUNG) and its exit, which git reads as the hook's.
#[derive(Debug, Default)]
pub struct Said {
    pub rc: i32,
    pub lines: Vec<String>,
}

impl Said {
    fn note(&mut self, message: impl AsRef<str>) {
        self.lines.push(format!("{TEST_RUNG} {}", message.as_ref()));
    }

    fn end(mut self, rc: i32) -> Said {
        self.rc = rc;
        self
    }
}

/// gen3 push_tests: the verdict on the trunk update among git's ref lines `refs` (`<local ref> <local sha> <remote ref>
/// <remote sha>`), with no line and exit 0 when the push updates no trunk.
pub fn push_tests(push: &Push<'_>, refs: &str, s: &RungSettings) -> Said {
    let said = Said::default();
    let update = refs.lines().map(|l| l.split_whitespace().collect::<Vec<_>>()).find(|w| w.len() == 4 && w[2] == push.trunk_ref);
    let Some(update) = update else { return said };
    let (head, base) = (update[1].to_owned(), update[3].to_owned());
    if head == ZERO {
        return said; // a trunk delete is the remote's own guard's, not a test question
    }
    if !git::is_oid(&head) {
        return unchecked(said, push, s, &format!("the pushed trunk head is not a valid commit id: {head}"), None, &head);
    }
    let bound = Duration::from_secs(120);
    let tree = git::run(push.root, &["rev-parse", &format!("{head}^{{tree}}")], bound, &gate_reuse::PINNED_GIT);
    let tree_oid = git::py_strip(&tree.out).to_owned();
    if !tree.ok() || !git::is_oid(&tree_oid) {
        return unchecked(said, push, s, &format!("the pushed commit's tree could not be read: {}", tree.said(400)), None, &head);
    }
    let tree = tree_oid;
    if base == ZERO || !git::is_oid(&base) {
        return unchecked(said, push, s, "the destination holds no trunk to judge this push against", None, &head);
    }
    let mut said = match declared(said, push, &head, &base, &tree, s, bound) {
        Ok(said) => said,
        Err(answered) => return answered,
    };
    let (fleet_home, fab_home) = homes(s);
    let audit = match audit(push.root, &base, &head, &fleet_home, &fab_home, bound) {
        Ok(audit) => audit,
        Err(why) => return unchecked(said, push, s, &format!("this repository's tree audit setting does not read: {why}"), None, &head),
    };
    if let Audit::Skip(why) = &audit {
        said.note(format!("UNPROVEN {}: no tree audit ran: {why}; the push proceeds unproven by one ({CHECKS_KEY} names it: fab settings set {CHECKS_KEY} PATH --project P)", select::AUDIT));
    }
    let mut units = match select(push.root, &base, &head, audit.path(), bound) {
        Ok(units) => units,
        Err(why) => return unchecked(said, push, s, &format!("the selection could not be made: {why}"), None, &head),
    };
    if units.is_empty() {
        said.note("NO TESTS SELECTED: the change reaches no test; no tests executed");
        return said.end(0);
    }
    let memo_at = job::memo_path(push.root, bound);
    let mut retry = retry::Retry::begin(push, s, memo_at.as_deref(), &base);
    if let Some(previous) = &mut retry {
        let _ = previous.narrow(push.root, &fleet_home, &base, &head, s.reuse_age_s, &mut units, &mut said);
    }
    let memo = memo_at.as_deref().map(|p| job::read_seconds(p, s.memo_bytes)).unwrap_or_default();
    let names: Vec<String> = job::launch_order(&units, &memo).into_iter().map(|u| u.name.clone()).collect();
    let order: Vec<&Unit> = names.iter().filter_map(|n| units.iter().find(|u| &u.name == n)).collect();
    let now = job::now();
    let (priority, holder) = rung_priority(push, s, now);
    if let Some(ref h) = holder {
        said.note(format!(
            "LEASE PUSH: {h} holds the BNW lease, so this rung's jobs queue in the land gate's class {} (push.lease_gate_priority)",
            priority.as_deref().unwrap_or("default")
        ));
    }
    let blocks = if push.land || holder.is_some() { rung_blocks(push, s, now) } else { None };
    if let Some(ref b) = blocks {
        said.note(format!("BLOCKED WAIT {b}: ready tips waiting on this rung, declared to fab as serves.blocks (push.tests_declare_blocks)"));
    }
    let s = &RungSettings { run_priority: priority, run_serves_blocks: blocks, ..s.clone() };
    let rung_memo = job::parse_memo_rows(&memo);
    let split_units = job::split_units_from_memo(&memo);
    let job_cores = super::rung::rung_cores_with_split(
        s.cores,
        s.cores_min,
        s.cores_follow,
        &names,
        &split_units,
        &rung_memo,
        s.memo_age_s as f64,
        now,
    );
    let audits = order.iter().any(|u| u.audit);
    let wall = if push.land && audits { s.budget_s.max(s.audits_budget_s) } else { s.budget_s };
    let quiet_cores = s.cores.min(super::rung::QUIET_CORES);
    let planned_parts = super::rung::plan_rung_parts(
        &names,
        &s.quiet_units,
        &split_units,
        &rung_memo,
        s.memo_age_s as f64,
        s.cores,
        s.cores_min,
        s.cores_follow,
        s.budget_s as f64,
        s.parts_max,
        s.quiet_speed_share,
        now,
        || job::fab_free_slots(&s.fab, push.root, job_cores),
        || job::fab_free_slots(&s.fab, push.root, quiet_cores),
    );
    let quiet_count = planned_parts.iter().filter(|p| p.quiet).count();
    let packed_units: usize = planned_parts.iter().filter(|p| !p.quiet).map(|p| p.part.modules.len()).sum();
    if quiet_count > 0 && packed_units > 0 {
        let timing: Vec<&str> = planned_parts
            .iter()
            .filter(|p| p.quiet)
            .flat_map(|p| p.part.modules.iter().map(String::as_str))
            .collect();
        said.note(format!(
            "QUIET PART: {} FLEET_TEST_QUIET module(s) run in {quiet_count} job(s) of their own, each asking a quiet node; the other {packed_units} pack by grant x core speed: {}",
            timing.len(),
            timing.join(" ")
        ));
    }
    // gen3 74cba97cd872: a land train's rung jobs ask push.train_min_core_speed; a lane's proof stays unrestricted.
    let floor = if push.land { train_floor(s, push.train) } else { None };
    if let Some(floor) = floor {
        said.note(format!(
            "TRAIN FLOOR: this land train's rung jobs ask a node of core speed {} or more ({TRAIN_SPEED_KEY}; fabd relaxes it after node.floor_patience_s)",
            job::speed_words(floor)
        ));
    }
    // gen3 say(): the clock lines the jobs' clients print (RUNNING, PUSH-REPLACED) ride the hook's stderr, the push's own
    // stream, as they arrive: the lander reads them there for its push wall (land/lander.py _push, gen3 8bbbad8e4c6b).
    let mut relay = |line: &str| {
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), "{line}");
    };
    let start = std::time::Instant::now();
    let ran = job::run_parts(
        push.root,
        &head,
        &tree,
        &base,
        &order,
        &planned_parts,
        &split_units,
        &rung_memo,
        job_cores,
        s,
        floor,
        Duration::from_secs(wall),
        now,
        &mut relay,
    );
    if let Some(cap) = memo_at.as_deref() {
        job::keep_seconds(cap, &job::measured(&ran.parts), s.memo_age_s, s.memo_bytes, now);
    }
    let kept = retry.as_ref().map_or(0, retry::Retry::kept_count);
    if kept > 0 && !retry::complete(&ran, &order) {
        if ran.rc.is_none() {
            said.note(format!("{BUDGET_ENDED} retry"));
        }
        said.note("REFUSED: incomplete retry, not every remaining module ran; repeat the full selection");
        return said.end(1);
    }
    if !ran.started() {
        let text = ran.text();
        if ran.rc.is_none() {
            said.note(format!("{BUDGET_ENDED} every module"));
            return unchecked(said, push, s, "total test budget expired before any module finished", None, &head);
        }
        let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        if NOT_THE_TREE.iter().any(|w| text.contains(w)) {
            let why = "this checkout is not the pushed tree (dirty, untracked or another commit), so no job can carry it";
            return unchecked(said, push, s, why, Some(CASE_NOT_THE_TREE), &head);
        }
        let refused: BTreeSet<&str> = lines.iter().copied().filter(|l| CLIENT_ARGS.iter().any(|w| l.contains(w))).collect();
        let rc = ran.rc.map_or("None".to_owned(), |c| c.to_string());
        if push.land && !refused.is_empty() {
            let why = format!("the test job never started (client exit {rc}: {})", tail(&refused.into_iter().collect::<Vec<_>>().join(" | "), 400));
            return unchecked(said, push, s, &why, Some(CASE_CLIENT_ARGS), &head);
        }
        let last: Vec<&str> = lines.iter().rev().take(3).rev().copied().collect();
        let why = format!("the test job never started (client exit {rc}: {})", tail(&last.join(" | "), 400));
        return unchecked(said, push, s, &why, None, &head);
    }
    let rows: BTreeMap<String, Receipt> = ran.parts.iter().filter(|p| p.side == "tip" && p.attempt == 0)
        .filter_map(|p| { let r = p.receipt(); (p.rc.is_some() || !r.reds().is_empty()).then(|| (p.unit.clone(), r)) }).collect();
    let red: Vec<&Unit> = order.iter().copied().filter(|u| rows.get(&u.name).is_some_and(|r| !r.reds().is_empty())).collect();
    let absent: BTreeSet<String> = red.iter().filter(|u| !select::present_at(push.root, &base, u, bound)).map(|u| u.name.clone()).collect();
    let absent_tip: BTreeSet<String> = red.iter().filter(|u| absent.contains(&u.name) && !select::present_at(push.root, &head, u, bound)).map(|u| u.name.clone()).collect();
    // A red whose target neither side holds is UNPROVEN (judge): no rerun alone or main comparison can say more of it.
    let asked: Vec<&Unit> = red.iter().copied().filter(|u| !absent_tip.contains(&u.name)).collect();
    let mut answers = judge::Answers::default();
    if !asked.is_empty() {
        let tries = s.reruns;
        let wide_env = std::env::var(piecefork::WIDE_ENV).ok();
        let ans_cores = job::answer_job_cores(&asked, s, wide_env.as_deref());
        let answered = job::run(push.root, &head, &tree, &base, "answer", &asked, ans_cores, &RungSettings { reruns: tries, ..s.clone() }, floor, Duration::from_secs(s.answer_s.max(wall)), &mut relay);
        answers = answered.answers();
    }
    let verdict = judge(&rows, &answers, &absent, &absent_tip);
    for (unit, why) in &verdict.unproven {
        said.note(format!("UNPROVEN {unit}: {why} (base {base}); the push proceeds unproven by it"));
    }
    let rows: BTreeMap<String, Receipt> = rows.into_iter().filter(|(u, _)| !verdict.unproven.contains_key(u)).collect();
    let red: Vec<&Unit> = red.into_iter().filter(|u| !verdict.unproven.contains_key(&u.name)).collect();
    // The meter records the dispatched module plan, not a receipt. The audit is never
    // reusable and an undone change can add targets, so count after selecting the delta.
    if let Some(common) = memo_at.as_deref().and_then(Path::parent) {
        let rerun = order.iter().filter(|u| !u.audit).count();
        let id = ran.text().lines().take_while(|l| !l.starts_with("PUSH-BEGIN "))
            .find(|l| super::lander::rung_running(l)).and_then(|l| l.strip_prefix("fab: job "))
            .and_then(|s| s.split_once(':')).map_or("", |(id, _)| id);
        let counter = serde_json::json!({"at": now, "base": base, "head": head, "job": id,
            "outcome": if kept == 0 { "ran" } else { "partial" }, "selected": rerun + kept,
            "rerun": rerun, "rung_s": start.elapsed().as_secs_f64()});
        if let Err(why) = super::lander::meter::record_rung(common, &counter) {
            said.note(format!("reuse counter unavailable: {why}"));
        }
    }
    for (unit, tests) in &verdict.inherited_by_unit() {
        said.note(format!("INHERITED {unit} (red on base {base}): push proceeds; {}", tests.join(" ")));
    }
    let mut unanswered = verdict.unanswered.clone();
    for unit in &verdict.unread {
        unanswered.insert(unit.clone(), "the answer job wrote no receipt for it".into());
    }
    for (unit, why) in &unanswered {
        said.note(format!("RED NOT ANSWERED: {unit}: {why}"));
    }
    if !verdict.caused.is_empty() {
        if let Some(retry) = retry {
            let _ = retry.keep(push.root, &fleet_home, s, &base, &head, &tree, &ran, &order);
        }
        for (test, why) in &verdict.caused {
            said.note(format!("CAUSED {test} ({why} {base}): push refused"));
        }
        let caused: Vec<_> = red.iter().copied().filter(|u| verdict.caused.keys().any(|t| judge::of_unit(t, &u.name))).collect();
        for unit in &caused {
            said.note(format!("REPRODUCE on a node: {} test --repo {} -- {}", s.fab, push.root.display(), job::command_of(unit, &base, s).join(" ")));
        }
        let held: Vec<&str> = verdict.caused.keys().map(String::as_str).collect();
        let clause = retry::culprit_clause(push.root, &base, &head, &caused).unwrap_or_default();
        said.note(format!("REFUSED: NEW RED, failed again alone: {}{clause}", held.join(" ")));
        return said.end(1);
    }
    if !unanswered.is_empty() {
        let names: Vec<&str> = unanswered.keys().map(String::as_str).collect();
        if push.land {
            said.note(format!(
                "REFUSED: RED UNANSWERED, no rerun alone or main comparison finished, so the push holds: {}; `fleet land` again asks them, and a red the keeper lists holds nothing",
                names.join(" ")
            ));
            return said.end(1);
        }
        said.note(format!("LEFT TO THE KEEPER, red with no answer from main inside the budget and push.red_answer_s: {}", names.join(" ")));
    }
    let left: Vec<&str> = order.iter().filter(|u| !rows.contains_key(&u.name) && !verdict.unproven.contains_key(&u.name)).map(|u| u.name.as_str()).collect();
    if !left.is_empty() {
        said.note(format!("LEFT TO THE KEEPER, past the budget, no hand rerun owed; UNKNOWN/pending is not coverage: {}", left.join(" ")));
    }
    let (tests, skipped) = rows.values().fold((0, 0), |(t, k), r| (t + r.passed + r.failed.len(), k + r.skipped));
    if rows.is_empty() && !verdict.unproven.is_empty() && left.is_empty() {
        said.note(format!("UNPROVEN: no test proves or refuses this change ({}); tree {tree}", verdict.unproven.keys().cloned().collect::<Vec<_>>().join(" ")));
        return said.end(0);
    }
    if rows.is_empty() || (tests == 0 && red.is_empty()) {
        let why = if rows.is_empty() { "no module reported an executed test" } else { "no readable, nonempty executed test" };
        return unchecked(said, push, s, why, None, &head);
    }
    let green: Vec<&str> = rows.iter().filter(|(_, r)| r.reds().is_empty() && r.passed > 0).map(|(u, _)| u.as_str()).collect();
    if !green.is_empty() {
        said.note(format!("EXECUTED GREEN: {}", green.join(" ")));
    }
    let audits_run = order.iter().filter(|u| u.audit && rows.contains_key(&u.name)).count();
    let reds: usize = rows.values().map(|r| r.reds().len()).sum();
    if reds > 0 || !left.is_empty() {
        said.note(format!(
            "NO NEW RED: {tests} tests, {skipped} skipped, {reds} red, {} modules left to the keeper, {audits_run} tree audits run; tree {tree}",
            left.len()
        ));
    } else {
        said.note(format!("PASS: {tests} tests, {skipped} skipped, {audits_run} tree audits run; tree {tree}"));
    }
    said.end(0)
}

/// gen3 _push_tests' declared-gate step and run_declared, before any selection: `Ok` hands the push on to the selection
/// (no declaration, a tree the base already holds, or a repository whose trusted `land.gate_cmd` is its proof), `Err` is
/// the rung's answer. A land of a declared tree stands on the native gate authority alone (gate_reuse::qualifying_receipt):
/// the receipt is command authority only, so no per-test coverage, red pardon or TESTS_PASSED is inferred here.
fn declared(mut said: Said, push: &Push<'_>, head: &str, base: &str, tree: &str, s: &RungSettings, bound: Duration) -> Result<Said, Said> {
    // The one cheap question every push asks first: a tree with no gate.json reads no policy and no declaration here.
    if matches!(gate_reuse::holds_declaration(push.root, tree, bound), Ok(false)) {
        return Ok(said);
    }
    let base_tree = git::run(push.root, &["rev-parse", "--verify", "-q", &format!("{base}^{{tree}}")], bound, &gate_reuse::PINNED_GIT);
    if base_tree.ok() && git::py_strip(&base_tree.out) == tree {
        return Ok(said); // the base's own tree: nothing to prove, and the selection says so
    }
    let shown = git::run(push.root, &["rev-parse", "--show-toplevel"], bound, &[]);
    let work = git::py_strip(&shown.out).to_owned();
    if !shown.ok() || work.is_empty() {
        said.note("REFUSED: declared gate checkout does not resolve");
        return Err(said.end(1));
    }
    let top = PathBuf::from(work);
    let (fleet_home, fab_home) = homes(s);
    // A PROJECT WHOSE PROOF IS ONE TRUSTED COMMAND (land.gate_cmd): read from the fab home's project settings, never from
    // the pushed tree, and before the tree's own gate.json is asked, so a tip cannot name its proof.
    match repogate::policy(&top, &fleet_home, &fab_home) {
        Ok(Some(gate)) => {
            said.note(format!(
                "DECLARED GATE NOT ASKED: this repository's proof is its trusted land.gate_cmd (project {}), which the land runs before its push",
                gate.project
            ));
            return Ok(said);
        }
        Ok(None) => {}
        Err(why) if push.land => {
            said.note(format!("REFUSED: GATE POLICY UNREADABLE: {why}; nothing was pushed, and no other proof stands in for it"));
            return Err(said.end(1));
        }
        Err(why) => return Err(unchecked(said, push, s, &format!("this repository's gate policy does not read ({why})"), None, head)),
    }
    // Only now, past the trusted gate's precedence, is the tree's own declaration read: a tip cannot name its proof, and a
    // repository whose proof is its land.gate_cmd is never refused for its gate.json.
    let command = match gate_reuse::declared_gate(push.root, tree, bound) {
        Ok(Some(command)) => command,
        Ok(None) => return Ok(said),
        Err(why) => {
            said.note(format!("REFUSED: {why}"));
            return Err(said.end(1));
        }
    };
    if !push.land {
        let why = format!("the project declares its own gate command ({}), which this rung does not run", command.join(" "));
        return Err(unchecked(said, push, s, &why, None, head));
    }
    match gate_reuse::qualifying_receipt(&top, head, tree, &fleet_home, &fab_home, bound) {
        Ok(gate_reuse::Qualified::Whole(row)) => {
            let id = row.get("id").and_then(Value::as_str).unwrap_or("?");
            said.note(format!("WHOLE_COMMAND_SUCCEEDED: declared gate receipt gate:{id}; tree {tree}; test_execution: not-observed"));
            Err(said.end(0))
        }
        Ok(gate_reuse::Qualified::Shards(stood)) => {
            let each: Vec<String> = stood.iter().map(|(shard, id)| format!("{shard}=gate:{id}")).collect();
            said.note(format!(
                "WHOLE_COMMAND_SUCCEEDED: declared gate shard receipts {}; every declared shard green at tree {tree}'s inputs; test_execution: not-observed",
                each.join(" ")
            ));
            Err(said.end(0))
        }
        Err(why) => {
            said.note(format!("REFUSED: declared gate receipt: {why}; run `fab gate` before landing"));
            Err(said.end(1))
        }
    }
}

/// The last `n` characters of `text` (gen3's `[-400:]`).
fn tail(text: &str, n: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(n)).collect()
}

/// gen3 _push_tests `unchecked`: a push that ran no test, answered by its case's setting. Every `refuse` exits non-zero so
/// git sends nothing; `keeper` and `allow` say NOT CHECKED and exit 0, naming the key that decided. A land says its
/// ZERO RUN line (the lander reads it into its row). A client that refused the rung's own arguments refuses a land
/// whatever the answer says (gen3 36fc2e2e11).
fn unchecked(mut said: Said, push: &Push<'_>, s: &RungSettings, why: &str, case: Option<&str>, head: &str) -> Said {
    let (key, answer) = if case == Some(CASE_NOT_THE_TREE) {
        (NOT_THE_TREE_KEY, s.not_the_tree.as_str())
    } else if push.land {
        (ZERO_RUN, s.zero_run.as_str())
    } else {
        (PLAIN_UNCHECKED, s.plain_unchecked.as_str())
    };
    if case == Some(CASE_CLIENT_ARGS) {
        said.note(format!("ZERO RUN {CASE_CLIENT_ARGS} {key}={ZERO_RUN_REFUSE}"));
        said.note(format!(
            "REFUSED: THE FAB CLIENT REFUSED THE RUNG'S OWN ARGUMENTS, NOTHING RAN: {why}; a usage error is the rung's defect, never left to the keeper whatever {key} says ({answer}); cure the client or the rung's command line and `fleet land` again"
        ));
        return said.end(1);
    }
    if push.land {
        said.note(format!("ZERO RUN {} {key}={answer}", case.unwrap_or("unchecked")));
    }
    if answer == ZERO_RUN_REFUSE {
        let h12 = git::short(head);
        if case == Some(CASE_NOT_THE_TREE) {
            said.note(format!("REFUSED: NOT THE PUSHED TREE, NOTHING RAN: {why}; {key}={answer} holds it. Push again from a clean checkout of {h12} (`git worktree add --detach DIR {h12}`, push from DIR), and commit nothing in this worktree while a push runs"));
        } else if push.land {
            said.note(format!("REFUSED: NOTHING RAN, so this land does not pass: {why}; {key}={ZERO_RUN_REFUSE} holds it (a tree whose keeper judges every land sets {ZERO_RUN_KEEPER})"));
        } else {
            said.note(format!("REFUSED: NOTHING RAN, so this plain push does not pass: {why}; {key}={answer} holds it (allow leaves it to the keeper)"));
        }
        return said.end(1);
    }
    said.note(format!("NOT CHECKED: {why}; keeper judges afterward ({key}={answer})"));
    said.end(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::land::lander::{project_root, repo_state_dir, train_root, LEDGER};
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    const STUB_FAB: &str = r#"#!/bin/bash
{ printf '%s' "$*" | tr '\n' ' '; echo; } >>"@ROOT@/fab-runs"
repo= ref=; shift
while [ $# -gt 0 ]; do
  case $1 in
    --) shift; break;;
    --isolated-home|--cancel-on-exit) shift;;
    --repo) repo=$2; shift 2;;
    --ref) ref=$2; shift 2;;
    *) shift 2;;
  esac
done
d=$(mktemp -d "@ROOT@/job.XXXXXX")
git clone -q --shared "$repo" "$d/w" && git -C "$d/w" checkout -q --detach "$ref" && cd "$d/w" && exec "$@"
"#;

    const STUB_RUNNER: &str = r#"#!/bin/bash
echo "test ok_case ... ok"
echo "test result: ok. 1 passed; 0 failed; 0 ignored"
"#;

    fn git_sh(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf, String, String) {
        let tmp = std::env::temp_dir().join(format!("pt-d11-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let root = std::fs::canonicalize(&tmp).unwrap();
        let work = root.join("work");
        let fleet = root.join("fleet");
        let fab = root.join("fab");
        std::fs::create_dir_all(work.join("rust/crates/c1/src")).unwrap();
        std::fs::create_dir_all(work.join("checks")).unwrap();
        std::fs::create_dir_all(fleet.join("_global")).unwrap();
        std::fs::create_dir_all(fab.join("_global")).unwrap();
        std::fs::write(work.join("rust/crates/c1/Cargo.toml"), "[package]\nname = \"c1\"\n").unwrap();
        std::fs::write(work.join("rust/crates/c1/src/lib.rs"), "pub fn one() {}\n").unwrap();
        std::fs::write(work.join("checks/run"), "#!/bin/sh\necho \"checks: all ok\"\n").unwrap();
        std::fs::set_permissions(work.join("checks/run"), std::fs::Permissions::from_mode(0o755)).unwrap();
        git_sh(&work, &["init", "-q", "-b", "main"]);
        git_sh(&work, &["add", "."]);
        git_sh(&work, &["commit", "-q", "-m", "base"]);
        let base = git_sh(&work, &["rev-parse", "HEAD"]);
        std::fs::write(work.join("rust/crates/c1/src/lib.rs"), "pub fn one() -> i32 { 1 }\n").unwrap();
        git_sh(&work, &["add", "."]);
        git_sh(&work, &["commit", "-q", "-m", "tip"]);
        let head = git_sh(&work, &["rev-parse", "HEAD"]);

        let fab_bin = root.join("fab-stub");
        std::fs::write(&fab_bin, STUB_FAB.replace("@ROOT@", &root.to_string_lossy())).unwrap();
        std::fs::set_permissions(&fab_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runner_bin = root.join("runner-stub");
        std::fs::write(&runner_bin, STUB_RUNNER).unwrap();
        std::fs::set_permissions(&runner_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        (root, work, fleet, fab, base, head)
    }

    fn settings_for(root: &Path, fab: &Path, at: f64) -> RungSettings {
        let mut s = RungSettings::read(fab, at);
        s.fab = root.join("fab-stub").to_string_lossy().into_owned();
        s.runner = vec![root.join("runner-stub").to_string_lossy().into_owned()];
        s
    }

    fn last_fab_line(root: &Path) -> String {
        let raw = std::fs::read_to_string(root.join("fab-runs")).unwrap_or_default();
        raw.lines().last().unwrap_or("").to_owned()
    }

    struct EnvGuard(Vec<(&'static str, Option<String>)>);
    impl EnvGuard {
        #[allow(clippy::disallowed_methods, reason = "owed (env census 12-08): mutates this process's environment under ENV_LOCK for push_tests, which reads FLEET_HOME/FAB_HOME/FLEET_CHAT_NAME with no env seam; restored on drop")]
        fn set(vars: &[(&'static str, Option<&str>)]) -> Self {
            let mut prev = Vec::new();
            for &(k, v) in vars {
                prev.push((k, std::env::var(k).ok()));
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
            Self(prev)
        }
    }
    impl Drop for EnvGuard {
        #[allow(clippy::disallowed_methods, reason = "owed (env census 12-08): mutates this process's environment under ENV_LOCK for push_tests, which reads FLEET_HOME/FAB_HOME/FLEET_CHAT_NAME with no env seam; restored on drop")]
        fn drop(&mut self) {
            for (k, v) in self.0.drain(..) {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    fn a_plain_push_by_the_bnw_lease_holder_runs_its_rung_in_the_land_gate_class() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let (root, work, fleet, fab, base, head) = fixture("lease-prio");
        let refs = format!("refs/heads/main {head} refs/heads/main {base}\n");
        let now = job::now();
        std::fs::write(
            fleet.join("_global/settings.json"),
            serde_json::to_string(&json!({
                "land.bnw_lease": "seat=fixer-1; fix=d11; granted_by=owner; expires=2099-01-01T00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();

        let _env = EnvGuard::set(&[
            ("FLEET_HOME", Some(fleet.to_str().unwrap())),
            ("FAB_HOME", Some(fab.to_str().unwrap())),
            ("FLEET_CHAT_NAME", Some("fixer-1")),
        ]);

        // Lease holder's plain push runs in land gate's class (default "p0").
        let s = settings_for(&root, &fab, now);
        let said = push_tests(&Push { root: &work, trunk_ref: "refs/heads/main", land: false, train: false }, &refs, &s);
        assert_eq!(said.rc, 0, "lease push failed: {:?}", said.lines);
        let line = last_fab_line(&root);
        assert!(line.contains("--priority p0"), "lease holder plain push must pass --priority p0: {line}");
        assert!(
            said.lines.iter().any(|l| l.contains("LEASE PUSH: fixer-1 holds the BNW lease")),
            "expected LEASE PUSH note: {:?}",
            said.lines
        );

        // Turning push.lease_gate_priority off keeps advisory default (no --priority).
        std::fs::write(
            fab.join("_global/settings.json"),
            serde_json::to_string(&json!({"push.lease_gate_priority": false})).unwrap(),
        )
        .unwrap();
        let s_off = settings_for(&root, &fab, now);
        let said_off = push_tests(&Push { root: &work, trunk_ref: "refs/heads/main", land: false, train: false }, &refs, &s_off);
        assert_eq!(said_off.rc, 0);
        let line_off = last_fab_line(&root);
        assert!(!line_off.contains("--priority"), "off setting must omit --priority: {line_off}");

        // Another seat's plain push never takes gate priority even with setting on.
        std::fs::write(
            fab.join("_global/settings.json"),
            serde_json::to_string(&json!({"push.lease_gate_priority": true})).unwrap(),
        )
        .unwrap();
        let _other = EnvGuard::set(&[("FLEET_CHAT_NAME", Some("other-seat"))]);
        let s_other = settings_for(&root, &fab, now);
        let _ = push_tests(&Push { root: &work, trunk_ref: "refs/heads/main", land: false, train: false }, &refs, &s_other);
        let line_other = last_fab_line(&root);
        assert!(!line_other.contains("--priority"), "non-holder plain push must omit --priority: {line_other}");

        // Land push takes push.gate_priority unless set to "default".
        let _ = push_tests(&Push { root: &work, trunk_ref: "refs/heads/main", land: true, train: false }, &refs, &s_other);
        assert!(last_fab_line(&root).contains("--priority p0"), "land push must pass --priority p0");
        std::fs::write(
            fab.join("_global/settings.json"),
            serde_json::to_string(&json!({"push.gate_priority": "default"})).unwrap(),
        )
        .unwrap();
        let s_default = settings_for(&root, &fab, now);
        let _ = push_tests(&Push { root: &work, trunk_ref: "refs/heads/main", land: true, train: false }, &refs, &s_default);
        assert!(!last_fab_line(&root).contains("--priority"), "push.gate_priority=default must omit --priority");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate_priority_matches_catalog_default_choices_and_default_omits_flag() {
        let def = RungSettings::default();
        assert_eq!(def.gate_priority, "p0", "catalog default for push.gate_priority is p0");
        assert_eq!(gate_priority(&def).as_deref(), Some("p0"));

        let tmp = std::env::temp_dir().join(format!("pt-gate-prio-choices-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("_global")).unwrap();
        let now = job::now();

        for valid in ["p0", "normal", "background", "default"] {
            std::fs::write(
                tmp.join("_global/settings.json"),
                serde_json::to_string(&json!({"push.gate_priority": valid})).unwrap(),
            )
            .unwrap();
            let s = RungSettings::read(&tmp, now);
            assert_eq!(s.gate_priority, valid, "catalog choice {valid} must be accepted");
            let expected = (valid != "default").then(|| valid.to_owned());
            assert_eq!(gate_priority(&s), expected, "gate_priority({valid}) must match catalog semantics");
        }

        for invalid in ["gate", "keep", "high", "low"] {
            std::fs::write(
                tmp.join("_global/settings.json"),
                serde_json::to_string(&json!({"push.gate_priority": invalid})).unwrap(),
            )
            .unwrap();
            let s = RungSettings::read(&tmp, now);
            assert_eq!(s.gate_priority, "p0", "non-catalog value {invalid} must fall back to default p0");
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_land_and_lease_rung_declare_blocked_ready_tips_when_enabled() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let (root, work, fleet, fab, base, head) = fixture("declare-blocks");
        let refs = format!("refs/heads/main {head} refs/heads/main {base}\n");
        let now = job::now();
        let t1 = (now - 300.0).floor();
        let t2 = (now - 100.0).floor();
        let expected_mean = (t1 + t2) / 2.0;
        let expected_flag = format!("--serves blocks=2@{expected_mean:.3}");

        std::fs::write(
            fleet.join("_global/settings.json"),
            serde_json::to_string(&json!({
                "land.bnw_lease": "seat=fixer-1; fix=d11; granted_by=owner; expires=2099-01-01T00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();

        let state_dir = repo_state_dir(&fab, &train_root(&project_root(&work), &fleet))
            .join(".state")
            .join("landfast");
        std::fs::create_dir_all(&state_dir).unwrap();
        let rows = [
            json!({"kind": "land", "apply": true, "ts": t1, "lane": "lane/a", "tip": "1111111111111111111111111111111111111111", "outcome": "refused:busy", "trunk_ref": "refs/heads/main"}),
            json!({"kind": "land", "apply": true, "ts": t2, "lane": "lane/b", "tip": "2222222222222222222222222222222222222222", "outcome": "refused:busy", "trunk_ref": "refs/heads/main"}),
        ];
        let body: String = rows.iter().map(|r| format!("{}\n", serde_json::to_string(r).unwrap())).collect();
        std::fs::write(state_dir.join(LEDGER), body).unwrap();

        let _env = EnvGuard::set(&[
            ("FLEET_HOME", Some(fleet.to_str().unwrap())),
            ("FAB_HOME", Some(fab.to_str().unwrap())),
            ("FLEET_CHAT_NAME", Some("fixer-1")),
        ]);

        // Default off: declares nothing.
        let s_off = settings_for(&root, &fab, now);
        let said_off = push_tests(&Push { root: &work, trunk_ref: "refs/heads/main", land: true, train: false }, &refs, &s_off);
        assert_eq!(said_off.rc, 0);
        let line_off = last_fab_line(&root);
        assert!(!line_off.contains("--serves"), "default off must not declare serves.blocks: {line_off}");

        // Enabled: land rung declares serves.blocks=2@<mean>.
        std::fs::write(
            fab.join("_global/settings.json"),
            serde_json::to_string(&json!({"push.tests_declare_blocks": true})).unwrap(),
        )
        .unwrap();
        let s_on = settings_for(&root, &fab, now);
        let said_on = push_tests(&Push { root: &work, trunk_ref: "refs/heads/main", land: true, train: false }, &refs, &s_on);
        assert_eq!(said_on.rc, 0, "land rung failed: {:?}", said_on.lines);
        let line_on = last_fab_line(&root);
        assert!(line_on.contains(&expected_flag), "land rung must declare {expected_flag}: {line_on}");
        assert!(
            said_on.lines.iter().any(|l| l.contains("BLOCKED WAIT 2@")),
            "expected BLOCKED WAIT note: {:?}",
            said_on.lines
        );

        // Lease holder plain push also declares serves.blocks.
        let said_lease = push_tests(&Push { root: &work, trunk_ref: "refs/heads/main", land: false, train: false }, &refs, &s_on);
        assert_eq!(said_lease.rc, 0);
        let line_lease = last_fab_line(&root);
        assert!(line_lease.contains(&expected_flag), "lease holder push must declare {expected_flag}: {line_lease}");

        // Non-holder plain push does NOT declare serves.blocks.
        let _other = EnvGuard::set(&[("FLEET_CHAT_NAME", Some("other-seat"))]);
        let _ = push_tests(&Push { root: &work, trunk_ref: "refs/heads/main", land: false, train: false }, &refs, &s_on);
        let line_other = last_fab_line(&root);
        assert!(!line_other.contains("--serves"), "non-holder plain push must not declare serves.blocks: {line_other}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
