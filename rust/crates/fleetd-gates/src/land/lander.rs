//! Duty 4: `fleet land` and `fleet land --apply` served by the resident land service (gen3 land/lander.py `land`/`_land`).
//!
//! What a user sees is gen3's (DECISIONS 12-03 8:40am PT, GEN3 RUN IS THE SPEC): the lines, the exit codes and the land
//! record (`<fab home>/<project>/.state/landfast/land_runs.jsonl`), with expected values from gen3's own run on fixture
//! state (blackbox/04-gates-land-judge/contract). How it is built is not gen3's (DECISIONS 12-03 12:35pm PT): the land runs
//! inside the resident as a function call, git is read through each repository's long-lived helpers (`super::git`), and
//! one destination is driven by one station at a time (its `Line` of applied lands and its turn), whose gate is the one push that carries the
//! repository's pre-push hook. gen3 ran that hook up to five times for one solo land (its proof cascade, the oracle's
//! green scenario, fab job_e0eebb845ecc61f0953edd6d): here it runs once per push, and the cascade's lines are gone
//! (ledger/divergences.jsonl land-gate-once).
//!
//! Not in this slice, each a pending duty 4 row and named in ledger/divergences.jsonl land-slice-1-guards: the red cap,
//! freeze, fix door, cure claim, lease, held refs, scale-bar pins, cargo lock check, revert memory, receipts, effect
//! cell, the fabd route, and the after-land report past the LANDED line. A batch's train of several lanes is lander/batch.rs.

use super::git::{self, is_oid, short, Repo};
use super::ports::{LaneReceipts, RoomPost, TaskDoor};
use fleetd_infra::tail::StatKey;
use fleetd_infra::text::repr as py_repr;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod batch;
mod check;
mod check_guards;
mod conflict;
pub mod derived;
mod effectcell;
pub(crate) mod github_pr;
mod homework;
pub mod meter;
mod onmain;
pub mod readycost;
pub mod cureproof;
pub(crate) mod redcap;
pub(crate) mod redread;
pub(crate) mod repogate;
pub(crate) mod revert;
mod revert_books;
mod shared_ff;
mod width;
mod withdraw;
#[cfg(debug_assertions)]
#[path = "../../tests/support/github_pr_clock.rs"]
mod github_pr_clock;
#[cfg(not(debug_assertions))]
mod github_pr_clock {
    use std::time::{Duration, Instant};
    pub(super) struct PrWaitClock(Instant);
    impl PrWaitClock {
        pub(super) fn new(timeout: Duration) -> Self { Self(Instant::now() + timeout) }
        pub(super) fn mark_poll(&self) -> u64 { 0 }
        pub(super) fn expired(&self) -> bool { Instant::now() >= self.0 }
        pub(super) fn wait_step(&mut self, poll: Duration, _seen: u64) {
            std::thread::sleep(poll.min(self.0.saturating_duration_since(Instant::now())));
        }
    }
}
pub use batch::{Batch, BatchMember};
pub use check::GUARDS as CHECK_GUARDS;
pub use conflict::{Tell, LATCH};
pub use onmain::OnMain;
pub use revert::Revert;
pub use withdraw::Withdraw;

pub const RC_OK: i32 = 0;
pub const RC_REFUSED: i32 = 1;
pub const RC_USAGE: i32 = 2;

/// gen3 land/lander.py VERSION, GEN, LEDGER: the record's version, the generation that wrote it, and its file.
const VERSION: i64 = 1;
const GEN: i64 = 5;
pub(crate) const LEDGER: &str = "land_runs.jsonl";
/// gen3 land/lander.py TEST_RUNG_CALL: a pre-push hook that runs the push-tests rung names one of these.
/// The rail pre-push (fleetd-gates commitguard hooks.rs `rail_pre_push`) runs the native rung as `"$native_fleetd" commit-guard push-tests`.
const TEST_RUNG_CALLS: [&str; 4] = ["land/pushhook/cli.py", "fab_run_rung push-tests", r#"| "$fleetd" land-door push-hook push-tests)"#, r#""$native_fleetd" commit-guard push-tests"#];
/// gen3 land/pushtrain.py ALREADY_LANDED: the reason a queued ticket leaves the line when its tip is already on trunk.
const ALREADY_LANDED: &str = "already landed";

/// One read of the override: the file's (modification time, length) when it was read, the next timed write's deadline
/// (past it the read no longer stands, though the file is unchanged), and the settings it gave.
type ReadSettings = (Option<(SystemTime, u64)>, Option<f64>, Settings);

/// The settings the land reads (gen3 fleetd/fab-defaults.json keys and defaults; gen5's own keys are named here).
#[derive(Clone, Debug)]
pub struct Settings {
    /// `land.fast.trunk_move_retries` (gen3, 2): pushes again after the trunk moved under the push.
    pub retries: u32,
    /// `land.run.push_timeout_s` (gen3, 600): the push's own wall, its hook included, counted from the hook's first line
    /// saying its gate job has a node; and the destination read's bound.
    pub push_timeout: Duration,
    /// `land.run.push_queue_s` (gen3, 3600): how long a push may wait for that line before the land refuses, naming the
    /// queue and never the tests; never tighter than `land.run.push_timeout_s`.
    pub push_queue: Duration,
    /// `land.git_walk_max` (gen5, 200000): the most commits one ancestry question walks before it says UNKNOWN.
    pub walk_max: usize,
    /// `land.range_merges_max` (gen5, gen3 land/pushhook/landmerge.py RANGE_MERGES_MAX, 64): the most merges one push's
    /// first-parent range is walked one by one for in the push-land guard (`lander/check_guards.rs` `check_push_land`,
    /// gen3 a5968d898259); a range past the bound is UNKNOWN, naming it, before any merge of it is walked.
    pub range_merges_max: usize,
    /// `land.git_clock_skew_s` (gen5, 86400): how much older than its target a commit may be before an ancestry walk
    /// stops following it (git's own date cut, for a history with no commit-graph).
    pub clock_skew: i64,
    /// `land.git_read_timeout_s` (gen5, 120): the bound on one worktree read or merge (gen3 land/lander.py _git's 120 s).
    pub git_timeout: Duration,
    /// gen3 land/reads.py SAID_CHARS (2000): the most characters of git's own words a refusal quotes.
    pub said_chars: usize,
    /// gen3 land/lander.py HOOK_WAS_CLIP (300): the most characters of the hook's last line a push the lander ended names.
    pub hook_was_chars: usize,
    /// `land.held_refs` (gen3, []): the refs whose history enters main only as one reviewed pull (land/pushhook/heldrefs.py).
    pub held_refs: Vec<String>,
    /// `land.run.batch_proofs` (gen3, 4): the most gates one batch runs at once (the prefixes of a refused train).
    pub batch_proofs: usize,
    /// `land.run.budget_width_hold_s` (gen5-only, no gen3 peer): the seconds a budget-halved train width stands and caps the
    /// next driver's train (lander/width.rs; gen3's `apart` pairing carried no width, so this is gen5's own bound). Cleared
    /// sooner by the next green train the width capped.
    pub budget_width_hold_s: u64,
    /// `land.run.train_budget_width_floor` (gen3 d999f995edb7, default 1): the narrowest a land train's width halves to
    /// after its rung outran its budget (refused:budget, no member judged); each such refusal caps the next train at
    /// ceil(n/2) of its n lanes, never under this (lander/width.rs).
    pub train_budget_width_floor: u64,
    /// `land.run.train_budget_regrow` (gen3 d999f995edb7, default 2): how a width halved by a refused:budget train grows
    /// back — a train that LANDS at least as wide as the cap multiplies it by this; 0 lifts the cap at the first such
    /// landing (THE WIDTH IS THE QUEUE again). A narrower landing proves nothing of the cap and leaves it.
    pub train_budget_regrow: u64,
    /// `land.fast.conflict_delivery` (gen3, true): whether a land refused by a merge conflict is told to the lane's author
    /// (lander/conflict.rs).
    pub conflict_delivery: bool,
    /// `push.tests_accept_lane_receipts` (gen3, true): whether a land reads its lane's own green test runs; a NEW RED
    /// refusal names the homework only when it did (lander/homework.rs).
    pub lane_receipts: bool,
    /// `land.homework_items_named` (gen5, 5: gen3 pushtests.py ITEMS_NAMED): the unran reds a HOMEWORK line names.
    pub homework_items: usize,
    /// `land.homework_command` (gen5, gen3 HOMEWORK's focused selection): the command a HOMEWORK line asks the lane to run.
    pub homework_command: String,
    /// `land.homework_part_modules` (gen5, 500: gen3 HOMEWORK's "in parts of at most 500 modules", the round count under
    /// fabd's `operation.max_argv_items` 512 one module job's argv may carry): the part size a HOMEWORK line names.
    pub homework_part_modules: usize,
    /// `land.fabd_state_root` (gen5, empty: the front's FABD_STATE_ROOT, fabd's own binding): the fabd state root whose job
    /// records the land reads its lane receipts and its gate's CPU from (the front's `LaneReceipts` door). Neither bound,
    /// no record is read: a refusal says nothing of homework, and a landed row's `rung_cpu_s` stays UNKNOWN.
    pub fabd_root: Option<PathBuf>,
    /// `land.fabd_record_max_bytes` (gen5, 268435456): the bytes of finished job specs that door reads, newest first
    /// (every unfinished job besides), whatever the database file's size.
    pub fabd_record_max_bytes: u64,
    /// `push.tests_lane_receipts_scan` (gen3, 200): the newest jobs of the project a receipt is looked for among.
    pub receipts_scan: usize,
    /// `push.tests_reuse_max_age_s` (gen3, 3600): how old a green receipt may be and still stand reused (the same key
    /// pushtests.rs reads into `RungSettings::reuse_age_s`; here, the producer-side receipts discovery's window).
    pub reuse_max_age_s: u64,
    /// `land.receipts_runner` (gen5; gen3 pushtests.py `prefix`, `[python] + running` under its default runner): the runner
    /// words a receipt's command starts with; every word after them is a module.
    pub receipts_runner: Vec<String>,
    /// `land.custody.emit_main_debt` (gen3 ea9fad7de031, default false): emit `main_debt` on clean-merge untested reruns.
    pub emit_main_debt: bool,
    /// `land.run.effect_cell` (gen3, default false): compare-and-set effect receipts per `(ref, lane, head)`.
    pub effect_cell: bool,
    /// `land.run.effect_keep_days` (gen3, default 7): retention window in days for effect receipts.
    pub effect_keep_days: i64,
    /// `land.run.effect_infra_retries` (gen3 b5cd29299dbf, default 2): retryable infra refusals per binding before DECLINED.
    pub effect_infra_retries: u32,
    /// `land.queue_door` (gen5-only, "scripts/land"): the checkout-relative path of a repository's own land queue door. A
    /// checkout that carries it is landed through that door (`<door> --queue HEAD`), never by this service: `fleet land`
    /// and `fleet landproj` refuse it naming the door, before any land binding is asked (duty.rs). Empty: no checkout is.
    pub queue_door: String,
    /// `land.own_driver_remotes` (gen3 4c673172342a): `<remote>=<driver>` rows for repositories that land through their own driver.
    pub own_driver_remotes: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            retries: 2,
            push_timeout: Duration::from_secs(600),
            push_queue: Duration::from_secs(3600),
            walk_max: 200_000,
            range_merges_max: crate::land::pushhook::RANGE_MERGES_MAX,
            clock_skew: 86_400,
            git_timeout: Duration::from_secs(120),
            said_chars: 2000,
            hook_was_chars: 300,
            held_refs: Vec::new(),
            batch_proofs: 4,
            budget_width_hold_s: 3600,
            train_budget_width_floor: 1,
            train_budget_regrow: 2,
            conflict_delivery: true,
            lane_receipts: true,
            homework_items: 5,
            homework_command: homework::COMMAND.to_owned(),
            homework_part_modules: 500,
            fabd_root: None,
            fabd_record_max_bytes: 268_435_456,
            receipts_scan: 200,
            reuse_max_age_s: 3600,
            receipts_runner: ["python3.14", "-m", "tests"].iter().map(|w| (*w).to_owned()).collect(),
            emit_main_debt: false,
            effect_cell: false,
            effect_keep_days: 7,
            effect_infra_retries: 2,
            queue_door: QUEUE_DOOR.to_owned(),
            own_driver_remotes: vec![DEFAULT_OWN_DRIVER_REMOTE.to_owned()],
        }
    }
}

/// `land.own_driver_remotes`'s key and default (gen3 4c673172342a).
pub const OWN_DRIVER_KEY: &str = "land.own_driver_remotes";
const DEFAULT_OWN_DRIVER_REMOTE: &str = "https://github.com/akapug/fleet-gen5=scripts/land";

fn sh_quote_simple(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"@%_+=:,./-".contains(&b)) {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

/// `land.queue_door`'s key and default: gen5's own land path (scripts/land, its usage "run from your own clone of
/// fleet-gen5"); no gen3 or gen2 checkout carries it.
pub const QUEUE_DOOR_KEY: &str = "land.queue_door";
pub const QUEUE_DOOR: &str = "scripts/land";

/// A `land.queue_door` value the land takes: empty (off), or a relative path that stays inside the checkout.
fn queue_door_ok(door: &str) -> bool {
    let path = Path::new(door);
    door.is_empty()
        || (path.is_relative() && path.components().all(|c| matches!(c, std::path::Component::Normal(_))))
}

/// True when `door` is a non-empty, checkout-contained relative path whose intermediate components are real directories
/// and whose target under `top` is a non-empty, executable regular file (read via `symlink_metadata`, so symlinks,
/// directories, empty files, non-executables, and escaping paths are all refused). Shared by `queue_door_of` across
/// `check.rs` and `duty.rs` (`door_exec` / `door_refusal`).
fn is_real_queue_door(top: &Path, door: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    if door.is_empty() || !queue_door_ok(door) {
        return false;
    }
    let mut cur = top.to_path_buf();
    let mut comps = Path::new(door).components().peekable();
    while let Some(comp) = comps.next() {
        cur.push(comp);
        let Ok(meta) = std::fs::symlink_metadata(&cur) else { return false };
        if comps.peek().is_some() {
            if !meta.is_dir() {
                return false;
            }
            continue;
        }
        return meta.is_file() && meta.len() > 0 && (meta.permissions().mode() & 0o111) != 0;
    }
    false
}

impl Settings {
    /// gen3 land/pushhook/settings.py get, for each key: the fab home's host override (`<fab home>/_global/settings.json`,
    /// `{key: value}`) when the key's law takes the value, else the default (the fold's own rule: a value the law refuses
    /// reads as the default). A timed write (`fab settings set KEY VALUE --until TIME`, recorded under the override's
    /// `_settings_until` sidecar) stands until its instant, then reads as the value it replaced, or the default when it
    /// replaced none (gen3 fleetd/settings_until.py view; the kept client's fabsettings reads it the same way). An override
    /// file that does not read is every default.
    pub fn read(fab_home: &Path) -> Settings {
        Settings::load(fab_home, now()).0
    }

    /// The settings at `at`, and the next timed write's deadline after it (when the read stops standing), if any.
    fn load(fab_home: &Path, at: f64) -> (Settings, Option<f64>) {
        let mut s = Settings::default();
        let doc = override_doc(fab_home);
        let int = |key: &str, min: i64, max: i64| over(&doc, key, at).and_then(Value::as_i64).filter(|n| (min..=max).contains(n));
        if let Some(n) = int("land.fast.trunk_move_retries", 0, 5) {
            s.retries = n as u32;
        }
        if let Some(n) = int("land.run.push_timeout_s", 1, 3600) {
            s.push_timeout = Duration::from_secs(n as u64);
        }
        if let Some(n) = int("land.run.push_queue_s", 1, 86_400) {
            s.push_queue = Duration::from_secs(n as u64);
        }
        if let Some(n) = int("land.git_walk_max", 1, 100_000_000) {
            s.walk_max = n as usize;
        }
        if let Some(n) = int("land.range_merges_max", 1, 1_000_000) {
            s.range_merges_max = n as usize;
        }
        if let Some(n) = int("land.git_clock_skew_s", 0, 31_536_000) {
            s.clock_skew = n;
        }
        if let Some(n) = int("land.git_read_timeout_s", 1, 3600) {
            s.git_timeout = Duration::from_secs(n as u64);
        }
        if let Some(n) = int("land.run.batch_proofs", 1, 64) {
            s.batch_proofs = n as usize;
        }
        if let Some(n) = int("land.run.budget_width_hold_s", 1, 86400) {
            s.budget_width_hold_s = n as u64;
        }
        if let Some(n) = int("land.run.train_budget_width_floor", 1, 1000) {
            s.train_budget_width_floor = n as u64;
        }
        if let Some(n) = int("land.run.train_budget_regrow", 0, 100) {
            s.train_budget_regrow = n as u64;
        }
        if let Some(on) = over(&doc, conflict::MODE_KEY, at).and_then(Value::as_bool) {
            s.conflict_delivery = on;
        }
        if let Some(on) = over(&doc, homework::LANE_RECEIPTS_KEY, at).and_then(Value::as_bool) {
            s.lane_receipts = on;
        }
        if let Some(n) = int(homework::ITEMS_NAMED_KEY, 1, 1000) {
            s.homework_items = n as usize;
        }
        if let Some(cmd) = over(&doc, homework::COMMAND_KEY, at).and_then(Value::as_str).filter(|c| !c.trim().is_empty()) {
            s.homework_command = cmd.to_owned();
        }
        if let Some(n) = int(homework::PART_MODULES_KEY, 1, 100_000) {
            s.homework_part_modules = n as usize;
        }
        s.fabd_root = over(&doc, "land.fabd_state_root", at)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|p| Path::new(p).is_absolute())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("FABD_STATE_ROOT").map(PathBuf::from).filter(|p| p.is_absolute()));
        if let Some(n) = int("land.fabd_record_max_bytes", 1, i64::MAX) {
            s.fabd_record_max_bytes = n as u64;
        }
        if let Some(n) = int("push.tests_lane_receipts_scan", 1, 100_000) {
            s.receipts_scan = n as usize;
        }
        if let Some(n) = int("push.tests_reuse_max_age_s", 1, 86_400) {
            s.reuse_max_age_s = n as u64;
        }
        if let Some(words) = over(&doc, "land.receipts_runner", at).and_then(Value::as_array) {
            let words: Vec<String> = words.iter().filter_map(Value::as_str).map(str::to_owned).collect();
            if !words.is_empty() && words.iter().all(|w| !w.is_empty()) {
                s.receipts_runner = words;
            }
        }
        if let Some(refs) = over(&doc, "land.held_refs", at).and_then(Value::as_array) {
            if refs.iter().all(Value::is_string) {
                s.held_refs = refs.iter().filter_map(Value::as_str).map(str::to_owned).collect();
            }
        }
        if let Some(on) = over(&doc, "land.custody.emit_main_debt", at).and_then(Value::as_bool) {
            s.emit_main_debt = on;
        }
        if let Some(on) = over(&doc, effectcell::KEY, at).and_then(Value::as_bool) {
            s.effect_cell = on;
        }
        if let Some(n) = int(effectcell::KEEP_KEY, 1, 365) {
            s.effect_keep_days = n;
        }
        if let Some(n) = int(effectcell::INFRA_KEY, 0, 10) {
            s.effect_infra_retries = n as u32;
        }
        if let Some(door) = over(&doc, QUEUE_DOOR_KEY, at).and_then(Value::as_str).map(str::trim).filter(|d| queue_door_ok(d)) {
            s.queue_door = door.to_owned();
        }
        if let Some(rows) = over(&doc, OWN_DRIVER_KEY, at).and_then(Value::as_array) {
            if rows.iter().all(|v| v.is_string()) {
                s.own_driver_remotes = rows.iter().filter_map(Value::as_str).map(str::to_owned).collect();
            }
        }
        let next = fleetd_infra::settings_until::next_deadline(&doc, at);
        (s, next)
    }
}

/// The fab home's host override (`<fab home>/_global/settings.json`, `{key: value}`), the land's and the keeper's one read of
/// it; a file that does not read is every default.
pub(crate) fn override_doc(fab_home: &Path) -> Map<String, Value> {
    // fail-open-allow: an override that does not read is every default (gen3 land/pushhook/settings.py get), the land's rule.
    std::fs::read(fab_home.join("_global").join("settings.json"))
        .ok()
        .and_then(|raw| fleetd_infra::json::decode(&raw).ok())
        .unwrap_or_default()
}

/// The override's value for `key` at `at` (seconds since the epoch): gen3 fleetd/settings_until.py view. A `_settings_until`
/// record for the key whose `value` is the override's current value and whose `until` has passed reads as its `prior` when
/// `prior_present`, else as no override; any other record (another value since, no finite positive `until`) is not a deadline.
pub(crate) fn over<'a>(doc: &'a Map<String, Value>, key: &str, at: f64) -> Option<&'a Value> {
    fleetd_infra::settings_until::over(doc, key, at)
}

/// One land asked of the service.
pub struct Request<'a> {
    /// The caller's working directory (cli.run `cwd`), or --repo DIR resolved against it.
    pub where_: &'a Path,
    pub apply: bool,
    /// The proved caller's seat name: the merge it writes names it (gen3 read FLEET_CHAT_NAME), else "fleet-land".
    pub seat: Option<&'a str>,
}

/// What the land printed (every line to stderr, as gen3's `say` prints) and its exit code.
#[derive(Debug, Default)]
pub struct Answer {
    pub lines: Vec<String>,
    pub notes: Vec<String>,
    pub rc: i32,
}

/// gen3 land/lander.py Stop: the stage that refused and why, with its constructive witness.
#[derive(Debug)]
struct Stop {
    stage: &'static str,
    why: String,
    witness: Value,
}

impl Stop {
    fn new(stage: &'static str, why: impl Into<String>) -> Stop {
        let why = why.into();
        let witness = refusal(stage, &why, &[], None, None, &[]);
        Stop { stage, why, witness }
    }

    fn with(stage: &'static str, why: String, witness: Value) -> Stop {
        Stop { stage, why, witness }
    }
}

/// Where a land's push runs and how a retry composes a moved trunk into the pushed head.
struct Pushing<'a> {
    /// The checkout the push (and its pre-push hook, the gate) runs in.
    where_: &'a Path,
    repo: &'a Repo,
    remote: &'a str,
    branch: &'a str,
    url: &'a str,
    /// The lane the pushed head stands for: its merge of a moved trunk names it.
    lane: &'a str,
    /// The lane's original tip before any compose merge: `landed_already` checks whether the trunk now holds it.
    tip: &'a str,
    station: &'a Station,
    /// This land's attempts on the station's line: the queue line counts every other.
    mine: &'a [String],
    seat: Option<&'a str>,
    /// The pushed head is the checkout's HEAD (a lane's land): each push reads the worktree clean and unmoved first, and a
    /// moved trunk is merged into it by git's own merge. Else (a batch's train) no worktree holds it, and a moved trunk is
    /// merged into it as a commit of its own (`Lander::merge_commit`).
    worktree: bool,
    /// gen3 74cba97cd872 (_TRAIN_QUEUE_S): this push is a land train's under the station lock, so it carries
    /// FAB_PUSH_TRAIN=1 and its rung jobs ask push.train_min_core_speed; a lane's land and every proof ask none.
    train: Option<&'a [&'a str]>, // original member tips, not the train's generated merge
    /// The repository's trusted gate (land.gate_cmd) and the checkout it composes in, when it is the land's proof: its one
    /// proof binds (base, head, merged tree), so a retry that merges a moved trunk proves the new binding before it pushes.
    repo_gate: Option<(&'a repogate::Policy, &'a Path)>,
}

/// A land record row as a land begins (gen3 land/lander.py land's row).
fn land_row(root: &Path, apply: bool, real: &Path) -> Map<String, Value> {
    let mut row = Map::new();
    for (k, v) in [
        ("v", json!(VERSION)),
        ("gen", json!(GEN)),
        ("kind", json!("land")),
        ("ts", json!(now())),
        ("repo", json!(root.to_string_lossy())),
        ("apply", json!(apply)),
        ("selected", Value::Null),
        ("count", Value::Null),
        ("reds", json!({})),
        ("modules", Value::Null),
        ("phases", json!({})),
        ("where", json!(real.to_string_lossy())),
    ] {
        row.insert(k.into(), v);
    }
    row
}

/// How a land ended short of a refusal.
enum End {
    /// gen3 OnMain: the trunk already holds the lane's work. `Some(why)` names the trunk that already holds the tip
    /// (gen3 d68aa92e98 `landed_already`: exit 0, "fleet land: already landed: ...; nothing pushed and no rung run").
    OnMain(Option<String>),
}

/// A land's preflight result before boarding its station: ready to board, or already on main before boarding.
enum Preflighted {
    Ready(Preflight),
    End(End),
}

/// A land's lane and destination as its preflight read them, before it boards its station.
struct Preflight {
    t: Instant,
    repo: Arc<Repo>,
    remote: String,
    branch: String,
    url: String,
    tip: String,
    lane: String,
    base: String,
}

/// One destination's station: the lands waiting on it and the turn a land holds while it composes and pushes, so no two
/// lands on one destination race the same trunk tip (gen3 land/pushtrain.py station lock, as one in-process lock).
struct Station {
    line: Mutex<Line>,
    turn: Mutex<()>,
    wait_signal: Arc<(Mutex<u64>, Condvar)>,
}

impl Default for Station {
    fn default() -> Self {
        Station {
            line: Mutex::new(Line::default()),
            turn: Mutex::new(()),
            wait_signal: Arc::new((Mutex::new(0), Condvar::new())),
        }
    }
}

impl Station {
    /// Whether `attempt` is still waiting on or riding this station's line.
    fn has_attempt(&self, attempt: &str) -> bool {
        let line = self.line.lock().unwrap_or_else(|p| p.into_inner());
        line.waiting.iter().any(|w| w.attempt == attempt) || line.riding.iter().any(|a| a == attempt)
    }
}

impl Line {
    /// The live land holding this tip or lane, if any. A `waiting` entry exists only while its Ticket lives — a
    /// dropped Ticket (its run ended, landed, refused or was pulled) removes it — so presence IS liveness and a dead
    /// land's record blocks nothing (gen3 f8fad3d87ff6's `_alive` orphan adoption, as one in-process read).
    fn incumbent(&self, tip: &str, lane: &str) -> Option<Waiter> {
        self.waiting
            .iter()
            .find(|w| w.tip == tip || (!lane.is_empty() && w.lane == lane))
            .cloned()
    }
}

/// gen3 land/pushtrain.py POLL_KEY's cadence for an attached land following the one it attached to.
const ATTACH_POLL: Duration = Duration::from_millis(200);

/// gen3 land/reads.py rows_of: the land record's rows, oldest first; an unreadable or absent ledger is no rows.
fn land_record_rows(dir: &Path) -> Vec<Value> {
    let Ok(bytes) = fleetd_infra::fs::read_regular(&dir.join(LEDGER)) else { return Vec::new() };
    let Ok(body) = String::from_utf8(bytes) else { return Vec::new() };
    body.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(Value::is_object)
        .collect()
}

/// gen3 lander.py `_attach`'s ended filter over those rows: the last applied row for this holder attempt (or, for
/// rows without an attempt id, for this tip or lane written at or after `since - 5.0` for clock skew), returning a
/// refusal other than an interruption and clearing any earlier refusal when a subsequent non-refusal outcome
/// (`"landed"`, `"already"`, etc.) is recorded.
fn attached_refusal(rows: &[Value], pre: &Preflight, holder_attempt: &str, since: f64) -> Option<(String, String)> {
    let mut ended = None;
    for row in rows {
        if row.get("apply").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let row_attempt = row.get("attempt").and_then(Value::as_str).filter(|s| !s.is_empty());
        if let Some(a) = row_attempt {
            if !holder_attempt.is_empty() && a != holder_attempt {
                continue;
            }
        } else {
            let ts = row.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
            if ts < since - 5.0 {
                continue;
            }
        }
        let tip = row.get("tip").and_then(Value::as_str).unwrap_or("");
        let lane = row.get("lane").and_then(Value::as_str).unwrap_or("");
        if tip != pre.tip && (pre.lane.is_empty() || lane != pre.lane) {
            continue;
        }
        let Some(outcome) = row.get("outcome").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        if outcome == "dry-run" {
            continue;
        }
        if outcome.starts_with("refused:") && outcome != "refused:interrupted" {
            let why = row.get("why").and_then(Value::as_str).unwrap_or("").to_string();
            ended = Some((outcome.to_string(), why));
        } else {
            ended = None;
        }
    }
    ended
}

/// The applied lands of one destination, from submission to their end (gen3 land/pushtrain.py's tickets, riding marks and
/// withdrawn/ folder, as one in-process record): each waits for the turn in submission order, one rides it, and a waiting
/// one taken out by `fleet land withdraw` ends unlanded when its turn comes. Every change is under the station's one lock,
/// so a withdrawal and a land boarding the turn see each other: whichever takes the lock second reads the other's write.
#[derive(Default)]
struct Line {
    waiting: Vec<Waiter>,
    /// The attempts holding the turn now: one land's, or every member of one batch.
    riding: Vec<String>,
    /// Waiting attempts withdrawn, each with the withdrawal's words, read once by the land when its turn comes.
    pulled: HashMap<String, String>,
}

/// One applied land waiting on (or riding) its station: the attempt that names it, its tip and its lane.
#[derive(Clone, Debug)]
struct Waiter {
    attempt: String,
    tip: String,
    lane: String,
}

type Gen5FollowCache = (Option<StatKey>, Option<StatKey>, PathBuf, PathBuf, PathBuf);

/// The resident land service.
pub struct Lander {
    /// The settings this service was pinned to, else none: each land reads the fab home's override (`Settings::read`),
    /// as gen3's lander read its keys per call, so a written setting takes the next land without a restart.
    pinned: Option<Settings>,
    /// The last override read, by the file's modification time and length, so a land's many reads parse it once.
    read: Mutex<Option<ReadSettings>>,
    fleet_home: PathBuf,
    fab_home: PathBuf,
    repos: Mutex<HashMap<PathBuf, Arc<Repo>>>,
    stations: Mutex<HashMap<String, Arc<Station>>>,
    /// The door a conflict refusal is told through (lander/conflict.rs), bound by the front; none tells nobody, and says so.
    tell: Option<Arc<dyn Tell>>,
    /// Duty 3's lane receipts, duty 8's task rows, and duty 9's room post door (super::ports), bound by the front.
    receipts: Option<Arc<dyn LaneReceipts>>,
    tasks: Option<Arc<dyn TaskDoor>>,
    room_post: Option<Arc<dyn RoomPost>>,
    /// The global dir whose custody book answers who holds a lane (lander/redread.rs, lander/check_guards.rs).
    claims_root: PathBuf,
    /// One land meter pass at a time (lander/meter.rs): its state file has one writer, this service.
    meter_turn: Mutex<()>,
    /// Last successful dead-seat sweep epoch on the resident clock pass (`meter_pass_clock`), so the 2-minute meter tick
    /// does not walk `/proc` + full seat verdicts every 120 s while CLI `fleet land meter` still sweeps on demand.
    last_dead_sweep: Mutex<Option<f64>>,
    /// Stat-keyed memo of the three `release.gen5_follow.*` paths (`runs`, `follow`, `followed`) so `gen5_records`
    /// avoids cloning `Catalog::shipped_fleet()` and re-reading both `settings.json` files every pass.
    gen5_follow: Mutex<Option<Gen5FollowCache>>,
    /// Regeneration job runner for `land.regen_cmd` (lander/derived.rs); defaults to `Lander::default_fab_regen`.
    regen_runner: derived::RegenRunner,
    /// Extra environment variables passed to every git child spawned by this service (tests set isolated git config/identity/dates).
    pub(crate) git_env: Arc<[(String, String)]>,
    /// Notified whenever a waiter enqueues onto any station's line.
    wait_signal: Arc<(Mutex<u64>, Condvar)>,
}

fn now() -> f64 {
    fleetd_infra::time::unix_now_ns()
        .map(|ns| (ns as f64) / 1e9)
        .unwrap_or(0.0)
}

fn round(x: f64, digits: i32) -> f64 {
    let m = 10f64.powi(digits);
    (x * m).round() / m
}

impl Lander {
    /// The service over a fleet home (the front's global dir's parent) and the fab home its land records live under.
    pub fn new(fleet_home: &Path, fab_home: &Path) -> Lander {
        let base = Lander {
            pinned: None,
            read: Mutex::new(None),
            fleet_home: fleet_home.to_owned(),
            fab_home: fab_home.to_owned(),
            repos: Mutex::new(HashMap::new()),
            stations: Mutex::new(HashMap::new()),
            tell: None,
            receipts: None,
            tasks: None,
            room_post: None,
            claims_root: fleet_home.join("_global"),
            meter_turn: Mutex::new(()),
            last_dead_sweep: Mutex::new(None),
            gen5_follow: Mutex::new(None),
            regen_runner: Arc::new(Self::default_fab_regen),
            git_env: Arc::from([]),
            wait_signal: Arc::new((Mutex::new(0), Condvar::new())),
        };
        let base: Lander = base.with_regen_runner(Arc::new(Self::default_fab_regen));
        base.with_git_env(&[])
    }

    /// Extra environment variables applied to every git child this service spawns (before per-call overrides).
    pub fn with_git_env(mut self, env: &[(&str, &str)]) -> Lander {
        self.git_env = env.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect::<Vec<_>>().into();
        self
    }

    /// Override the regeneration job runner used when `land.regen_cmd` fires (lander/derived.rs).
    pub fn with_regen_runner(mut self, runner: derived::RegenRunner) -> Lander {
        self.regen_runner = runner;
        self
    }

    /// The project's land state directory (`<fab home>/<project>/.state/landfast`) for checkout `where_`.
    pub fn project_state_dir(&self, where_: &Path) -> PathBuf {
        git::with_env(&self.git_env, || self.state_dir(&project_root(where_)))
    }

    /// The `; READY ...` suffix for `lane`'s queued or refused line from its project's real run record (gen3 203650204752).
    pub fn queued_ready_suffix(&self, where_: &Path, lane: &str, at: f64, tickets: &[readycost::TicketTip]) -> String {
        git::with_env(&self.git_env, || readycost::queue_suffix(where_, &self.fleet_home, &self.fab_home, lane, at, tickets))
    }

    /// The service telling a conflict refusal's author through `tell` (the front binds duty 9's DM lane).
    pub fn with_tell(mut self, tell: Arc<dyn Tell>) -> Lander {
        self.tell = Some(tell);
        self
    }

    /// The service reading lane receipts through duty 3's job records (the front binds fab's job store).
    pub fn with_receipts(mut self, receipts: Arc<dyn LaneReceipts>) -> Lander {
        self.receipts = Some(receipts);
        self
    }

    /// The service filing and observing its band rows through duty 8's task rows (the front binds the task verbs).
    pub fn with_tasks(mut self, tasks: Arc<dyn TaskDoor>) -> Lander {
        self.tasks = Some(tasks);
        self
    }

    /// The service posting red-cap asks to the resolved project lead's room through duty 9 (lander/redcap.rs).
    pub fn with_room_post(mut self, room_post: Arc<dyn RoomPost>) -> Lander {
        self.room_post = Some(room_post);
        self
    }

    /// Read leases from the custody book of `global`, a front's own global dir, where that is not `<fleet home>/_global`.
    pub fn with_claims_root(mut self, global: &Path) -> Lander {
        self.claims_root = global.to_owned();
        self
    }

    /// The custody book `fab work claim` writes, asked at each read: its settings may move it, and a place that does not read
    /// is an error, never another folder.
    pub(crate) fn claims_file(&self) -> Result<PathBuf, String> {
        fleetd_infra::claimsbook::path(&self.claims_root)
    }

    /// Duty 3's lane receipts as bound to this service, if any.
    pub fn receipts(&self) -> Option<&Arc<dyn LaneReceipts>> {
        self.receipts.as_ref()
    }

    /// Duty 8's task rows as bound to this service, if any.
    pub fn tasks(&self) -> Option<&Arc<dyn TaskDoor>> {
        self.tasks.as_ref()
    }

    pub(crate) fn fab_home(&self) -> &Path {
        &self.fab_home
    }

    pub(crate) fn fleet_home(&self) -> &Path {
        &self.fleet_home
    }

    /// The service with its settings pinned, whatever the fab home's override says.
    pub fn pinned(settings: Settings, fleet_home: &Path, fab_home: &Path) -> Lander {
        Lander { pinned: Some(settings), ..Lander::new(fleet_home, fab_home) }
    }

    fn settings(&self) -> Settings {
        if let Some(s) = &self.pinned {
            return s.clone();
        }
        let stamp = std::fs::metadata(self.fab_home.join("_global").join("settings.json"))
            .ok()
            .and_then(|m| Some((m.modified().ok()?, m.len())));
        let mut read = self.read.lock().unwrap_or_else(|p| p.into_inner());
        let at = now();
        match &*read {
            Some((seen, next, s)) if *seen == stamp && stamp.is_some() && next.is_none_or(|n| at < n) => s.clone(),
            _ => {
                let (s, next) = Settings::load(&self.fab_home, at);
                *read = Some((stamp, next, s.clone()));
                s
            }
        }
    }

    /// gen3 4c673172342a `own_driver`: `(url, driver)` when `remote` matches an entry in `land.own_driver_remotes`.
    pub(crate) fn own_driver(&self, where_: &Path, remote: &str) -> Option<(String, String)> {
        let s = self.settings();
        let mut named: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for word in &s.own_driver_remotes {
            let Some((url, driver)) = word.split_once('=') else { continue };
            let (url, driver) = (url.trim(), driver.trim());
            if !url.is_empty() && !driver.is_empty() {
                named.insert(normalize_remote(url), driver.to_owned());
            }
        }
        if named.is_empty() {
            return None;
        }
        let pushurl_key = format!("remote.{remote}.pushurl");
        let url_key = format!("remote.{remote}.url");
        let probes: [&[&str]; 4] = [
            &["config", "--get-all", &pushurl_key],
            &["config", "--get-all", &url_key],
            &["remote", "get-url", "--push", "--all", remote],
            &["remote", "get-url", "--all", remote],
        ];
        let mut seen = std::collections::HashSet::new();
        for args in probes {
            let ran = git::run(where_, args, s.git_timeout, &[]);
            if !ran.ok() {
                continue;
            }
            for line in ran.out.lines().map(str::trim).filter(|l| !l.is_empty()) {
                if !seen.insert(line.to_owned()) {
                    continue;
                }
                if let Some(driver) = named.get(&normalize_remote(line)) {
                    return Some((line.to_owned(), driver.clone()));
                }
            }
        }
        None
    }

    /// gen3 4c673172342a + 4ecdf10a3a4f `refuse_own_driver`: refuse trunks that land through their own driver,
    /// recording no phase and leaving an unnameable trunk to the `remote` stop in its normal order.
    fn refuse_own_driver(&self, where_: &Path, lane: Option<&str>) -> Result<(), Stop> {
        let Ok((remote, _branch)) = trunk_of(where_) else {
            return Ok(());
        };
        let Some((url, driver)) = self.own_driver(where_, &remote) else {
            return Ok(());
        };
        let lane = lane
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .or_else(|| current_branch(where_))
            .unwrap_or_else(|| "HEAD".to_owned());
        let quoted_lane = sh_quote_simple(&lane);
        let command = format!("{driver} {quoted_lane} -m '<message>'");
        let why = format!(
            "{url} lands through its own driver, not `fleet land` ({OWN_DRIVER_KEY} names it): this land would push to its trunk past that driver's gate. Nothing was fetched or pushed. Run it from this worktree ({}): {command}",
            realpath(where_).display()
        );
        let witness = refusal("own-driver", &why, &[], None, Some(command), &[]);
        Err(Stop::with("own-driver", why, witness))
    }

    /// The checkout top holding `where_` and the land queue door it carries (`land.queue_door`, a checkout-contained,
    /// non-empty, executable regular file at that path under the top, never a symlink), when it carries one: that
    /// checkout lands through its door (`duty.rs` `door_exec`), not through this service.
    pub fn queue_door_of(&self, where_: &Path) -> Option<(PathBuf, String)> {
        git::with_env(&self.git_env, || {
            let door = self.settings().queue_door;
            if door.is_empty() || !queue_door_ok(&door) {
                return None;
            }
            checkout_root(where_).filter(|top| is_real_queue_door(top, &door)).map(|top| (top, door))
        })
    }

    /// The repository at `dir`, with its helpers, kept for the next land of it.
    fn repo(&self, dir: &Path) -> Arc<Repo> {
        let mut held = self.repos.lock().unwrap_or_else(|p| p.into_inner());
        Arc::clone(held.entry(dir.to_owned()).or_insert_with(|| Arc::new(Repo::new(dir))))
    }

    fn station(&self, destination: &str) -> Arc<Station> {
        let mut held = self.stations.lock().unwrap_or_else(|p| p.into_inner());
        Arc::clone(held.entry(destination.to_owned()).or_insert_with(|| {
            Arc::new(Station {
                line: Mutex::new(Line::default()),
                turn: Mutex::new(()),
                wait_signal: Arc::clone(&self.wait_signal),
            })
        }))
    }

    #[cfg(debug_assertions)]
    fn has_waiting_lane(&self, lane: &str) -> bool {
        let stations: Vec<Arc<Station>> = self
            .stations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect();
        stations.iter().any(|s| {
            s.line
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .waiting
                .iter()
                .any(|w| w.lane == lane)
        })
    }

    #[cfg(debug_assertions)]
    pub(crate) fn wait_for_lane_waiting(&self, lane: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.wait_signal;
        let mut seq = lock.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if self.has_waiting_lane(lane) {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let (next, res) = cv.wait_timeout(seq, left).unwrap_or_else(|p| p.into_inner());
            seq = next;
            if res.timed_out() {
                return self.has_waiting_lane(lane);
            }
        }
    }

    /// One land (gen3 land/lander.py `land`): its lines, exit code and record.
    pub fn land(&self, req: &Request<'_>) -> Answer {
        git::with_env(&self.git_env, || {
            let began = Instant::now();
            let mut out = Answer::default();
            let where_ = normpath(req.where_);
            let real = realpath(&where_);
            let root = project_root(&where_);
            let mut row = land_row(&root, req.apply, &real);
            if req.apply {
                out.notes.push(format!("fleet land: started, pid {}, {}", std::process::id(), real.display()));
            }
            if let Some(result) = self.run(&where_, &root, req, &mut row, began, &mut out) {
                self.settle(&where_, &root, req.seat, &mut row, result, began, &mut out);
            }
            if out.rc != RC_OK {
                out.notes.push(announce_exit(out.rc, "fleet land"));
            }
            // The land meter's inputs moved (the record, maybe the trunk): its pass is the clock's `pass:landmeter`, which the
            // run record's new row runs (fleetd-gates watch.rs), never this land's turn.
            out
        })
    }

    /// A land's end (gen3 land/lander.py land's tail): its outcome on the row, the line that says it, a conflict told to the
    /// lane's author or a landed lane's delivery closed (lander/conflict.rs), the row recorded, and the exit code (0 for
    /// landed, a dry run or already on main).
    #[allow(clippy::too_many_arguments)]
    fn settle(
        &self,
        where_: &Path,
        root: &Path,
        seat: Option<&str>,
        row: &mut Map<String, Value>,
        result: Result<Option<End>, Stop>,
        began: Instant,
        out: &mut Answer,
    ) {
        match result {
            Ok(None) => {
                if row.get("outcome").and_then(Value::as_str) == Some("landed") {
                    // A train's lane is synthetic: what it landed is its members' lanes, each closed by name (gen3: each
                    // member's own land closes its lane).
                    let closed = if row.contains_key("train") {
                        self.conflict_members_landed(root, row, &mut out.notes)
                    } else {
                        self.conflict_landed(root, row, &mut out.notes)
                    };
                    if let Some(closed) = closed {
                        row.insert("conflict".into(), closed);
                    }
                    if let Some(landed) = self.after_land_task_attach(where_, root, seat, row, &mut out.notes) {
                        row.insert("landed".into(), landed);
                    }
                }
            }
            Ok(Some(End::OnMain(why))) => {
                row.insert("outcome".into(), json!("already"));
                if let Some(reconciled) = self.conflict_reconciled(where_, root, row, &mut out.notes) {
                    row.insert("conflict".into(), reconciled);
                }
                if let Some(why) = why {
                    row.insert("why".into(), json!(why));
                    out.notes.push(format!("fleet land: already landed: {why}; nothing pushed and no rung run"));
                } else {
                    let tip = row.get("tip").and_then(Value::as_str).unwrap_or("").to_owned();
                    let base = row.get("base").and_then(Value::as_str).unwrap_or("").to_owned();
                    out.notes.push(format!(
                        "fleet land: already on main: {} changes no file on {}; nothing pushed",
                        short(&tip),
                        short(&base)
                    ));
                }
            }
            Err(stop) => {
                if row.contains_key("pushed") {
                    row.insert("outcome".into(), json!("landed"));
                    row.insert("after_push_error".into(), json!(stop.why));
                    let pushed = row.get("pushed").and_then(Value::as_str).unwrap_or("").to_owned();
                    out.notes.push(format!("fleet land: LANDED ({}), post-push error — {}", short(&pushed), stop.why));
                } else {
                    if !row.contains_key("outcome") {
                        row.insert("outcome".into(), json!(format!("refused:{}", stop.stage)));
                    }
                    row.insert("why".into(), json!(stop.why));
                    // gen3 land/lander.py:2097: refused line appends ` [READY ...]` when land.ready_cost.show is on.
                    let ready_clause = if row.get("apply").and_then(Value::as_bool) == Some(true) {
                        row.get("lane")
                            .and_then(Value::as_str)
                            .and_then(|lane| {
                                let s = self.queued_ready_suffix(where_, lane, now(), &[]);
                                s.strip_prefix("; ").map(|c| format!(" [{c}]"))
                            })
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    out.notes.push(format!("fleet land: REFUSED at {} — {}{ready_clause}", stop.stage, stop.why));
                    // Scion lesson 2 (fleet/656): a conflict is never the land's last word; it reaches the lane's author.
                    // A train's synthetic lane has no author: its members are answered by the batch, never told as one.
                    if let Some(conflict) = conflict::refusal_of(row, stop.stage, &stop.witness).filter(|_| !row.contains_key("train")) {
                        let told = self.conflict_refused(root, where_, seat, row, conflict, &mut out.notes);
                        row.insert("conflict".into(), told);
                    } else if stop.stage == "lane" {
                        // A retry of a tip the trunk already holds (an empty lane) reconciles a close its land missed.
                        if let Some(reconciled) = self.conflict_reconciled(where_, root, row, &mut out.notes) {
                            row.insert("conflict".into(), reconciled);
                        }
                    }
                    row.insert("constructive_refusal".into(), stop.witness);
                }
            }
        }
        // The move's gate cost, from duty 3's records of the jobs that served its push (DECISIONS 12-04 call A (1)): the
        // row it settles is the one place a reader learns it; an unread cost writes nothing, so it reads UNKNOWN.
        if row.get("outcome").and_then(Value::as_str) == Some("landed") {
            let pushed = row.get("pushed").and_then(Value::as_str).filter(|p| is_oid(p)).map(str::to_owned);
            if let Some(cpu) = pushed.and_then(|head| self.receipts()?.gate_cpu_s(where_, &head)) {
                row.insert("rung_cpu_s".into(), json!(cpu));
            }
        }
        row.insert("wall_s".into(), json!(round(began.elapsed().as_secs_f64(), 1)));
        if let Err(e) = self.record(root, row) {
            out.notes.push(format!("fleet land: the land record did not write: {e}"));
        }
        let outcome = row.get("outcome").and_then(Value::as_str).unwrap_or("");
        out.rc = if matches!(outcome, "landed" | "dry-run" | "already") { RC_OK } else { RC_REFUSED };
    }

    /// gen3 land/reads.py state_dir: `<fab home>/<project>/.state/landfast` of `root`'s project, where the land record and the
    /// revert memory live.
    fn state_dir(&self, root: &Path) -> PathBuf {
        state_dir_path(&self.fab_home, &self.fleet_home, root)
    }

    /// Append one row to the project's land record under the record's own .lock flock (gen3 land/reads.py append).
    fn record(&self, root: &Path, row: &Map<String, Value>) -> Result<(), String> {
        let dir = self.state_dir(root);
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = dir.join(LEDGER);
        let lock_path = dir.join(format!("{LEDGER}.lock"));
        let _guard = fleetd_infra::fs::LockGuard::exclusive_until(
            &lock_path,
            Instant::now() + self.settings().git_timeout,
            Duration::from_millis(10),
        )
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
        let line = fleetd_infra::pyjson::dumps_value(&Value::Object(row.clone()), None, true);
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fleetd_infra::fs::open_no_follow(
            &path,
            std::fs::OpenOptions::new().create(true).append(true).mode(0o600),
            true,
        )
        .map_err(|e| format!("{}: {e}", path.display()))?;
        if !f.metadata().map_err(|e| format!("{}: {e}", path.display()))?.is_file() {
            return Err(format!("{}: not a regular file", path.display()));
        }
        f.write_all(format!("{line}\n").as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    fn phase<T>(row: &mut Map<String, Value>, name: &str, began: Instant, value: T) -> T {
        let phases = row.entry("phases").or_insert_with(|| json!({}));
        if let Some(p) = phases.as_object_mut() {
            let before = p.get(name).and_then(Value::as_f64).unwrap_or(0.0);
            p.insert(name.into(), json!(round(before + began.elapsed().as_secs_f64(), 3)));
        }
        value
    }

    /// gen3 land/lander.py `_land`: preflight, compose, the push when `apply`, and the land's settlement. An applied land
    /// settles under its station turn (Codex 3d8a0864): the record and its conflict's delivery or close are written before
    /// a newer land or train of the destination boards, so settlements run in train order. -> the result for the caller
    /// to settle, or None when it was settled here.
    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        where_: &Path,
        root: &Path,
        req: &Request<'_>,
        row: &mut Map<String, Value>,
        began: Instant,
        out: &mut Answer,
    ) -> Option<Result<Option<End>, Stop>> {
        if req.apply && self.red_cap_active() {
            if let Some(why) = self.red_cap_halt(root, Some(row)) {
                // gen3 82669d1a2325 `_red_cap_first`: the land the cap refuses does not only end, it is HELD — its ticket
                // waits in the project's land state dir (`red-cap-held/<id>.json`: no process, no receipt) and the resident
                // driver boards it once the meter reads the cap open, so the seat runs nothing again. The tip and lane are
                // read here, before preflight, by the two cheapest git reads the land has: HEAD through the repository's
                // own `cat-file --batch` helper (gen3 `_must(where, "lane", "rev-parse", "HEAD")`) and the lane name off
                // `.git/HEAD`, which `current_branch` reads from the file. No fetch, no merge, no push, no preflight: what
                // the hotfix saves is the hub's work, and none of it is spent here. A tip that names no commit, or a slot
                // that will not write, leaves the land refused exactly as it was — a held queue is a convenience, never a
                // second refusal.
                // gen3 `_red_cap_first` also reads the trunk and the push target, but here they are NOT worth a git call:
                // the land never reaches its destination (no fetch, no merge, no push), and the slot is read by the
                // resident driver, which resolves the destination when it boards. `trunk_of` over `.git/config` is free and
                // is recorded on the row; `push_urls` is not, so it is not spent.
                let tip = self.repo(&checkout_root(where_).unwrap_or_else(|| where_.to_owned()))
                    .resolve_commit("HEAD")
                    .ok()
                    .flatten()
                    .filter(|tip| is_oid(tip));
                if let Some(tip) = tip {
                    let lane = current_branch(where_).unwrap_or_else(|| short(&tip).to_owned());
                    match self.hold_at_red_cap(root, &tip, &lane, &why) {
                        Some(id) => {
                            row.insert("tip".into(), json!(tip));
                            row.insert("lane".into(), json!(lane));
                            if let Ok((remote, branch)) = trunk_of(where_) {
                                row.insert("trunk_ref".into(), json!(format!("refs/heads/{branch}")));
                                row.insert("trunk_remote".into(), json!(remote));
                            }
                            row.insert("held".into(), json!({"ticket": id, "by": "red cap"}));
                            out.notes.push(format!(
                                "fleet land: HELD at red-cap — this run did not land; its ticket {id} stays queued (held: red \
                                 cap) and boards on its own once the cap opens: the resident driver reads the meter each pass, \
                                 then proves and lands it, so nothing needs running again: {tip}"
                            ));
                        }
                        None => out.notes.push("fleet land: the held ticket did not write, so this land stays refused".to_owned()),
                    }
                }
                return Some(Err(Stop::new("red-cap", why)));
            }
        }
        // gen3 4c673172342a + 4ecdf10a3a4f: check own-driver after red-cap (so a red-cap-refused land spends no git
        // config/remote reads) and before any fetch or preflight, with no phase recorded.
        if let Err(stop) = self.refuse_own_driver(where_, None) {
            return Some(Err(stop));
        }
        // The cap is open, so this land runs: say what the held queue is holding, so a tip held by an earlier refused land
        // is not mistaken for a lost one (gen3 82669d1a2325 holds it for the driver; the driver has to name it).
        self.announce_held(root, out);
        let pre = match self.preflight(where_, row, &mut out.notes) {
            Ok(Preflighted::Ready(pre)) => pre,
            Ok(Preflighted::End(end)) => return Some(Ok(Some(end))),
            Err(stop) => return Some(Err(stop)),
        };
        let station = self.station(&station_key(where_, &pre.url, &pre.branch));
        let attempt = format!("{}-{}", std::process::id(), fleetd_infra::crypto::hex_encode(&random16()));
        let _ride = if req.apply {
            // gen3 f8fad3d87ff6 land/lander.py `_attach` + land/pushtrain.py `Attached` (follow-up f1ebb991bd): ONE
            // DRIVER PER LANE OR TIP. A second applied land of a lane or tip whose land is running attaches to it —
            // checked and enqueued atomically under `station.line` so two concurrent `--apply` lands never race into
            // two tickets. Dry-runs (`!req.apply`) never attach, block, or take a ticket.
            let ticket = match Ticket::submit_or_incumbent(&station, &pre.tip, &pre.lane, &attempt) {
                Ok(ticket) => ticket,
                Err(holder) => match self.attached(root, row, &pre, &station, &holder, &mut *out) {
                    Some(stop) => return Some(Err(stop)),
                    None => return self.run(where_, root, req, row, began, out),
                },
            };
            row.insert("attempt".into(), json!(attempt));
            match ticket.board() {
                Ok(ride) => Some(ride),
                Err(why) => {
                    // gen3 land/pushtrain.py board's `pulled`: a ticket taken out of the queue ends its land.
                    let word = format!("its ticket was withdrawn from the queue, so no train carries it: {why}");
                    row.insert("train".into(), json!({"role": "member", "withdrawn": word}));
                    return Some(Err(Stop::new("train", format!("{attempt} {word}"))));
                }
            }
        } else {
            None
        };
        let result = self.boarded(where_, root, req, row, &pre, &station, &attempt, &mut out.notes);
        if req.apply {
            if let Ok(Some(End::OnMain(Some(why)))) = &result {
                let mut rec = Map::new();
                for (k, v) in [
                    ("v", json!(VERSION)),
                    ("gen", json!(GEN)),
                    ("kind", json!("withdrawn")),
                    ("ts", json!(now())),
                    ("repo", json!(root.to_string_lossy())),
                    ("lane", json!(pre.lane)),
                    ("tip", json!(pre.tip)),
                    ("attempt", json!(attempt)),
                    ("by", json!(req.seat)),
                    ("why", json!(format!("{ALREADY_LANDED}: {why}"))),
                ] {
                    rec.insert(k.into(), v);
                }
                if let Err(e) = self.record(root, &rec) {
                    out.notes.push(format!("land train: the withdrawal record did not write: {e}"));
                }
            }
        }
        self.settle(where_, root, req.seat, row, result, began, out);
        None
    }

    /// gen3 land/lander.py `_attach` (f8fad3d87ff6): this run attached to the land `holder` names. It says the holder's
    /// attempt and lane, starts no second driver and writes no ticket, follows the holder until its waiter leaves the
    /// station line — its settle has already written the land record by then (run() settles under the ticket) — and
    /// reads that record: a recorded refusal is this run's own (`attached`, a new attempt is a new `fleet land`);
    /// anything else lets this run read the tip's state and go on in the first land's place. -> the Stop this run
    /// ends with, or None to go on.
    #[allow(clippy::too_many_arguments)]
    fn attached(
        &self,
        root: &Path,
        row: &mut Map<String, Value>,
        pre: &Preflight,
        station: &Station,
        holder: &Waiter,
        out: &mut Answer,
    ) -> Option<Stop> {
        row.insert("attached".into(), json!({"attempt": holder.attempt, "lane": holder.lane}));
        out.notes.push(format!(
            "fleet land: ATTACHED — another land of this {} is already running: attempt {} (lane {}); this run starts no \
             second driver and writes no ticket, follows that land and reads its outcome",
            if holder.tip == pre.tip { "tip" } else { "lane" },
            holder.attempt,
            if holder.lane.is_empty() { "UNKNOWN".to_string() } else { holder.lane.clone() },
        ));
        let since = now();
        while station.has_attempt(&holder.attempt) {
            std::thread::sleep(ATTACH_POLL);
        }
        let rows = land_record_rows(&self.state_dir(root));
        match attached_refusal(&rows, pre, &holder.attempt, since) {
            Some((outcome, why)) => Some(Stop::new(
                "attached",
                format!(
                    "the land this run attached to (attempt {}) ended {outcome}: {}; a new attempt is a new `fleet land`",
                    holder.attempt,
                    if why.is_empty() { "no reason recorded".to_string() } else { why },
                ),
            )),
            None => {
                out.notes.push(format!(
                    "fleet land: the land this run attached to (attempt {}) has ended; this run reads the tip's state \
                     and goes on in its place",
                    holder.attempt,
                ));
                None
            }
        }
    }

    /// The land's lane and destination, read before it boards.
    fn preflight(&self, where_: &Path, row: &mut Map<String, Value>, say: &mut Vec<String>) -> Result<Preflighted, Stop> {
        let t = Instant::now();
        self.clean_lane(where_)?;
        let (remote, branch) = trunk_of(where_).map_err(|why| Stop::new("remote", why))?;
        let repo = self.repo(&checkout_root(where_).unwrap_or_else(|| where_.to_owned()));
        let read = |r: Result<Option<String>, String>, what: &str| -> Result<String, Stop> {
            r.map_err(|e| Stop::new("lane", format!("git rev-parse {what} failed: {e}")))?
                .ok_or_else(|| Stop::new("lane", format!("git rev-parse {what} failed: {what} names no commit")))
        };
        let tip = read(repo.resolve_commit("HEAD"), "HEAD")?;
        let current = current_branch(where_);
        let lane = current.clone().unwrap_or_else(|| short(&tip).to_owned());
        row.insert("tip".into(), json!(tip));
        row.insert("lane".into(), json!(lane));
        row.insert("trunk_ref".into(), json!(format!("refs/heads/{branch}")));
        row.insert(
            "lane_identity".into(),
            json!(current.as_ref().map(|b| format!("refs/heads/{b}")).unwrap_or_else(|| format!("commit:{tip}"))),
        );
        if let Some(stop) = on_trunk_branch(&lane, &branch, &tip) {
            return Err(stop);
        }
        let url = resolve_push_url(where_, &remote, &branch, self.settings().git_timeout)?;
        let base = self.destination_head(where_, &remote, &branch, &url, say)?;
        row.insert("base".into(), json!(base));
        if self.on_main(&repo, &tip, &base)? {
            let ahead = repo.ahead(&base, &tip, self.settings().walk_max).map(|n| n > 0).unwrap_or(true);
            Self::phase(row, "preflight", t, ());
            if !ahead {
                return Err(empty_lane(&tip, &base, &lane));
            }
            return Ok(Preflighted::End(End::OnMain(None)));
        }
        Ok(Preflighted::Ready(Preflight { t, repo, remote, branch, url, tip, lane, base }))
    }

    /// gen3 land/pushtrain.py `landed_already` (d68aa92e98): when `trunk` already holds `tip` (`git merge-base --is-ancestor`),
    /// update `row["base"]` to `trunk` and return `Some(End::OnMain(Some(why)))` so the land stops already-landed (exit 0,
    /// nothing pushed and no rung run) before any proof or re-proof rung.
    fn landed_already(
        &self,
        where_: &Path,
        remote: &str,
        branch: &str,
        trunk: &str,
        row: &mut Map<String, Value>,
        tip: &str,
    ) -> Option<End> {
        let ran = git::run(where_, &["merge-base", "--is-ancestor", tip, trunk], self.settings().git_timeout, &[]);
        if ran.code == 0 {
            row.insert("base".into(), json!(trunk));
            let lane = row
                .get("lane")
                .and_then(Value::as_str)
                .filter(|l| !l.is_empty())
                .unwrap_or_else(|| short(tip));
            return Some(End::OnMain(Some(format!(
                "{lane}'s tip {} is already on {remote}/{branch} at {}",
                short(tip),
                short(trunk)
            ))));
        }
        None
    }

    fn andon(&self, tips: &[&str]) -> Result<(), Stop> {
        super::custody::andon_check(&self.fleet_home, tips.iter().copied()).map_err(|(why, _)| Stop::new("held", why))
    }

    /// The land past boarding: the trunk read under the turn, compose, and the push when `apply`.
    #[allow(clippy::too_many_arguments)]
    fn boarded(
        &self,
        where_: &Path,
        root: &Path,
        req: &Request<'_>,
        row: &mut Map<String, Value>,
        pre: &Preflight,
        station: &Station,
        attempt: &String,
        say: &mut Vec<String>,
    ) -> Result<Option<End>, Stop> {
        let Preflight { t, repo, remote, branch, url, tip, lane, base: pre_base } = pre;
        let (t, repo, remote, branch, url, tip, lane) = (*t, repo.clone(), remote.clone(), branch.clone(), url.clone(), tip.clone(), lane.clone());
        let read = |r: Result<Option<String>, String>, what: &str| -> Result<String, Stop> {
            r.map_err(|e| Stop::new("lane", format!("git rev-parse {what} failed: {e}")))?
                .ok_or_else(|| Stop::new("lane", format!("git rev-parse {what} failed: {what} names no commit")))
        };
        let base = if req.apply {
            self.andon(&[&tip])?;
            let fresh = self.destination_head(where_, &remote, &branch, &url, say)?;
            row.insert("base".into(), json!(fresh));
            if let Some(end) = self.landed_already(where_, &remote, &branch, &fresh, row, &tip) {
                return Ok(Some(end));
            }
            if self.on_main(&repo, &tip, &fresh)? {
                return Ok(Some(End::OnMain(None)));
            }
            fresh
        } else {
            pre_base.clone()
        };
        let mb = self.sole_base(&repo, &base, &tip)?;

        let changed = self.diff_names(where_, &mb, &tip, "compose")?;
        row.insert("changed".into(), json!(changed));
        Self::phase(row, "preflight", t, ());
        // gen3 _land's held phase: before the red cap, the test-rung gate and any merge into the lane, so a lane carrying
        // held history is refused with the lane and the trunk as they were.
        let t = Instant::now();
        let (held, notes) = self.held(&repo, &tip, &base, &remote);
        say.extend(notes.into_iter().map(|n| format!("fleet land: {n}")));
        Self::phase(row, "held", t, ());
        if let Some(why) = held {
            return Err(Stop::new("held", why));
        }
        if self.red_cap_active() {
            let t = Instant::now();
            let trunk_ref = format!("refs/heads/{branch}");
            let res = self.red_cap_check(where_, root, &base, &trunk_ref, &changed, false, row, say);
            Self::phase(row, "red-cap", t, ());
            res?;
        }
        let top = checkout_root(where_).unwrap_or_else(|| where_.to_owned());
        // A project whose proof is its trusted gate (`land.gate_cmd`) runs that gate before its push, never a pre-push
        // hook rung: a dry run names the hook refusal only when no trusted gate is the proof, and an unreadable policy
        // refuses the apply (a dry run writes nothing, so it reads the policy only to tell the two apart).
        let gate_policy = match repogate::policy(&top, &self.fleet_home, &self.fab_home) {
            Ok(pol) => pol,
            Err(why) if req.apply => {
                return Err(Stop::new("push", format!("[fab push-tests] REFUSED: GATE POLICY UNREADABLE: {why}")));
            }
            Err(_) => None,
        };
        let repo_gate = if req.apply { gate_policy.clone() } else { None };
        // land.remote_kind (a project setting, lander/github_pr.rs): github_pr lands this project as one pull request,
        // merged by GitHub at its named status on the exact pushed head; git_push, the default, is the push below.
        let github = github_pr::config(&top, &self.fleet_home, &self.fab_home)
            .map_err(|why| Stop::new("remote", format!("{} UNREADABLE: {why}", github_pr::KIND_KEY)))?;
        // A pull request's named status on its exact head is that land's proof, as a rung is a push's.
        let status_proves = github.as_ref().is_some_and(|g| !g.status_context.is_empty());
        let missing = runs_tests(where_).filter(|_| !status_proves && gate_policy.is_none());
        if req.apply && repo_gate.is_none() {
            if let Some(missing) = &missing {
                return Err(no_test_rung(missing, root));
            }
            // gen3 land/lander.py `if apply: gate_receipt_missing(...)`: a declared gate whose composed tree the
            // receipt ledger does not name refuses here, before the lane is merged and any rung runs.
            self.gate_receipt_missing(where_, &repo, &remote, &branch, &base, &tip)?;
        }
        let t = Instant::now();
        // gen3's order, as a user sees it: a dry run refuses a conflict at the prospective merge, before the lane changes;
        // an apply composes the lane first (gen3's train composed it while boarding) and refuses at the merge itself.
        let (prospective, regenerated) = if req.apply {
            let (_merged, regenerated) = self.merge(where_, &repo, &remote, &branch, &lane, &base, req.seat, say)?;
            let expected = if regenerated { None } else { Some(self.prospective_tree(&repo, where_, &base, &tip)?) };
            (expected, regenerated)
        } else {
            let prospective = self.prospective_tree(&repo, where_, &base, &tip)?;
            let (_merged, regenerated) = self.merge(where_, &repo, &remote, &branch, &lane, &base, req.seat, say)?;
            (if regenerated { None } else { Some(prospective) }, regenerated)
        };
        let _ = regenerated;
        let head = read(repo.resolve_commit("HEAD"), "HEAD").map_err(|s| Stop::new("compose", s.why))?;
        self.verify_composed(&repo, &base, &head, row, prospective.as_deref(), where_)?;
        row.insert("commuted".into(), json!(true));
        Self::phase(row, "merge", t, ());
        row.insert("head".into(), json!(head));
        row.insert("convicting_tests".into(), json!([]));
        if !req.apply {
            row.insert("outcome".into(), json!("dry-run"));
            let refused = missing.map(|m| format!(" (refused there: {})", m.why)).unwrap_or_default();
            say.push(match &github {
                Some(g) => format!(
                    "dry run: would push {} to {remote}/{lane}{refused}, open or reuse its pull request into {branch}, wait for {} on that head, and merge it there",
                    short(&head),
                    if g.status_context.is_empty() { "no status" } else { g.status_context.as_str() }
                ),
                None => format!("dry run: would push {} to {remote}/{branch}{refused}, then fast-forward the shared checkout", short(&head)),
            });
            return Ok(None);
        }
        if let Some(pol) = &repo_gate {
            let merge_tree = row.get("merge_tree").and_then(Value::as_str).unwrap_or("").to_owned();
            match repogate::run_gate(&top, &self.fab_home, &url, &base, &head, &merge_tree, pol) {
                Ok(line) => say.push(line),
                Err(why) => return Err(Stop::new("push", why)),
            }
        }
        let pushing = Pushing {
            where_,
            repo: &repo,
            remote: &remote,
            branch: &branch,
            url: &url,
            lane: &lane,
            tip: &tip,
            station,
            mine: std::slice::from_ref(attempt),
            seat: req.seat,
            worktree: true,
            train: None,
            repo_gate: repo_gate.as_ref().map(|pol| (pol, top.as_path())),
        };
        if let Some(g) = &github {
            return self.pr_land(&pushing, g, base, head, row, say);
        }
        self.push_until(&pushing, base, head, row, say)
    }

    /// The push and its lost-race retries (gen3 land/lander.py `_land`'s push loop): push `head` over `base`, read the
    /// destination back, and attribute what it holds; a push git says a moved trunk refused merges the moved trunk and
    /// pushes again, at most `land.fast.trunk_move_retries` times.
    fn push_until(
        &self,
        p: &Pushing<'_>,
        mut base: String,
        mut head: String,
        row: &mut Map<String, Value>,
        say: &mut Vec<String>,
    ) -> Result<Option<End>, Stop> {
        let s = &self.settings();
        let (where_, repo, remote, branch) = (p.where_, p.repo, p.remote, p.branch);
        let read = |r: Result<Option<String>, String>, what: &str| -> Result<String, Stop> {
            r.map_err(|e| Stop::new("lane", format!("git rev-parse {what} failed: {e}")))?
                .ok_or_else(|| Stop::new("lane", format!("git rev-parse {what} failed: {what} names no commit")))
        };
        let mut spent = 0u32;
        let state_dir = self.state_dir(&project_root(where_));
        loop {
            if p.worktree {
                self.clean_lane(where_)?;
                let now_head = read(repo.resolve_commit("HEAD"), "HEAD").map_err(|s| Stop::new("compose", s.why))?;
                if now_head != head {
                    break Err(Stop::new("compose", "the lane HEAD moved after qualification; compose and qualify it again"));
                }
            }
            let canonical_dest = canonical_destination(where_, p.url);
            let binding = effectcell::Binding {
                dest: canonical_dest.clone(),
                target_ref: format!("refs/heads/{branch}"),
                lane: p.lane.to_owned(),
                old: base.clone(),
                new: head.clone(),
            };
            if s.effect_cell {
                if let Some(receipt_msg) = effectcell::declined_receipt(&state_dir, s.effect_keep_days, &binding) {
                    row.insert("outcome".into(), json!("receipt"));
                    break Err(Stop::new("push", receipt_msg));
                }
            }
            say.push(format!(
                "fleet land: attempt {}: pushing {} over {remote}/{branch} {}; {}",
                spent + 1,
                short(&head),
                short(&base),
                queue_line(p.station, p.mine)
            ));
            let t = Instant::now();
            let queue = s.push_queue.max(s.push_timeout);
            // A PRE-EFFECT EXACT-BASE GUARD (fleet-codex 28269eda): the destination must still name `base` when git updates it,
            // or git refuses the update before any effect (--force-with-lease=<ref>:<base>, read by git as a stale base and
            // answered by the retry below), and the pushed head must descend from `base` exactly, so the one update the lease
            // admits is a fast-forward. The readback after the push stays the attribution, never the guard.
            if exact_descends(where_, &base, &head, s.git_timeout) != Some(true) {
                break Err(Stop::new(
                    "push",
                    format!("the pushed head {} does not descend from {remote}/{branch} {} exactly, so its push would be no fast-forward; nothing was pushed", short(&head), short(&base)),
                ));
            }
            let lease = format!("--force-with-lease=refs/heads/{branch}:{base}");
            self.andon(p.train.unwrap_or(std::slice::from_ref(&p.tip)))?;
            let pushed = pinned_push(where_, p.url, &format!("{head}:refs/heads/{branch}"), &[lease.as_str()], p.seat, p.train.is_some(), queue, s.push_timeout);
            Self::phase(row, if spent == 0 { "push" } else { "requalify" }, t, ());
            row.insert("push_rc".into(), json!(pushed.code));
            say.extend(pushed.lines.iter().cloned());
            if budget_ended(&pushed.lines) {
                // The rung's typed budget line: capacity, no verdict on the change, so a train reads this as refused:budget
                // (never a red); batch.rs persists ceil(N/2) as the next train's width rather than riding a half here
                // (DECISIONS 12-05). gen3 land/lander.py budget_ended (pushtests.BUDGET_ENDED).
                row.insert("budget_ended".into(), json!(true));
            }
            // gen3 0de748bd711a land/lander.py queue_waited's UNPLACED_LINE clause: the export check's graph job held in
            // fabd's queue past land.export_check_place_wait_s ran nothing — a queue fact (refused:queued, a train's
            // no-fault outcome), never a verdict on the change.
            if pushed.lines.iter().any(|l| super::pushhook::export::unplaced_refusal(l)) {
                row.insert("unplaced".into(), json!(true));
            }
            // The lander's own line when its clock, not the hook, ended the push: the refusal's reason, naming where the hook
            // stood (gen3 a38ef044148a), never the hook's first line.
            let timed_out = pushed.expired.map(|clock| {
                super::rung::push_timeout_line(
                    clock,
                    queue.as_secs(),
                    s.push_timeout.as_secs(),
                    &pushed.lines,
                ) + &hook_was(&pushed.lines, s.hook_was_chars)
            });
            if let Some(line) = &timed_out {
                say.push(line.clone());
            }
            if matches!(pushed.expired, Some(git::Expired::Queue)) {
                // No node took the gate job: nothing judged the push, so no lane of it is at fault (a batch reads this).
                row.insert("unplaced".into(), json!(true));
            }
            // git prints its target anonymized (transport_anonymize_url: no userinfo, no scp `user@`), so the readback
            // destination is compared in that spelling: `To example.invalid:org/repo.git` is `git@example.invalid:org/repo.git`.
            if let Some(r) = push_reported_destination(&pushed.lines).filter(|r| canonical_destination(where_, r) != canonical_destination(where_, &git_anonymized(p.url))) {
                row.insert("outcome".into(), json!("unknown:push"));
                let why = format!("push destination mismatch: git push reported target {}, which differs from readback destination {}; no landed outcome is proven", scrub(r, p.url), scrub(p.url, p.url));
                break Err(Stop::new("push", why));
            }
            let current = match self.destination_head(where_, remote, branch, p.url, say) {
                Ok(c) => c,
                Err(stop) => {
                    row.insert("outcome".into(), json!("unknown:push"));
                    break Err(stop);
                }
            };
            row.insert("remote_head".into(), json!(current));
            let holds = repo.is_ancestor(&head, &current, s.walk_max, s.clock_skew).map_err(|e| Stop::new("compose", e))?;
            let told = ref_told(&pushed.lines, &head, branch);
            let accepted = matches!(&told, Told::Accepted(old) if base.starts_with(old.as_str()));
            match push_attribution(pushed.code, accepted, holds, &head, &current) {
                Some(PushAttribution::Carried(tip)) => {
                    row.insert("carried_by".into(), json!(tip));
                    row.insert("outcome".into(), json!("carried"));
                    say.push(format!(
                        "fleet land: NOT LANDED BY THIS RUN — {remote}/{branch} refused this push, and already holds {} through another push (its tip is {}): the work is on main, but this run did not put it there",
                        short(&head),
                        short(tip)
                    ));
                    break Ok(None);
                }
                Some(PushAttribution::Landed { writer_proved }) => {
                    if s.effect_cell {
                        effectcell::record_completed(&state_dir, &binding);
                    }
                    if s.emit_main_debt {
                        if let Some(debt) = self.compute_main_debt(where_, repo, &base, &pushed.lines) {
                            row.insert("main_debt".into(), json!(debt));
                        }
                    }
                    row.insert("pushed".into(), json!(head));
                    row.insert("pushed_ts".into(), json!(now()));
                    row.insert("outcome".into(), json!("landed"));
                    if !writer_proved {
                        row.insert("writer".into(), json!("unproved"));
                        let holds = if current == head { "holds exactly" } else { "contains" };
                        say.push(format!(
                            "writer unproved: git push exited {} and printed no acceptance of {}..{} -> {branch}; {remote}/{branch} {holds} {}, so the lane is on main, but nothing proves this run wrote it",
                            pushed.code,
                            short(&base),
                            short(&head),
                            short(&head)
                        ));
                    }
                    say.push(format!("LANDED {} on {remote}/{branch} (base {})", short(&head), short(&base)));
                    // The push alias has no tracking ref. Only refresh an existing conventional fetch ref when it
                    // names this same destination; never overwrite a concurrent fetch or move its ref backward.
                    refresh_push_tracking(where_, repo, remote, branch, p.url, &current, s.git_timeout);
                    let root = project_root(where_);
                    let t = Instant::now();
                    let (_, said) = shared_ff::fast_forward(
                        &root,
                        branch,
                        &head,
                        shared_ff::follow_detached(&self.fleet_home),
                        s.git_timeout,
                    );
                    Self::phase(row, "shared_ff", t, ());
                    say.push(format!("shared-ff: {said}"));
                    break Ok(None);
                }
                None => {}
            }
            if pushed.code == 0 {
                break Err(Stop::new(
                    "push",
                    format!(
                        "git push exited 0, but remote {remote}/{branch} at {} does not contain pushed tip {}; no landed outcome is proven",
                        short(&current),
                        short(&head)
                    ),
                ));
            }
            if let Some(line) = timed_out {
                break Err(Stop::new("push", line));
            }
            // A retry needs two facts, each from its own source: git's own status line for the pushed ref says a stale base
            // refused it, and the destination, read again, moved off the base this push merged. A moved destination alone
            // is not the cause of a refusal (a red rung while another land moved main stays that rung's refusal), and the
            // words alone are not a move.
            if current == base || told != Told::Stale {
                // A NEW RED its lane's own receipts never ran says the homework the gate would have reused.
                if let Some(line) = self.homework(where_, repo, &head, &base, &pushed.lines) {
                    say.push(line);
                }
                let said = rejection(&pushed.lines);
                let cell_note = if s.effect_cell {
                    let kind = effectcell::refusal_kind(&pushed.lines);
                    effectcell::record_refusal(&state_dir, s.effect_keep_days, &binding, kind, s.effect_infra_retries, &said)
                } else {
                    String::new()
                };
                let why = if current == base {
                    format!("the push was refused, and not by a moved {remote}/{branch}: {said}{cell_note}")
                } else {
                    format!(
                        "the push was refused, and git did not say a stale base refused it, though {remote}/{branch} moved {} -> {} under it: {said}{cell_note}; a refusal the move did not cause is not retried",
                        short(&base),
                        short(&current)
                    )
                };
                break Err(Stop::with("push", why, refusal("push", &said, &[], None, None, &[])));
            }
            if let Some(end) = self.landed_already(where_, remote, branch, &current, row, p.tip) {
                break Ok(Some(end));
            }
            if spent >= s.retries {
                break Err(Stop::new(
                    "push",
                    format!(
                        "{remote}/{branch} moved before or under the push {} time(s) (land.fast.trunk_move_retries {} is spent); run fleet land again",
                        s.retries + 1,
                        s.retries
                    ),
                ));
            }
            say.push(format!(
                "ATTEMPT {} NOT LANDED: {}; {remote}/{branch} moved {} -> {} under it, so this land merges the moved main and pushes again, and the rung judges that merge",
                spent + 1,
                short(&head),
                short(&base),
                short(&current)
            ));
            let t = Instant::now();
            base = current;
            if self.on_main(repo, &head, &base)? {
                row.insert("base".into(), json!(base));
                break Ok(Some(End::OnMain(None)));
            }
            let expected = self.prospective_tree(repo, where_, &base, &head)?;
            head = if p.worktree {
                self.merge(where_, repo, remote, branch, p.lane, &base, p.seat, say)?;
                read(repo.resolve_commit("HEAD"), "HEAD").map_err(|s| Stop::new("compose", s.why))?
            } else {
                let message = format!("Merge {remote}/{branch} into {}\n\n{}", p.lane, provenance(repo, &[&head], p.seat));
                match self.merge_commit(repo, where_, &head, &base, &base, &message, p.seat)? {
                    Ok(merged) => merged,
                    Err(files) => break Err(Stop::new("compose", format!("merging {remote}/{branch} conflicts: {}", files.join(", ")))),
                }
            };
            self.verify_composed(repo, &base, &head, row, Some(&expected), where_)?;
            row.insert("base".into(), json!(base));
            row.insert("head".into(), json!(head));
            // The trusted gate proved (base, head, merged tree) before the first push; this merge is a new binding, which it
            // proves again (an exact-binding receipt reuses, else one run) before any push of it, or the land stops.
            if let Some((pol, top)) = p.repo_gate {
                let merge_tree = row.get("merge_tree").and_then(Value::as_str).unwrap_or("").to_owned();
                match repogate::run_gate(top, &self.fab_home, p.url, &base, &head, &merge_tree, pol) {
                    Ok(line) => say.push(line),
                    Err(why) => break Err(Stop::new("push", why)),
                }
            }
            if let Some(a) = row.entry("requalified").or_insert_with(|| json!([])).as_array_mut() {
                a.push(json!(base));
            }
            Self::phase(row, "requalify", t, ());
            spent += 1;
        }
    }


    /// gen3 land/lander.py clean_lane: the worktree must hold exactly the commit it pushes.
    fn clean_lane(&self, where_: &Path) -> Result<(), Stop> {
        let ran = git::run(
            where_,
            &[
                "--no-optional-locks",
                "status",
                "--porcelain",
                "--untracked-files=normal",
                "--",
                ":(top,exclude,glob)**/.fab-artifacts/**",
            ],
            self.settings().git_timeout,
            &[],
        );
        if !ran.ok() {
            return Err(Stop::new("lane", format!("git --no-optional-locks status failed: {}", ran.said(self.settings().said_chars))));
        }
        let dirty = git::py_strip(&ran.out);
        if dirty.is_empty() {
            return Ok(());
        }
        // The output was stripped, so the first line may have lost its status column: split, never slice (gen3).
        let paths: Vec<String> = dirty
            .lines()
            .filter(|l| !git::py_strip(l).is_empty())
            .map(|l| {
                let t = l.trim_start();
                t.split_once(char::is_whitespace).map(|(_, rest)| rest.trim_start()).unwrap_or(t).to_owned()
            })
            .collect();
        let plain = paths.iter().all(|p| !p.contains(" -> ") && !p.starts_with('"'));
        let why = "the lane worktree has uncommitted or untracked changes";
        let repair = plain.then(|| {
            format!(
                "git add -- {} && git commit",
                paths.iter().map(|p| shell_quote(p)).collect::<Vec<_>>().join(" ")
            )
        });
        Err(Stop::with(
            "lane",
            why.into(),
            refusal("lane", why, &paths, Some(json!({"git status --porcelain --untracked-files=normal": ""})), repair, &[]),
        ))
    }

    /// gen3 land/lander.py _push_target_head: the destination's trunk tip, fetched from the one push URL into this checkout
    /// (`git fetch --dry-run --porcelain`: no ref, no FETCH_HEAD written), never a tracking ref. A shallow checkout gets its
    /// whole history first (gen3 land/lander.py fetch -> _whole_history), since every compose merges onto the tip this read
    /// names and a cut history ends the merge-base walk early.
    fn destination_head(&self, where_: &Path, remote: &str, branch: &str, url: &str, say: &mut Vec<String>) -> Result<String, Stop> {
        let name = format!("fleet-lander-query/{}", fleetd_infra::crypto::hex_encode(&random16()));
        let key = format!("url.{url}.insteadOf");
        let env_owned = git_config_env(&[(&key, &name)]);
        let env: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        self.whole_history(where_, remote, branch, &name, &env, say)?;
        let refspec = format!("+refs/heads/{branch}:refs/fleet-lander-query/tip");
        let ran = git::run(where_, &["fetch", "--dry-run", "--porcelain", "--no-write-fetch-head", &name, &refspec], self.settings().push_timeout, &env);
        let tips: Vec<&str> = ran
            .out
            .lines()
            .filter_map(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                (f.len() == 4 && f[3] == "refs/fleet-lander-query/tip" && is_oid(f[2])).then(|| f[2])
            })
            .collect();
        match (ran.ok(), tips.as_slice()) {
            (true, [tip]) => Ok((*tip).to_owned()),
            _ => Err(Stop::new(
                "push",
                format!(
                    "cannot fetch the push destination for {remote}/{branch}; remote outcome UNKNOWN (1 fetch(es): {})",
                    scrub(&ran.said(self.settings().said_chars), url)
                ),
            )),
        }
    }

    /// gen3 land/lander.py _whole_history: give a shallow checkout its trunk's whole history before a land composes in it,
    /// saying so. THE SHALLOW HUB (gen3 12-03): a shell's `git fetch --depth` wrote the shared checkout's .git/shallow, so
    /// main read as parentless there and every compose refused with git's "refusing to merge unrelated histories" until a
    /// hand `git fetch --unshallow`. A shallow cut is a state of the checkout, never of the lane, so the land repairs it
    /// here, where it reads the trunk it merges onto. `name` is the same insteadOf alias the trunk read fetches through.
    fn whole_history(&self, where_: &Path, remote: &str, branch: &str, name: &str, env: &[(&str, &str)], say: &mut Vec<String>) -> Result<(), Stop> {
        let Some(cut) = shallow_cut(where_, self.settings().git_timeout) else { return Ok(()) };
        say.push(format!("compose: this checkout is shallow ({cut}); fetching {remote}/{branch}'s whole history before it composes"));
        let spec = format!("refs/heads/{branch}");
        let ran = git::run(
            where_,
            &["-c", "maintenance.auto=false", "-c", "gc.auto=0", "fetch", "--unshallow", "--no-tags", "--no-write-fetch-head", name, &spec],
            self.settings().push_timeout,
            env,
        );
        if !ran.ok() && shallow_cut(where_, self.settings().git_timeout).is_some() {
            // Another land's unshallow may have finished first ("on a complete repository"): only a cut still there refuses.
            return Err(Stop::new(
                "compose",
                format!(
                    "this checkout is shallow ({cut}), and `git fetch --unshallow` of {remote}/{branch} failed: {}; a merge on a shallow history reads 'refusing to merge unrelated histories'",
                    ran.said(self.settings().said_chars)
                ),
            ));
        }
        // The repository's long-lived helpers (git cat-file --batch and the merge-tree reader, super::git) read
        // .git/shallow once, when they started: kept, they still see the cut and end every merge-base walk at it. Drop
        // the kept repository, so the next read starts helpers over the whole history (neon 197ecc6e P1).
        self.forget_repo(where_);
        Ok(())
    }

    /// Drop the kept repository of the checkout at `where_`, so its next read starts new helpers.
    fn forget_repo(&self, where_: &Path) {
        let dir = checkout_root(where_).unwrap_or_else(|| where_.to_owned());
        self.repos.lock().unwrap_or_else(|p| p.into_inner()).remove(&dir);
    }

    /// gen3 land/lander.py on_main: whether merging `commit` into `trunk` leaves the trunk's tree as it is. A conflict or
    /// an unreadable answer is false, so the land meets the step that handles it.
    fn on_main(&self, repo: &Repo, commit: &str, trunk: &str) -> Result<bool, Stop> {
        let Ok(merged) = repo.merge_tree(trunk, commit) else { return Ok(false) };
        let Ok(tree) = repo.commit(trunk).map(|c| c.tree) else { return Ok(false) };
        Ok(merged.clean && merged.tree == tree)
    }

    /// gen3 land/lander.py prospective_tree: git's merge tree on the trunk tip, before the lane changes. A conflict refuses
    /// in gen3's words, which quote git merge-tree's own -z answer (read once, on this refusal path alone).
    fn prospective_tree(&self, repo: &Repo, where_: &Path, base: &str, tip: &str) -> Result<String, Stop> {
        match repo.merge_tree(base, tip) {
            Ok(m) if m.clean => return Ok(m.tree),
            _ => {}
        }
        // A conflict only in files the destination declares append-only is joined (gen3 fe2c4d8964d7); a clash the rule
        // does not join refuses naming it; anything else is git's conflict, refused below as before.
        let joined = match self.derived_join(where_, base, tip) {
            derived::Joined::Ok { tree, .. } => return Ok(tree),
            derived::Joined::Refuse(why) | derived::Joined::Unknown(why) | derived::Joined::NotMine(why) => Some(why),
            derived::Joined::Off => None,
        };
        let ran = git::run(where_, &["merge-tree", "--write-tree", "-z", base, tip], self.settings().git_timeout, &[]);
        let mut said = ran.said(self.settings().said_chars);
        if let Some(why) = joined {
            said = format!("{why}; {said}");
        }
        let unmerged: Vec<&str> = ran
            .out
            .split('\0')
            .filter(|part| {
                let b = part.as_bytes();
                b.len() > 9 && b[..6].iter().all(|c| (b'0'..=b'7').contains(c)) && b[6] == b' ' && part.contains('\t')
            })
            .collect();
        let hunks = conflicts(&unmerged);
        Err(Stop::with(
            "compose",
            format!("prospective merge conflicts or could not be read: {said}"),
            refusal(
                "merge_conflict",
                &said,
                &[format!("{}..{}", short(base), short(tip))],
                None,
                Some(format!("git merge --no-edit {base}")),
                &hunks,
            ),
        ))
    }

    /// gen3 land/lander.py gate_receipt_missing: refuse (Stop "tests") before any rung starts when the tree this land
    /// would push (`tip` merged onto `base`) declares a gate command and the receipt ledger names no receipt for it.
    ///
    /// The push-tests rung refuses that tree the same way once it runs, and every retry meets the same refusal until
    /// `fab gate` records one; this is one merge-tree, one gate.json read and one index lookup, so a land does not pay
    /// a proof and five rung runs to learn it (gen3 52281c41c50e). A tree the ledger does name, a conflict, an unread
    /// declaration or an unread ledger goes on to the rung, which stays the one judge of a receipt that exists. A
    /// repository whose proof is its trusted land.gate_cmd never asks the tree's gate.json: the caller passes
    /// `repo_gate.is_none()`.
    fn gate_receipt_missing(
        &self,
        where_: &Path,
        repo: &Repo,
        remote: &str,
        branch: &str,
        base: &str,
        tip: &str,
    ) -> Result<(), Stop> {
        let s = self.settings();
        let Ok(merged) = repo.merge_tree(base, tip) else { return Ok(()) };
        if !merged.clean {
            return Ok(());
        }
        let tree = merged.tree;
        let Ok(base_commit) = repo.commit(base) else { return Ok(()) };
        if tree == base_commit.tree {
            return Ok(());
        }
        if !matches!(crate::gate_reuse::declared_gate(where_, &tree, s.git_timeout), Ok(Some(_))) {
            return Ok(());
        }
        if !matches!(crate::gate_ledger::tree_named(&self.fab_home, &tree), Some(false)) {
            return Ok(());
        }
        // A tree whose declaration names shards may stand on its shards' receipts, none of which need name this tree: the
        // rung, which recomputes each shard's inputs, is its one judge (gate_shards.rs).
        if crate::gate_reuse::declares_named_shards(where_, &tree, s.git_timeout)
            && crate::gate_run::GateSettings::read(&self.fab_home, std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())).shard_reuse
        {
            return Ok(());
        }
        let tip_tree = repo.commit(tip).map(|c| c.tree).unwrap_or_default();
        let make = if tip_tree == tree {
            "run `fab gate` in this lane's clean checkout (its tree is that tree)".to_owned()
        } else {
            format!(
                "merge the trunk into the lane first (`git merge {remote}/{branch}` at {}), so the lane's own tree is that tree, then run `fab gate` in its clean checkout",
                short(base)
            )
        };
        let why = format!(
            "declared gate receipt: no receipt for tree {tree} ({} merged onto {remote}/{branch} {}), and no rung was started. Retrying `fleet land` cannot help until a receipt exists for that tree: {make}, then `fleet land --apply` again. A trunk that moves before then makes a new tree, which needs its own receipt",
            short(tip),
            short(base),
        );
        let witness = refusal("tests", &why, &[], None, Some("fab gate".to_owned()), &[]);
        Err(Stop::with("tests", why, witness))
    }

    /// gen3 land/lander.py merge: merge the trunk into the lane unless the lane holds it. Supports `land.main_first`
    /// (trunk as first parent) and `land.regen_cmd` (regenerate `land-regen` files inside the merge commit; exit 17 refuses).
    /// Returns `(merged, regenerated)`.
    #[allow(clippy::too_many_arguments)]
    fn merge(
        &self,
        where_: &Path,
        repo: &Repo,
        remote: &str,
        branch: &str,
        lane: &str,
        trunk: &str,
        seat: Option<&str>,
        say: &mut Vec<String>,
    ) -> Result<(bool, bool), Stop> {
        let head = repo
            .resolve_commit("HEAD")
            .ok()
            .flatten()
            .ok_or_else(|| Stop::new("compose", "resolving source HEAD: HEAD names no commit"))?;
        let first = self.main_first(where_).map_err(|why| Stop::new("compose", why))?;
        let already = repo.is_ancestor(trunk, &head, self.settings().walk_max, self.settings().clock_skew).unwrap_or(false);
        if already {
            let parents = self.commit_parents(where_, "HEAD").unwrap_or_default();
            if !first || parents.first().map(String::as_str) == Some(trunk) || head == trunk {
                return Ok((false, false));
            }
        }
        let message = format!("Merge {remote}/{branch} into {lane}\n\n{}", provenance(repo, &[&head], seat));
        let identity = commit_identity(where_, seat, self.settings().git_timeout);
        let env: Vec<(&str, &str)> = identity.iter().map(|(k, v)| (*k, v.as_str())).collect();
        if first && already {
            let mf_msg = format!("Merge {lane} into {remote}/{branch}\n\n{}", provenance(repo, &[&head], seat));
            self.put_main_first(where_, trunk, Some(&head), Some(&mf_msg), &env)
                .map_err(|why| Stop::new("compose", why))?;
            say.push(format!("compose: {lane} already holds {remote}/{branch} {}; landed as a main-first merge onto it", short(trunk)));
            return Ok((true, false));
        }
        let regen = self
            .regen_policy(where_)
            .map_err(|why| Stop::new("compose", format!("this project's regeneration cannot run: {why}")))?
            .is_some();
        let mut merge_args = vec!["merge", "-q", "--no-edit"];
        if regen {
            merge_args.extend(["--no-commit", "--no-ff"]);
        }
        merge_args.extend(["-m", &message, trunk]);
        let ran = git::run(where_, &merge_args, self.settings().git_timeout, &env);
        let mut joined = None;
        if !ran.ok() {
            // The same join the prospective merge read (gen3 derivedmerge.write): the destination side is the trunk.
            match self.derived_join(where_, trunk, &head) {
                derived::Joined::Ok { detail, files: Some(files), .. } => {
                    if let Err(e) = self.write_joined(where_, &files) {
                        joined = Some(format!("the joined files could not be written: {e}"));
                    } else {
                        let regenerated = self.commit_merge(where_, trunk, regen, first, &env, say)?;
                        say.push(format!("compose: merged {remote}/{branch} {}; {detail}", short(trunk)));
                        return Ok((true, regenerated));
                    }
                }
                derived::Joined::Refuse(why) | derived::Joined::Unknown(why) | derived::Joined::NotMine(why) => joined = Some(why),
                derived::Joined::Ok { .. } | derived::Joined::Off => {}
            }
        }
        if !ran.ok() {
            let files = git::run(where_, &["diff", "--name-only", "--diff-filter=U", "-z"], self.settings().git_timeout, &[]);
            let files: Vec<String> = files.out.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect();
            let unmerged = git::run(where_, &["ls-files", "--unmerged", "-z"], self.settings().git_timeout, &[]);
            let records: Vec<&str> = unmerged.out.split('\0').filter(|r| !r.is_empty()).collect();
            let hunks = conflicts(&records);
            let _ = git::run(where_, &["merge", "--abort"], self.settings().git_timeout, &[]);
            let mut why = format!(
                "merging {remote}/{branch} conflicts: {}",
                if files.is_empty() { ran.said(self.settings().said_chars) } else { files.join(", ") }
            );
            if let Some(joined) = joined {
                why = format!("{why}; {joined}");
            }
            let witness = refusal("merge_conflict", &why, &[], None, Some(format!("git merge --no-edit {trunk}")), &hunks);
            return Err(Stop::with("compose", why, witness));
        }
        let regenerated = if regen {
            self.commit_merge(where_, trunk, true, first, &env, say)?
        } else {
            if first {
                self.put_main_first(where_, trunk, None, None, &env)
                    .map_err(|why| Stop::new("compose", why))?;
            }
            false
        };
        say.push(format!("compose: merged {remote}/{branch} {}", short(trunk)));
        Ok((true, regenerated))
    }

    /// Commit the merge in progress at `where_`, regenerating `land-regen` files first when enabled, and rewriting
    /// trunk-first when `first` is set. Any failure aborts the merge leaving the lane untouched.
    fn commit_merge(
        &self,
        where_: &Path,
        trunk: &str,
        regen: bool,
        first: bool,
        env: &[(&str, &str)],
        say: &mut Vec<String>,
    ) -> Result<bool, Stop> {
        let mut regenerated = false;
        if regen {
            match self.regenerate(where_, trunk, trunk) {
                derived::RegenOutcome::Ok(Some(detail)) => {
                    regenerated = true;
                    say.push(format!("compose: {detail}"));
                }
                derived::RegenOutcome::Ok(None) => {}
                derived::RegenOutcome::Refuse(detail) => {
                    let _ = git::run(where_, &["merge", "--abort"], self.settings().git_timeout, &[]);
                    return Err(Stop::new("compose", format!("the regeneration over the merge of {} refused it: {detail}", short(trunk))));
                }
                derived::RegenOutcome::Unknown(detail) => {
                    let _ = git::run(where_, &["merge", "--abort"], self.settings().git_timeout, &[]);
                    return Err(Stop::new("compose", format!("the regeneration over the merge of {} gave no verdict: {detail}", short(trunk))));
                }
            }
        }
        let made = git::run(where_, &["commit", "-q", "--no-edit"], self.settings().git_timeout, env);
        if !made.ok() {
            let _ = git::run(where_, &["merge", "--abort"], self.settings().git_timeout, &[]);
            return Err(Stop::new("compose", format!("git commit: {}", made.said(self.settings().said_chars))));
        }
        if first {
            self.put_main_first(where_, trunk, None, None, env)
                .map_err(|why| Stop::new("compose", why))?;
        }
        Ok(regenerated)
    }

    /// gen3 land/lander.py _verify_composed: refuse a merge that dropped the lane's changes or wrote another tree than the
    /// prospective merge, and record every path the push carries.
    fn verify_composed(
        &self,
        repo: &Repo,
        base: &str,
        head: &str,
        row: &mut Map<String, Value>,
        expected: Option<&str>,
        where_: &Path,
    ) -> Result<(), Stop> {
        let tree = |c: &str| repo.commit(c).map(|c| c.tree).map_err(|e| Stop::new("compose", format!("git rev-parse failed: {e}")));
        let (base_tree, head_tree) = (tree(base)?, tree(head)?);
        if head_tree == base_tree {
            return Err(Stop::new(
                "compose",
                format!(
                    "merging onto {} dropped all lane changes (composed tree equals trunk tree {}); check .gitattributes merge drivers or rebase/merge by hand",
                    short(base),
                    short(&base_tree)
                ),
            ));
        }
        if let Some(expected) = expected {
            if head_tree != expected {
                return Err(Stop::new(
                    "compose",
                    format!("composed tree {head_tree} differs from prospective merge tree {expected}; qualify the actual merge first"),
                ));
            }
        }
        row.insert("merge_tree".into(), json!(head_tree));
        let landed = self.diff_names(where_, base, head, "compose")?;
        let changed = row.entry("changed").or_insert_with(|| json!([]));
        if let Some(list) = changed.as_array_mut() {
            for path in landed {
                if !list.iter().any(|p| p.as_str() == Some(&path)) {
                    list.push(json!(path));
                }
            }
        }
        Ok(())
    }

    /// A merge of `theirs` into `ours` as `git merge --no-ff -m MESSAGE` writes it, with no worktree: git's merge tree,
    /// parents `ours` then `theirs`, the message with its one closing newline, the identity `commit_identity` names.
    /// Ok(Ok(commit)), or Ok(Err(each conflicted path once)) when the two do not merge clean. A conflict only in files the
    /// destination declares append-only is joined (derived.rs), `dest` naming which of the two is the destination's side;
    /// a clash the rule does not join is named after the paths.
    #[allow(clippy::too_many_arguments)]
    fn merge_commit(
        &self,
        repo: &Repo,
        where_: &Path,
        ours: &str,
        theirs: &str,
        dest: &str,
        message: &str,
        seat: Option<&str>,
    ) -> Result<Result<String, Vec<String>>, Stop> {
        let mut merged = repo.merge_tree(ours, theirs).map_err(|e| Stop::new("compose", format!("git merge-tree failed: {e}")))?;
        if !merged.clean {
            let lane = if dest == ours { theirs } else { ours };
            match self.derived_join(where_, dest, lane) {
                derived::Joined::Ok { tree, .. } => merged.tree = tree,
                derived::Joined::Refuse(why) | derived::Joined::Unknown(why) | derived::Joined::NotMine(why) => {
                    return Ok(Err(merged.conflicted.into_iter().chain([why]).collect()))
                }
                derived::Joined::Off => return Ok(Err(merged.conflicted)),
            }
        }
        let bound = self.settings().git_timeout;
        let identity = commit_identity(where_, seat, bound);
        let env: Vec<(&str, &str)> = identity.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let text = format!("{}\n", message.trim_end());
        let made = git::run_input(where_, &["commit-tree", &merged.tree, "-p", ours, "-p", theirs, "-F", "-"], bound, &env, Some(text.as_bytes()));
        let sha = git::py_strip(&made.out);
        if !made.ok() || !is_oid(sha) {
            return Err(Stop::new("compose", format!("git commit-tree failed: {}", made.said(self.settings().said_chars))));
        }
        Ok(Ok(sha.to_owned()))
    }

    fn diff_names(&self, where_: &Path, a: &str, b: &str, stage: &'static str) -> Result<Vec<String>, Stop> {
        let ran = git::run(where_, &["diff", "--name-only", "--no-renames", a, b], self.settings().git_timeout, &[]);
        if !ran.ok() {
            return Err(Stop::new(stage, format!("git diff --name-only failed: {}", ran.said(self.settings().said_chars))));
        }
        Ok(ran.out.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect())
    }

    /// Count untested reruns from the push rung that main's tip holds no pass receipt for (gen3 28a982626d39,
    /// gated behind `land.custody.emit_main_debt`, ea9fad7de031).
    fn compute_main_debt(&self, where_: &Path, repo: &Repo, base: &str, lines: &[String]) -> Option<usize> {
        let untested: Vec<String> = lines
            .iter()
            .filter_map(|l| l.trim().strip_prefix("[fab push-tests] UNTESTED-RERUN:"))
            .flat_map(|rest| rest.split_whitespace().map(str::to_owned))
            .collect();
        if untested.is_empty() {
            return None;
        }
        let base_tree = repo.commit(base).ok().map(|c| c.tree)?;
        let green = self.receipts().and_then(|r| r.ran(where_, &[base_tree])).unwrap_or_default();
        let debt = untested
            .iter()
            .filter(|m| {
                !green.iter().any(|g| g == *m || g.starts_with(&format!("{m}.")) || m.starts_with(&format!("{g}.")))
            })
            .count();
        (debt > 0).then_some(debt)
    }
}

/// One applied land's place on its station, from submission to its end: dropped, it leaves the line, so a refusal on any
/// path leaves nothing waiting.
struct Ticket<'a> {
    station: &'a Station,
    attempts: Vec<String>,
}

/// An applied land's ticket and turn. Field order retires the ticket before releasing the turn, including on unwind.
struct Ride<'a, Turn = MutexGuard<'a, ()>> {
    ticket: Ticket<'a>,
    _turn: Turn,
}

impl<'a> Ticket<'a> {
    /// Atomically check for a live incumbent holding `tip` or `lane` and, if none exists, enqueue this attempt under
    /// `station.line`'s single lock so two concurrent applied lands cannot race into two tickets.
    fn submit_or_incumbent(station: &'a Station, tip: &str, lane: &str, attempt: &str) -> Result<Ticket<'a>, Waiter> {
        {
            let mut line = station.line.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(holder) = line.incumbent(tip, lane) {
                return Err(holder);
            }
            line.waiting.push(Waiter { attempt: attempt.to_owned(), tip: tip.to_owned(), lane: lane.to_owned() });
        }
        let (lock, cv) = &*station.wait_signal;
        let mut seq = lock.lock().unwrap_or_else(|p| p.into_inner());
        *seq = seq.wrapping_add(1);
        cv.notify_all();
        Ok(Ticket { station, attempts: vec![attempt.to_owned()] })
    }

    /// One ticket for several lands that ride one turn together (a batch's members), each waiting in the line under its
    /// own attempt, so a withdrawal takes one member out and leaves the others.
    fn submit_all(station: &'a Station, waiters: Vec<Waiter>) -> Ticket<'a> {
        let attempts = waiters.iter().map(|w| w.attempt.clone()).collect();
        let mut line = station.line.lock().unwrap_or_else(|p| p.into_inner());
        line.waiting.extend(waiters);
        Ticket { station, attempts }
    }

    /// Take the turn without holding the line lock, then board unless the ticket was pulled while waiting.
    fn board(self) -> Result<Ride<'a>, String> {
        let (ride, mut pulled) = self.board_all();
        match pulled.pop() {
            Some((_, why)) => Err(why),
            None => Ok(ride),
        }
    }

    /// Take the turn, then board every attempt not pulled while it waited; the pulled ones, each with its withdrawal's
    /// words, leave the line and ride nothing.
    fn board_all(self) -> (Ride<'a>, Vec<(String, String)>) {
        let station = self.station;
        let turn = station.turn.lock().unwrap_or_else(|p| p.into_inner());
        let ride = Ride { ticket: self, _turn: turn };
        let mut line = station.line.lock().unwrap_or_else(|p| p.into_inner());
        let mut pulled = Vec::new();
        for attempt in &ride.ticket.attempts {
            match line.pulled.remove(attempt) {
                Some(why) => pulled.push((attempt.clone(), why)),
                None => line.riding.push(attempt.clone()),
            }
        }
        (ride, pulled)
    }
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        let mut line = self.station.line.lock().unwrap_or_else(|p| p.into_inner());
        let mine = |a: &String| self.attempts.contains(a);
        line.waiting.retain(|w| !mine(&w.attempt));
        line.pulled.retain(|a, _| !mine(a));
        line.riding.retain(|a| !mine(a));
    }
}

/// gen3 land/lander.py _queue_line, from the station's own line: the other lands waiting on this destination.
fn queue_line(station: &Station, mine: &[String]) -> String {
    let line = station.line.lock().unwrap_or_else(|p| p.into_inner());
    let others = line.waiting.iter().filter(|w| !mine.contains(&w.attempt)).count();
    if others == 0 {
        "no other land in flight".into()
    } else {
        format!("behind {others} other land(s) in flight")
    }
}

/// Exact object ancestry for the push and batch guards. An unreadable graph is not proof of a relationship.
fn exact_descends(where_: &Path, base: &str, head: &str, bound: Duration) -> Option<bool> {
    let [replace, fetch] = crate::gate_reuse::PINNED_GIT;
    let env = [replace, fetch, ("GIT_GRAFT_FILE", "/dev/null")];
    match git::run(where_, &["merge-base", "--is-ancestor", base, head], bound, &env).code {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

/// Who the destination's readback says put the pushed head there (gen3 land/lander.py, task/11898 and the 12-02 reconciliation).
#[derive(Debug, PartialEq, Eq)]
enum PushAttribution<'a> {
    /// The destination holds the head, and the push succeeded or the destination holds exactly that head: the lane is on
    /// main, and this land says LANDED. Only Git's acceptance of this ref proves this run wrote it; a successful command
    /// can be a no-op if another writer put the head there first.
    Landed { writer_proved: bool },
    /// The push did not succeed, and the destination holds a different commit that contains the head: another path
    /// carried it, so this run did not land it (exit 1, NOT LANDED BY THIS RUN, naming that commit).
    Carried(&'a str),
}

fn push_attribution<'a>(code: i32, accepted: bool, holds: bool, head: &str, current: &'a str) -> Option<PushAttribution<'a>> {
    if !holds {
        None
    } else if code != 0 && current != head {
        Some(PushAttribution::Carried(current))
    } else {
        Some(PushAttribution::Landed { writer_proved: accepted })
    }
}

/// What git itself said of the pushed ref, read from its status table after the last `To ` line (a hook's lines come
/// before it), for the line whose source is the full pushed head and whose destination is the trunk branch.
#[derive(Debug, PartialEq, Eq)]
enum Told {
    /// `<old>..<new>  <head> -> <branch>`: git updated the ref from `<old>` (abbreviated; the caller compares it with the
    /// base it pushed over).
    Accepted(String),
    /// `! [rejected] ... (fetch first | non-fast-forward | stale info)` or `! [remote rejected] ... (incorrect old value
    /// provided | cannot lock ref ...)`: the destination was not at the base the push expected.
    Stale,
    /// Anything else, or no line for this ref (a hook refused before git sent anything).
    Other,
}

fn ref_told(lines: &[String], head: &str, branch: &str) -> Told {
    let Some(last) = lines.iter().rposition(|l| l.starts_with("To ")) else { return Told::Other };
    let ours = |src: &str, dst: &str| src == head && (dst == branch || dst.strip_prefix("refs/heads/") == Some(branch));
    for line in &lines[last + 1..] {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix("! ") {
            let rest = rest.trim_start();
            let (kind, after) = match rest.split_once(']') {
                Some((k, a)) => (k.trim_start_matches('['), a.trim_start()),
                None => continue,
            };
            let Some((refs, reason)) = after.split_once(" (") else { continue };
            let mut words = refs.split_whitespace();
            let (Some(src), Some("->"), Some(dst)) = (words.next(), words.next(), words.next()) else { continue };
            if !ours(src, dst) {
                continue;
            }
            let reason = reason.strip_suffix(')').unwrap_or(reason);
            let stale = match kind {
                "rejected" => matches!(reason, "fetch first" | "non-fast-forward" | "stale info"),
                "remote rejected" => reason == "incorrect old value provided" || reason.starts_with("cannot lock ref"),
                _ => false,
            };
            return if stale { Told::Stale } else { Told::Other };
        }
        let mut words = t.trim_start_matches('+').split_whitespace();
        let (Some(range), Some(src), Some("->"), Some(dst)) = (words.next(), words.next(), words.next(), words.next()) else {
            continue;
        };
        let Some((old, new)) = range.split_once("...").or_else(|| range.split_once("..")) else { continue };
        if ours(src, dst) && head.starts_with(new) && !old.is_empty() && !new.is_empty() {
            return Told::Accepted(old.to_owned());
        }
    }
    Told::Other
}


/// The push-tests rung's line prefix (gen3 land/pushhook/pushtests.py TEST_RUNG; `note` writes every verdict line under it).
pub(crate) const RUNG: &str = "[fab push-tests] ";

/// The rung's refusal, typed as the producer types it (gen3 pushtests.py at 8954d856): NEW RED is its one completed,
/// affirmative red verdict on the pushed tree (RED_REFUSALS' first word; :5940, :6144, :6152). Every other REFUSED it
/// writes judged nothing about the change: NOT THE PUSHED TREE, NOTHING RAN (:233, :4885, a race or a checkout change),
/// NOTHING RAN, RED UNANSWERED (no rerun alone or main comparison finished), a budget, a precondition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RungRefusal {
    NewRed,
    NoJudgment,
}

/// The rung refusal one output line carries, if it is the rung's REFUSED line.
pub(crate) fn rung_refusal(line: &str) -> Option<RungRefusal> {
    let said = git::py_strip(line).strip_prefix(RUNG)?.strip_prefix("REFUSED")?;
    Some(if said.starts_with(": NEW RED,") || said == ": NEW RED" { RungRefusal::NewRed } else { RungRefusal::NoJudgment })
}

/// gen3 pushtests.py BUDGET_ENDED: the rung's typed line beside a refusal its budget caused (tree audits or every module
/// left unrun by a job the budget cut). A capacity fact and no verdict on the change: the same change runs what was left
/// on the next land, and a train refused with it judges no member (NO_FAULT), its one derived bound the halving.
const BUDGET_ENDED: &str = "BUDGET ENDED, NO VERDICT ON THE CHANGE:";

/// gen3 land/lander.py budget_ended: whether a push's output carries the rung's typed budget line (`RUNG BUDGET_ENDED`
/// as `note` writes it), which marks the refusal as capacity and no member's fault.
pub(crate) fn budget_ended(lines: &[String]) -> bool {
    let mark = format!("{RUNG}{BUDGET_ENDED}");
    lines.iter().any(|l| git::py_strip(l).starts_with(&mark))
}


/// gen3 land/lander.py _hook_was: `; the hook was at: <its last line>` for a push the lander ended, or "" when the hook said
/// nothing: where the push stood when its clock ran out, so the refusal names the stage that spent the wall and not
/// whichever leg spoke first. 12-04 (gen3 a38ef044148a): four trains the driver's hold ended were recorded as the leak
/// scanner's provenance line, the hook's first, and sent a fix at a scanner that had skipped its scan in 0.7 s.
fn hook_was(lines: &[String], clip: usize) -> String {
    let Some(last) = lines.iter().rev().map(|l| l.trim()).find(|l| !l.is_empty()) else {
        return String::new();
    };
    if last.chars().count() <= clip {
        format!("; the hook was at: {last}")
    } else {
        format!("; the hook was at: {}...", last.chars().take(clip).collect::<String>())
    }
}

/// gen3 land/lander.py refusal: the hook's own REFUSED line, else git's rejection line, else git's first line. A push the
/// lander's own clock ended never reaches here: its line is the refusal (`hook_was`).
fn rejection(lines: &[String]) -> String {
    lines
        .iter()
        .find(|l| l.contains("] REFUSED"))
        .map(|l| git::py_strip(l).to_owned())
        .or_else(|| {
            lines
                .iter()
                .find(|l| git::py_strip(l).starts_with("! [rejected]") || git::py_strip(l).starts_with("! [remote rejected]"))
                .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        })
        .or_else(|| lines.iter().map(|l| git::py_strip(l)).find(|l| !l.is_empty()).map(str::to_owned))
        .unwrap_or_else(|| "no diagnostic".into())
}

/// gen3 land/pushhook/pushtests.py RUNNING: the line the hook relays when its gate job has a node, which starts the push's
/// own wall. The rung's own job watch (pushtests/job.rs) reads the same lines on its client's stream.
pub(crate) fn rung_running(line: &str) -> bool {
    if line.starts_with("fab-run: node admission acquired") {
        return true;
    }
    let Some(rest) = line.strip_prefix("fab: job ") else { return false };
    let Some((job, tail)) = rest.split_once(':') else { return false };
    !job.is_empty()
        && !job.contains(char::is_whitespace)
        && tail.strip_prefix(" RUNNING").is_some_and(|after| after.chars().next().is_none_or(|c| !(c.is_alphanumeric() || c == '_')))
}

/// gen3 land/pushhook/pushtests.py QUEUED (`^fab: job \S+:? (ACCEPTED|DISPATCHED)\b`): the client's line while its job
/// waits for a node. After RUNNING it is a re-placement, which the rung's job watch (pushtests/job.rs) relays as
/// PUSH-REPLACED (gen3 8bbbad8e4c6b).
pub(crate) fn rung_queued(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("fab: job ") else { return false };
    let Some((job, tail)) = rest.split_once(' ') else { return false };
    let job = job.strip_suffix(':').unwrap_or(job);
    if job.is_empty() || job.contains(char::is_whitespace) {
        return false;
    }
    ["ACCEPTED", "DISPATCHED"].iter().any(|stage| {
        tail.strip_prefix(stage).is_some_and(|after| after.chars().next().is_none_or(|c| !(c.is_alphanumeric() || c == '_')))
    })
}

/// gen3 land/lander.py _scrub: a URL and any URL's userinfo out of a transport error.
fn scrub(text: &str, url: &str) -> String {
    let text = if url.is_empty() { text.to_owned() } else { text.replace(url, "<push destination>") };
    let mut out = String::new();
    let mut rest = text.as_str();
    while let Some(i) = rest.find("://") {
        out.push_str(&rest[..i + 3]);
        rest = &rest[i + 3..];
        let end = rest.find(|c: char| c == '/' || c == '@' || c.is_whitespace()).unwrap_or(rest.len());
        if rest[end..].starts_with('@') && end > 0 {
            out.push_str("***@");
            rest = &rest[end + 1..];
        }
    }
    out.push_str(rest);
    out
}

fn random16() -> [u8; 16] {
    fleetd_infra::crypto::random_bytes::<16>().unwrap_or_else(|_| {
        let n = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        n.to_le_bytes()
    })
}

/// The target printed on git push's last `To <dest>` or `error: failed to push some refs to '<dest>'` line, if any.
fn push_reported_destination(lines: &[String]) -> Option<&str> {
    let dest = lines.iter().rev().find_map(|l| l.strip_prefix("To "))
        .or_else(|| lines.iter().rev().find_map(|l| l.strip_prefix("error: failed to push some refs to '")?.strip_suffix('\'')))?;
    let dest = git::py_strip(dest);
    (!dest.is_empty()).then_some(dest)
}

/// Append `(key, value)` pairs to any inherited `GIT_CONFIG_COUNT` entries for one git child.
pub(crate) fn git_config_env(extra: &[(&str, &str)]) -> Vec<(String, String)> {
    let base: usize = std::env::var("GIT_CONFIG_COUNT").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut env = vec![("GIT_CONFIG_COUNT".into(), (base + extra.len()).to_string())];
    for (i, (k, v)) in extra.iter().enumerate() {
        env.extend([(format!("GIT_CONFIG_KEY_{}", base + i), (*k).to_owned()), (format!("GIT_CONFIG_VALUE_{}", base + i), (*v).to_owned())]);
    }
    env
}

/// Run `git push` pinned to the single resolved `url` so push, readback, and lock cannot diverge across `pushInsteadOf`,
/// `insteadOf`, worktree/include config, or edits: the push names a fresh alias (a '/' in it, so no remote section or
/// remotes file can name it) that this call's environment maps WHOLE to `url` by one `url.<url>.insteadOf`. That is the
/// one pin the pre-push shared-history and host-path rungs prove (gen3 hostpath_guard.py `_pin`: git's $1 is the alias,
/// $2 is `url`). A push to the remote's name with an overridden `remote.<name>.pushurl` (12-06 a5b3845551) read there as
/// "a pushurl that differs from url", and every land through the rung was refused (clockdag bc982a94, 12-11 06:00Z).
#[allow(clippy::too_many_arguments)]
pub(crate) fn pinned_push(where_: &Path, url: &str, refspec: &str, extra_args: &[&str], seat: Option<&str>, train: bool, queue: Duration, wall: Duration) -> git::Pushed {
    let alias = format!("fleet-lander-push/{}", fleetd_infra::crypto::hex_encode(&random16()));
    let instead_key = format!("url.{url}.insteadOf");
    let mut owned: Vec<(String, String)> = land_push_env(seat, train).into_iter().map(|(k, v)| (k.into(), v.into())).collect();
    owned.extend(git_config_env(&[(&instead_key, &alias)]));
    let env: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let mut args = vec!["push"];
    args.extend_from_slice(extra_args);
    args.extend([alias.as_str(), refspec]);
    git::push(where_, &args, &env, queue, wall, rung_running)
}

/// What a land's push carries to its hook (gen3 land/lander.py _push, land/revert.py push_revert): FAB_PUSH_IS_LAND=1, the
/// mark that this push is a land, so the hook's push-tests rung judges it as one and its plain-push guard (the BNW lease)
/// stands aside; and FLEET_CHAT_NAME, the seat the hook's land row names (land/landrow.py seat_of), the proved caller's here,
/// else empty (an unnamed seat), never the front's own. gen3 74cba97cd872: a land TRAIN's push under the station lock also
/// carries FAB_PUSH_TRAIN=1, so its rung jobs ask push.train_min_core_speed; every other push names the variable empty,
/// so an inherited FAB_PUSH_TRAIN can never mark a lane's proof (gen3's env scrub, kept as an explicit override).
fn land_push_env(seat: Option<&str>, train: bool) -> [(&'static str, &str); 3] {
    [("FAB_PUSH_IS_LAND", "1"), ("FLEET_CHAT_NAME", seat.unwrap_or("")), ("FAB_PUSH_TRAIN", if train { "1" } else { "" })]
}

/// The identity a commit the service writes in `where_` carries (a land's merge, a revert): the checkout's own when git
/// reads one there (gen3 committed with the caller's identity), else the proved seat's, `<seat> <<seat>@example.invalid>`
/// ("fleet-land" with no seat; RFC 2606's reserved domain, the synthetic form the leak check names), so a front whose environment names no identity still commits, as the seat that asked.
fn commit_identity(where_: &Path, seat: Option<&str>, bound: Duration) -> Vec<(&'static str, String)> {
    if git::run(where_, &["var", "GIT_COMMITTER_IDENT"], bound, &[]).ok() && git::run(where_, &["var", "GIT_AUTHOR_IDENT"], bound, &[]).ok() {
        return Vec::new();
    }
    let name = seat.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("fleet-land").to_owned();
    let email = format!("{name}@example.invalid");
    vec![
        ("GIT_AUTHOR_NAME", name.clone()),
        ("GIT_AUTHOR_EMAIL", email.clone()),
        ("GIT_COMMITTER_NAME", name),
        ("GIT_COMMITTER_EMAIL", email),
    ]
}

/// gen3 land/lander.py on_trunk_branch: the lane step's refusal for a land run from the trunk branch itself, else None.
fn on_trunk_branch(lane: &str, branch: &str, tip: &str) -> Option<Stop> {
    if lane != branch {
        return None;
    }
    let why = format!("HEAD is on {branch} itself; land from a lane branch");
    let witness = refusal(
        "lane",
        &why,
        &[format!("HEAD -> {branch}")],
        Some(json!({"git branch --show-current": format!("any branch other than {branch}")})),
        Some(format!("git switch -c lane/{}", short(tip))),
        &[],
    );
    Some(Stop::with("lane", why, witness))
}

/// Why a checkout's pre-push runs no test rung ([`runs_tests`]): `leak` when the hook is the leak profile's own sealed pre-push
/// (commitguard hooks.rs), which carries no trunk rung by design, so the install that wrote it cannot be the cure.
struct NoRung {
    why: String,
    leak: bool,
}

/// gen3 land/lander.py no_test_rung: the lane step's refusal for a checkout whose pre-push hook runs no test rung, curing it
/// with gen3's v19 install. A hook that IS the leak profile's pre-push names the rail profile instead, the one gen5 profile
/// whose pre-push runs the rung (commitguard install.rs THE RESTORE): `fab work install-guard --apply` rewrites those same
/// bytes ("0 hook(s) changed"), and the refusal stood whatever the seat did (12-14, seat-a #fab c71666b7;
/// ledger/divergences.jsonl land-check-queue-door-hook-and-rail-cure).
fn no_test_rung(missing: &NoRung, root: &Path) -> Stop {
    let quoted = shell_quote(&root.to_string_lossy());
    let (why, cure) = if missing.leak {
        let cure = format!("fab work install-guard --apply --profile rail --repo {quoted}");
        (
            format!(
                "{}, so the push would run no test; `fab work install-guard --apply` rewrites that same hook, so restore pre-push v19 through the rail profile, whose pre-push runs it: `{cure}` (it restores a leak chain from its reviewed kept pre-push.v18, and says why when it cannot)",
                missing.why
            ),
            cure,
        )
    } else {
        (
            format!("{}, so the push would run no test; install pre-push v19: `fab work install-guard --apply --repo {}`", missing.why, root.display()),
            format!("fab work install-guard --apply --repo {quoted}"),
        )
    };
    let witness = refusal(
        "lane",
        &why,
        &["hooks/pre-push".into()],
        Some(json!({"hooks/pre-push": "executable, and calls the push-tests rung"})),
        Some(cure),
        &[],
    );
    Stop::with("lane", why, witness)
}

/// gen3 land/lander.py empty_lane: the lane step's refusal for a lane whose tip is the trunk's or behind it.
fn empty_lane(tip: &str, base: &str, lane: &str) -> Stop {
    let why = format!(
        "this lane carries no commits of its own: its tip {} is {} or behind it, so the lane has nothing to land and nothing was pushed; a reset or a branch re-pointed at the trunk usually leaves it this way",
        short(tip),
        short(base)
    );
    let witness = refusal(
        "lane",
        &why,
        &[format!("{base}..{tip}")],
        Some(json!({format!("git rev-list --count {base}..{tip}"): ">= 1"})),
        Some(format!("git reflog -20 {}", shell_quote(lane))),
        &[],
    );
    Stop::with("lane", why, witness)
}

/// gen3 land/lander.py _announce_exit: a run that did not succeed says its own exit status last.
pub fn announce_exit(rc: i32, spelling: &str) -> String {
    let why = match rc {
        RC_USAGE => "USAGE, nothing ran",
        RC_REFUSED => "REFUSED, this run did not land",
        _ => "this run did not succeed",
    };
    format!(
        "{spelling}: exit status {rc} ({why}). A piped reader (`fleet land ... | tail`, or a background task's log tailed after it) sees the pipeline's own status 0, not this one: read THIS line, never a pipe's exit code"
    )
}

/// gen3 land/constructive_refusal.py GATES, for the stages this slice refuses at.
fn gate(code: &str) -> Option<(&'static str, Value, Option<&'static str>)> {
    Some(match code {
        "lane" => (
            "the lane worktree is clean, on a lane branch, and carries a commit the trunk lacks",
            json!({"git status --porcelain --untracked-files=normal": ""}),
            Some("git status --porcelain --untracked-files=normal"),
        ),
        "own-driver" => (
            "the trunk's remote is no repository that lands through its own driver (land.own_driver_remotes)",
            json!({"land.own_driver_remotes": "names no URL of the trunk's remote"}),
            None,
        ),
        "remote" => (
            "the trunk's push remote is configured and can receive the trunk branch",
            json!({"git remote get-url --push": "a bare repository or a remote URL"}),
            Some("git remote -v"),
        ),
        "compose" => (
            "the lane merges onto the fetched trunk tip, from one merge-base, into a tree that differs from the trunk's",
            json!({"git merge-tree --write-tree": "exit 0"}),
            Some("fleet land"),
        ),
        "merge_conflict" => ("the lane and the fetched trunk tip merge without an unmerged path", json!({"git ls-files --unmerged": ""}), None),
        "tests" => (
            "the push-tests rung finds the composed tree no redder than the trunk",
            json!({"push-tests rung": "PASS or NO NEW RED"}),
            Some("fleet land --apply"),
        ),
        "push" => (
            "the trunk tip the land composed on is still the remote's tip when the push arrives",
            json!({"remote trunk tip": "the composed base"}),
            Some("fleet land --apply"),
        ),
        _ => return None,
    })
}

/// gen3 land/constructive_refusal.py refusal: the machine-actionable witness a refusal carries in the land record.
fn refusal(code: &str, reason: &str, locus: &[String], passing: Option<Value>, repair: Option<String>, hunks: &[Value]) -> Value {
    let mut witness = Map::new();
    if !hunks.is_empty() {
        witness.insert("conflict_hunks".into(), json!(hunks));
    }
    if !reason.is_empty() {
        witness.insert("reason".into(), json!(reason));
    }
    let mut repairs: Vec<Value> = Vec::new();
    let mut loci: Vec<String> = locus.to_vec();
    let mut need = Map::new();
    for h in hunks {
        let mut r = Map::new();
        r.insert("action".into(), json!("resolve_conflict"));
        if let Some(o) = h.as_object() {
            r.extend(o.clone());
        }
        repairs.push(Value::Object(r));
        if let Some(p) = h.get("path").and_then(Value::as_str) {
            loci.push(p.to_owned());
        }
    }
    if !hunks.is_empty() {
        need.insert("unmerged_paths".into(), json!([]));
    }
    if repairs.is_empty() {
        repairs.push(json!({"action": "resolve_precondition", "code": code, "reason": if reason.is_empty() { code } else { reason }}));
    }
    let (law, gate_passing, gate_repair) = gate(code).unwrap_or(("", Value::Null, None));
    if let Some(Value::Object(p)) = passing {
        need.extend(p);
    }
    let repair = repair.or_else(|| gate_repair.map(str::to_owned));
    let mut seen = Vec::new();
    for l in loci {
        if !seen.contains(&l) {
            seen.push(l);
        }
    }
    if seen.is_empty() {
        seen.push(format!("gate:{code}"));
    }
    let law = if law.is_empty() { reason.to_owned() } else { law.to_owned() };
    json!({
        "verdict": "REFUSED", "code": code, "gate_id": code, "law": law, "regime": "hard",
        "reason": if reason.is_empty() { code } else { reason }, "remediation": repairs,
        "evidence_refs": seen, "violated_invariant": law, "failing_locus": seen,
        "minimal_passing_witness": if need.is_empty() { gate_passing } else { Value::Object(need) },
        "repair_command": repair, "minimal_witness": witness, "repair_obligations": repairs,
    })
}

/// gen3 land/constructive_refusal.py conflicts: `git ls-files --unmerged -z` records as one row per path.
fn conflicts(records: &[&str]) -> Vec<Value> {
    let mut paths: Vec<(String, Map<String, Value>)> = Vec::new();
    for record in records {
        let Some((meta, path)) = record.split_once('\t') else { continue };
        let fields: Vec<&str> = meta.split_whitespace().collect();
        let [_, oid, stage] = fields.as_slice() else { continue };
        let key = match *stage {
            "1" => "base_oid",
            "2" => "ours_oid",
            "3" => "theirs_oid",
            _ => continue,
        };
        let at = match paths.iter().position(|(p, _)| p == path) {
            Some(i) => i,
            None => {
                let mut m = Map::new();
                for (k, v) in [("path", json!(path)), ("base_oid", Value::Null), ("ours_oid", Value::Null), ("theirs_oid", Value::Null)] {
                    m.insert(k.into(), v);
                }
                paths.push((path.to_owned(), m));
                paths.len() - 1
            }
        };
        paths[at].1.insert(key.into(), json!(oid));
    }
    paths.sort_by(|a, b| a.0.cmp(&b.0));
    paths.into_iter().map(|(_, m)| Value::Object(m)).collect()
}

/// gen3 land/pushhook/commithooks.py merged_provenance and merged_message: the trailers a land's merge carries, the
/// sessions and models its lane tip names (UNKNOWN when it names none) and the merging seat.
fn provenance(repo: &Repo, tips: &[&str], seat: Option<&str>) -> String {
    let (mut sessions, mut models) = (Vec::<String>::new(), Vec::<String>::new());
    for tip in tips {
        if let Ok((_, text)) = repo.commit_and_message(tip) {
            let last = text.trim_end().rsplit("\n\n").next().unwrap_or("").to_owned();
            for line in last.lines() {
                let Some((key, value)) = line.split_once(':') else { continue };
                let target = match key.trim() {
                    "Fleet-Session" | "Fleet-Sessions" => &mut sessions,
                    "Fleet-Model" | "Fleet-Models" => &mut models,
                    _ => continue,
                };
                for v in value.split(',').map(str::trim).filter(|v| !v.is_empty()) {
                    if !target.iter().any(|x| x == v) {
                        target.push(v.to_owned());
                    }
                }
            }
        }
    }
    let seat = seat.filter(|s| !s.trim().is_empty()).unwrap_or("fleet-land").trim();
    let mut out = vec![format!("Fleet-Seat: {seat}"), "Fleet-Session-Source: lane-commits".to_owned()];
    for (kind, values) in [("Session", &sessions), ("Model", &models)] {
        out.push(format!("Fleet-{kind}s: {}", if values.is_empty() { "UNKNOWN".into() } else { values.join(",") }));
        if values.len() == 1 && values[0] != "UNKNOWN" {
            out.push(format!("Fleet-{kind}: {}", values[0]));
        }
    }
    out.join("\n")
}


/// POSIX shell quoting as Python's shlex.quote writes it.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c)) {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

// ------------------------------------------------------------------------------------------- the checkout, from its files

/// posixpath.normpath of an absolute path.
pub fn normpath(p: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::Normal(n) => out.push(n),
            _ => {}
        }
    }
    out
}

/// os.path.realpath: links resolved as far as the path exists, the rest kept as spelled.
pub fn realpath(p: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(p) {
        return real;
    }
    match (p.parent(), p.file_name()) {
        (Some(parent), Some(name)) if parent != p => realpath(parent).join(name),
        _ => p.to_owned(),
    }
}

/// The working tree `where_` is in: the nearest directory holding a .git entry.
pub(crate) fn checkout_root(where_: &Path) -> Option<PathBuf> {
    let mut here = realpath(where_);
    loop {
        if here.join(".git").exists() {
            return Some(here);
        }
        if !here.pop() {
            return None;
        }
    }
}

/// The checkout's own git dir (a linked worktree's private one).
fn git_dir(checkout: &Path) -> Option<PathBuf> {
    let dot = checkout.join(".git");
    let meta = std::fs::metadata(&dot).ok()?;
    if meta.is_dir() {
        return Some(dot);
    }
    let text = std::fs::read_to_string(&dot).ok()?;
    let gitdir = git::py_strip(text.strip_prefix("gitdir: ")?.lines().next()?).to_owned();
    let path = PathBuf::from(&gitdir);
    Some(realpath(&if path.is_absolute() { path } else { checkout.join(path) }))
}

/// gen3 fleetd/gitident.py _common_gitdir: the shared .git directory, from the files.
pub(crate) fn common_gitdir(checkout: &Path) -> Option<PathBuf> {
    let gitdir = git_dir(checkout)?;
    match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(rel) => Some(realpath(&gitdir.join(git::py_strip(&rel)))),
        Err(_) => Some(gitdir),
    }
}

/// gen3 land/lander.py project_root: the repository's main checkout, else the worktree's top, else `where_`.
pub fn project_root(where_: &Path) -> PathBuf {
    let Some(checkout) = checkout_root(where_) else { return where_.to_owned() };
    match common_gitdir(&checkout) {
        Some(common) if common.file_name().is_some_and(|n| n == ".git") => common.parent().map(Path::to_owned).unwrap_or(checkout),
        _ => checkout,
    }
}

/// gen3 land/lander.py resolve over land/reads.py resolve: the first of `token`, `refs/heads/<token>` and
/// `refs/heads/lane/<token>` that names a commit, with its identity (the full ref, else `commit:<sha>`); an option-shaped or
/// control-bearing token never reaches git.
fn resolve_tip(root: &Path, token: &str, bound: Duration) -> Result<(String, String), String> {
    let clean = git::py_strip(token);
    let none = || format!("{} names no commit, branch or lane in {}", py_repr(token), root.display());
    if clean.is_empty() || clean.starts_with('-') || clean.chars().any(|c| c.is_whitespace() || (c as u32) < 32) {
        return Err(none());
    }
    for name in [clean.to_owned(), format!("refs/heads/{clean}"), format!("refs/heads/lane/{clean}")] {
        let ran = git::run(root, &["rev-parse", "--verify", "-q", &format!("{name}^{{commit}}")], bound, &[]);
        let tip = git::py_strip(&ran.out);
        if ran.ok() && is_oid(tip) {
            let full = git::run(root, &["rev-parse", "--symbolic-full-name", "--verify", "-q", &name], bound, &[]);
            let r = git::py_strip(&full.out);
            let identity = if full.ok() && r.starts_with("refs/") { r.to_owned() } else { format!("commit:{tip}") };
            return Ok((tip.to_owned(), identity));
        }
    }
    Err(none())
}

/// The branch the checkout's HEAD names, None when it is detached.
fn current_branch(where_: &Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir(&checkout_root(where_)?)?.join("HEAD")).ok()?;
    git::py_strip(&head).strip_prefix("ref: refs/heads/").map(str::to_owned)
}

/// One repository config file, read as git reads the plain forms: `[section]`, `[section "sub"]`, `key = value`;
/// names lower-cased but a subsection's, values unquoted. Every value of a key, in file order.
pub fn config_values(path: &Path, want: &str) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let mut section = String::new();
    let mut got = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let mut rest = line;
        if let Some(body) = line.strip_prefix('[') {
            let Some(end) = body.find(']') else { continue };
            let head = &body[..end];
            section = match head.split_once(char::is_whitespace) {
                Some((name, sub)) => format!("{}.{}", name.to_lowercase(), sub.trim().trim_matches('"')),
                None => head.to_lowercase(),
            };
            rest = body[end + 1..].trim();
            if rest.is_empty() {
                continue;
            }
        }
        let (key, value) = match rest.split_once('=') {
            Some((k, v)) => (k.trim(), v.trim()),
            None => (rest, "true"),
        };
        let value = value.split(" #").next().unwrap_or(value).trim();
        let value = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(value);
        if format!("{section}.{}", key.to_lowercase()) == want_key(want) {
            got.push(value.to_owned());
        }
    }
    got
}

/// A key as config_values compares it: section and name lower-cased, a subsection as written.
fn want_key(key: &str) -> String {
    let first = key.find('.').unwrap_or(key.len());
    let last = key.rfind('.').unwrap_or(key.len());
    if first == last {
        key.to_lowercase()
    } else {
        format!("{}{}{}", key[..first].to_lowercase(), &key[first..last], key[last..].to_lowercase())
    }
}

/// gen3 land/pushhook/git.py shallow_cut: None for a checkout with its whole history, else what its shallow file names —
/// its count and first commit. A shallow cut makes the commits beneath it read as absent, so a merge onto it finds no
/// common history (gen3 land/lander.py fetch -> _whole_history).
fn shallow_cut(where_: &Path, bound: Duration) -> Option<String> {
    let ran = git::run(where_, &["rev-parse", "--is-shallow-repository"], bound, &[]);
    if !ran.ok() || git::py_strip(ran.out.trim()) != "true" {
        return None;
    }
    let path = git::run(where_, &["rev-parse", "--path-format=absolute", "--git-path", "shallow"], bound, &[]);
    let file = git::py_strip(path.out.trim()).to_owned();
    // The cut is there either way (git said so); an unreadable shallow file is said, never read as an empty cut.
    Some(match fleetd_infra::fs::read_regular(Path::new(&file)).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()) {
        Ok(text) => {
            let cut: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
            match cut.first() {
                Some(first) => format!("{} commit(s) in {file}, the first {}", cut.len(), short(first)),
                None => format!("0 commit(s) in {file}"),
            }
        }
        Err(e) => format!("{file} unreadable ({e})"),
    })
}

fn refresh_push_tracking(where_: &Path, repo: &Repo, remote: &str, branch: &str, push_url: &str, current: &str, bound: Duration) {
    let urls = git::run(where_, &["remote", "get-url", "--all", "--", remote], bound, &[]);
    if !urls.ok() || urls.out.lines().ne([push_url]) {
        return;
    }
    let key = format!("remote.{remote}.fetch");
    let spec = git::run(where_, &["config", "--get-all", &key], bound, &[]);
    let conventional = format!("refs/heads/*:refs/remotes/{remote}/*");
    if !spec.ok() || spec.out.lines().map(|s| s.strip_prefix('+').unwrap_or(s)).ne([conventional.as_str()]) {
        return;
    }
    let tracking = format!("refs/remotes/{remote}/{branch}");
    let Ok(Some(old)) = repo.resolve_commit(&tracking) else { return };
    if old != current && exact_descends(where_, &old, current, bound) == Some(true) {
        let _ = git::run(where_, &["update-ref", "--no-deref", "-m", "fleet land: destination readback", &tracking, current, &old], bound, &[]);
    }
}

const CONFIG_CACHE_MAX: usize = 32;

#[derive(Clone, Default)]
struct TrunkConfig {
    fab: [Vec<String>; 3],
    helm: [Vec<String>; 3],
    remote_origin_url: Option<String>,
}

type TrunkConfigEntry = (StatKey, TrunkConfig);
type PackedRefsEntry = (StatKey, BTreeMap<String, bool>);
type OverrideDocEntry = (StatKey, Arc<Map<String, Value>>);

static TRUNK_CONFIG_CACHE: Mutex<BTreeMap<PathBuf, TrunkConfigEntry>> = Mutex::new(BTreeMap::new());
static PACKED_REFS_CACHE: Mutex<BTreeMap<PathBuf, PackedRefsEntry>> = Mutex::new(BTreeMap::new());
static OVERRIDE_DOC_CACHE: Mutex<BTreeMap<PathBuf, OverrideDocEntry>> = Mutex::new(BTreeMap::new());

pub(crate) fn stat_no_follow(path: &Path) -> std::io::Result<Option<StatKey>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => Ok(Some(StatKey {
            dev: m.dev(),
            ino: m.ino(),
            size: m.size(),
            mtime_ns: i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
            ctime_ns: i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()),
        })),
        Ok(_) => Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Stat-keyed read of `<home>/_global/settings.json` (no-follow regular file): absent => empty map, unreadable => Err.
pub(crate) fn cached_override_doc(home: &Path) -> Result<Arc<Map<String, Value>>, String> {
    let path = home.join("_global").join("settings.json");
    let key = match stat_no_follow(&path) {
        Ok(Some(k)) => k,
        Ok(None) => {
            OVERRIDE_DOC_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(&path);
            return Ok(Arc::new(Map::new()));
        }
        Err(e) => {
            OVERRIDE_DOC_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(&path);
            return Err(format!("{}: {e}", path.display()));
        }
    };
    if let Some((cached_key, doc)) = OVERRIDE_DOC_CACHE.lock().unwrap_or_else(|p| p.into_inner()).get(&path) {
        if *cached_key == key {
            return Ok(Arc::clone(doc));
        }
    }
    let raw = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Arc::new(Map::new())),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let doc = Arc::new(
        fleetd_infra::json::decode::<Map<String, Value>>(&raw)
            .map_err(|e| format!("{}: {e}", path.display()))?,
    );
    let mut cache = OVERRIDE_DOC_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if !cache.contains_key(&path) && cache.len() >= CONFIG_CACHE_MAX {
        if let Some(first) = cache.keys().next().cloned() {
            cache.remove(&first);
        }
    }
    cache.insert(path, (key, Arc::clone(&doc)));
    Ok(doc)
}

/// Parse all six trunk declaration keys and `remote.origin.url` from `<common>/config` in ONE pass, cached by `(path, StatKey)`.
fn trunk_config_in(common: &Path) -> TrunkConfig {
    let path = common.join("config");
    let Ok(Some(key)) = fleetd_infra::tail::stat_key(&path) else {
        TRUNK_CONFIG_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(&path);
        return TrunkConfig::default();
    };
    if let Some((cached_key, cfg)) = TRUNK_CONFIG_CACHE.lock().unwrap_or_else(|p| p.into_inner()).get(&path) {
        if *cached_key == key {
            return cfg.clone();
        }
    }
    let Ok(bytes) = fleetd_infra::fs::read_regular(&path) else {
        return TrunkConfig::default();
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut out = TrunkConfig::default();
    let mut section = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let mut rest = line;
        if let Some(body) = line.strip_prefix('[') {
            let Some(end) = body.find(']') else { continue };
            let head = &body[..end];
            section = match head.split_once(char::is_whitespace) {
                Some((name, sub)) => format!("{}.{}", name.to_lowercase(), sub.trim().trim_matches('"')),
                None => head.to_lowercase(),
            };
            rest = body[end + 1..].trim();
            if rest.is_empty() {
                continue;
            }
        }
        if section != "fab" && section != "helm" && section != "remote.origin" {
            continue;
        }
        let (k, value) = match rest.split_once('=') {
            Some((k, v)) => (k.trim(), v.trim()),
            None => (rest, "true"),
        };
        let value = value.split(" #").next().unwrap_or(value).trim();
        let value = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(value);
        let kl = k.to_lowercase();
        match (section.as_str(), kl.as_str()) {
            ("fab", "trunkref") => out.fab[0].push(value.to_owned()),
            ("fab", "trunkremote") => out.fab[1].push(value.to_owned()),
            ("fab", "trunkurl") => out.fab[2].push(value.to_owned()),
            ("helm", "trunkref") => out.helm[0].push(value.to_owned()),
            ("helm", "trunkremote") => out.helm[1].push(value.to_owned()),
            ("helm", "trunkurl") => out.helm[2].push(value.to_owned()),
            ("remote.origin", "url") if out.remote_origin_url.is_none() => {
                out.remote_origin_url = Some(value.to_owned());
            }
            _ => {}
        }
    }
    let mut cache = TRUNK_CONFIG_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if !cache.contains_key(&path) && cache.len() >= CONFIG_CACHE_MAX {
        if let Some(first) = cache.keys().next().cloned() {
            cache.remove(&first);
        }
    }
    cache.insert(path, (key, out.clone()));
    out
}

fn trunk_config_of(where_: &Path) -> TrunkConfig {
    let Some(common) = checkout_root(where_).and_then(|c| common_gitdir(&c)) else {
        return TrunkConfig::default();
    };
    trunk_config_in(&common)
}

pub(crate) fn caches_census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{peek, Reading};
    let mut out = Vec::new();
    let r = Reading::new("gates.lander.trunk_config", "land/lander.rs:TRUNK_CONFIG_CACHE", "CONFIG_CACHE_MAX")
        .bound(CONFIG_CACHE_MAX);
    out.push(match peek(&TRUNK_CONFIG_CACHE) {
        Ok(m) => r.entries(m.len()),
        Err(why) => r.skipped(why),
    });
    let r = Reading::new("gates.lander.packed_refs", "land/lander.rs:PACKED_REFS_CACHE", "CONFIG_CACHE_MAX")
        .bound(CONFIG_CACHE_MAX);
    out.push(match peek(&PACKED_REFS_CACHE) {
        Ok(m) => r.entries(m.len()),
        Err(why) => r.skipped(why),
    });
    let r = Reading::new("gates.lander.override_doc", "land/lander.rs:OVERRIDE_DOC_CACHE", "CONFIG_CACHE_MAX")
        .bound(CONFIG_CACHE_MAX);
    out.push(match peek(&OVERRIDE_DOC_CACHE) {
        Ok(m) => r.entries(m.len()),
        Err(why) => r.skipped(why),
    });
    out
}

fn ref_exists(where_: &Path, name: &str) -> bool {
    let Some(common) = checkout_root(where_).and_then(|c| common_gitdir(&c)) else { return false };
    if common.join(name).is_file() {
        return true;
    }
    let packed = common.join("packed-refs");
    let Ok(Some(key)) = fleetd_infra::tail::stat_key(&packed) else {
        PACKED_REFS_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(&packed);
        return false;
    };
    {
        let cache = PACKED_REFS_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((cached_key, seen)) = cache.get(&packed) {
            if *cached_key == key {
                if let Some(&hit) = seen.get(name) {
                    return hit;
                }
            }
        }
    }
    let found = fleetd_infra::fs::read_regular(&packed)
        .ok()
        .map(|b| String::from_utf8_lossy(&b).lines().any(|l| l.split_once(' ').is_some_and(|(oid, r)| is_oid(oid) && r == name)))
        .unwrap_or(false);
    let mut cache = PACKED_REFS_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    let reset = cache.get(&packed).is_some_and(|(k, _)| *k != key);
    if reset {
        cache.remove(&packed);
    }
    if !cache.contains_key(&packed) && cache.len() >= CONFIG_CACHE_MAX {
        if let Some(first) = cache.keys().next().cloned() {
            cache.remove(&first);
        }
    }
    let entry = cache.entry(packed).or_insert_with(|| (key, BTreeMap::new()));
    if entry.1.len() < 64 {
        entry.1.insert(name.to_owned(), found);
    }
    found
}

/// gen3 land/pushhook/git.py base_branch.
fn base_branch(where_: &Path) -> String {
    if ref_exists(where_, "refs/heads/main") {
        return "main".into();
    }
    let symbolic = checkout_root(where_)
        .and_then(|c| common_gitdir(&c))
        .and_then(|common| std::fs::read_to_string(common.join("refs/remotes/origin/HEAD")).ok());
    if let Some(name) = symbolic.as_deref().map(git::py_strip).and_then(|t| t.strip_prefix("ref: refs/remotes/origin/")) {
        if !name.is_empty() && !name.contains('\n') {
            return name.to_owned();
        }
    }
    if ref_exists(where_, "refs/heads/master") || ref_exists(where_, "refs/remotes/origin/master") {
        return "master".into();
    }
    "main".into()
}

/// git check-ref-format's rules for one branch name, as far as a trunk declaration can break them.
fn branch_ok(b: &str) -> bool {
    !b.is_empty()
        && !b.starts_with(['-', '/', '.'])
        && !b.ends_with(['/', '.'])
        && !b.ends_with(".lock")
        && !b.contains("..")
        && !b.contains("@{")
        && !b.contains("//")
        && !b.chars().any(|c| c.is_control() || " ~^:?*[\\".contains(c))
}

/// gen3 land/revert.py `trunk_ref` for a reader outside the lander (fleetd-bones conflict.rs `_canonical_trunk`): the
/// canonical trunk ref the land and the keeper judge against, or why this checkout cannot name it.
pub fn canonical_trunk_ref(top: &Path, bound: Duration) -> Result<String, String> {
    revert::trunk_ref(top, bound)
}

/// gen3 land/lander.py trunk_of (land/pushhook/landmerge.py trunk_destination and trunk_remote, fleetd/workread_landed.py
/// declaration): the remote and branch a land pushes to, or why it never can.
pub fn trunk_of(where_: &Path) -> Result<(String, String), String> {
    let (remote, destination) = trunk_declaration(where_)?;
    if remote == "." {
        return Err(format!(
            "this repository declares its trunk local (fab.trunkRemote is .); `fleet land` lands by a push to the trunk's remote, so land on local {destination} by a plain merge there"
        ));
    }
    Ok((remote, destination))
}

/// The trunk's remote and branch as declared, the remote "." for a trunk the repository keeps local (a revert moves that
/// branch in place), or why the declaration names none.
fn trunk_declaration(where_: &Path) -> Result<(String, String), String> {
    let (remote, destination) = declared_parts(where_);
    let unsafe_name = |s: &str| s.starts_with('-') || s.chars().any(|c| c.is_whitespace() || (c as u32) < 32);
    if remote == "." {
        return Ok((remote, destination));
    }
    if unsafe_name(&remote) || remote.is_empty() {
        return Err(format!("the trunk's remote {} is not a safe git remote name", py_repr(&remote)));
    }
    if destination.is_empty() || unsafe_name(&destination) {
        return Err(format!("the trunk's branch {} is not a safe git branch name", py_repr(&destination)));
    }
    Ok((remote, destination))
}

/// gen3 land/pushhook/landmerge.py trunk_destination: the remote ref a push to the trunk names (`refs/heads/<branch>`), the
/// branch the declaration names, a tracked origin/main in a clone declaring nothing, else the base branch; a declaration
/// that does not read answers the base branch rather than guessing. The push rungs (commitguard rail_push.rs) read it.
pub fn trunk_destination(where_: &Path) -> String {
    format!("refs/heads/{}", declared_parts(where_).1)
}

/// The declared trunk's (remote, branch): the remote "" when the declaration does not read, "." for a local trunk.
fn declared_parts(where_: &Path) -> (String, String) {
    let cfg = trunk_config_of(where_);
    let current = if cfg.fab.iter().all(Vec::is_empty) { &cfg.helm } else { &cfg.fab };
    let names = ["fab.trunkRef", "fab.trunkRemote", "fab.trunkUrl"];
    let mut values: Vec<Option<String>> = Vec::new();
    let mut error = None;
    for (i, v) in current.iter().enumerate() {
        match v.len() {
            0 => values.push(None),
            1 => values.push(Some(git::py_strip(&v[0]).to_owned())),
            n => {
                error.get_or_insert(format!("{} is ambiguous: it holds {n} values", names[i].to_lowercase()));
                values.push(None);
            }
        }
    }
    let (declared_ref, declared_remote) = (values[0].clone(), values[1].clone());
    let mut branch = None;
    let mut named = String::new();
    if error.is_none() {
        if let Some(r) = declared_ref.as_deref().filter(|r| !r.is_empty()) {
            let b = if let Some(b) = r.strip_prefix("refs/heads/") {
                b.to_owned()
            } else if let Some(rest) = r.strip_prefix("refs/remotes/") {
                let (n, b) = rest.split_once('/').unwrap_or((rest, ""));
                named = n.to_owned();
                b.to_owned()
            } else if !r.contains('/') && !r.starts_with("refs") {
                r.to_owned()
            } else {
                String::new()
            };
            if b.is_empty() || !branch_ok(&b) {
                error = Some(format!("fab.trunkRef {r:?} names no branch"));
            } else {
                branch = Some(b);
            }
        }
    }
    let declared = error.is_none() && (declared_ref.as_deref().is_some_and(|r| !r.is_empty()) || declared_remote.is_some());
    let destination = match (&error, declared, &branch) {
        (None, false, _) if ref_exists(where_, "refs/remotes/origin/main") => "main".to_owned(),
        (None, true, Some(b)) => b.clone(),
        _ => base_branch(where_),
    };
    let remote = if error.is_some() {
        String::new()
    } else if !declared {
        "origin".into()
    } else {
        let r = declared_remote.unwrap_or_default();
        if r == "." {
            ".".into()
        } else if !r.is_empty() {
            r
        } else if !named.is_empty() {
            named
        } else {
            "origin".into()
        }
    };
    (remote, destination)
}

/// gen3 fleetd/workread_landed.py declaration, asked only whether one is made (land/landcheck.py _undeclared): Some(false)
/// when the repository declares no trunk (fab.trunkRef empty or unset and fab.trunkRemote unset; the retired helm.trunk*
/// set when no fab key is set), Some(true) when it does, None when the declaration does not read (a key holding several
/// values), which the trunk step then names.
fn declared(where_: &Path) -> Option<bool> {
    let cfg = trunk_config_of(where_);
    let current = if cfg.fab.iter().all(Vec::is_empty) { &cfg.helm } else { &cfg.fab };
    if current.iter().any(|v| v.len() > 1) {
        return None;
    }
    let ref_set = current[0].first().is_some_and(|r| !git::py_strip(r).is_empty());
    Some(ref_set || !current[1].is_empty())
}

/// The remote's effective push URLs as Git itself resolves them (`git remote get-url --push --all`), each once.
pub(crate) fn push_urls(where_: &Path, remote: &str, bound: Duration) -> Vec<String> {
    let ran = git::run(where_, &["remote", "get-url", "--push", "--all", "--", remote], bound, &[]);
    if !ran.ok() || ran.out.contains(['\0', '\r']) { return Vec::new(); }
    let mut once: Vec<String> = Vec::new();
    for u in ran.out.lines().map(git::py_strip).filter(|u| !u.is_empty()) {
        if !once.iter().any(|seen| seen == u) { once.push(u.to_owned()); }
    }
    once
}

/// gen3 land/lander.py _push_target_url: the one effective URL a push to `remote` writes to.
pub(crate) fn push_url(where_: &Path, remote: &str, bound: Duration) -> Option<String> {
    let mut urls = push_urls(where_, remote, bound);
    (urls.len() == 1).then(|| urls.remove(0))
}

/// Resolve a local destination URL (`file://`, relative to checkout root, `~`, or absolute path) to `realpath`.
fn local_destination_path(where_: &Path, url: &str) -> Option<PathBuf> {
    let path = if let Some(r) = url.strip_prefix("file://localhost/") { format!("/{r}") }
        else if let Some(r) = url.strip_prefix("file://") { r.to_owned() }
        else if url.contains("://") { return None; }
        else if url == "~" || url.starts_with("~/") {
            let home = std::env::var("HOME").unwrap_or_default();
            if url == "~" { home } else { format!("{}/{}", home.trim_end_matches('/'), &url[2..]) }
        } else if url.starts_with(['/', '.']) || !url.contains(':') { url.to_owned() }
        else { return None; };
    let p = PathBuf::from(&path);
    Some(realpath(&if p.is_absolute() { p } else { checkout_root(where_).unwrap_or_else(|| where_.to_owned()).join(p) }))
}

/// git's transport_anonymize_url: the spelling `git push` prints a destination in (`To <dest>`, `failed to push some refs
/// to '<dest>'`). A scheme URL loses its userinfo, an scp-style `user@host:path` its `user@`; anything else is unchanged.
fn git_anonymized(url: &str) -> String {
    if let Some(i) = url.find("://") {
        let (scheme, rest) = url.split_at(i + 3);
        let host_end = rest.find('/').unwrap_or(rest.len());
        return match rest[..host_end].rfind('@') {
            Some(at) => format!("{scheme}{}", &rest[at + 1..]),
            None => url.to_owned(),
        };
    }
    match (url.find('@'), url.find(':'), url.find('/')) {
        (Some(at), Some(colon), slash) if at < colon && slash.is_none_or(|s| colon < s) => url[at + 1..].to_owned(),
        _ => url.to_owned(),
    }
}

/// Canonical identity of a resolved push destination URL for station locking and destination comparison.
pub(crate) fn canonical_destination(where_: &Path, url: &str) -> String {
    let raw = git::py_strip(url);
    if raw.is_empty() { return String::new(); }
    local_destination_path(where_, raw).map_or_else(|| normalize_remote(raw), |p| p.to_string_lossy().into_owned())
}

/// Canonical station lock key binding a destination and trunk branch across all path/URL spellings.
pub(crate) fn station_key(where_: &Path, url: &str, branch: &str) -> String {
    format!("{}\0{branch}", canonical_destination(where_, url))
}

/// Resolve `remote`'s single live push URL or refuse at `remote` (dead destination) or `push` (ambiguous/missing).
fn resolve_push_url(where_: &Path, remote: &str, branch: &str, bound: Duration) -> Result<String, Stop> {
    let mut urls = push_urls(where_, remote, bound);
    if let Some(dead) = dead_destination_urls(where_, remote, branch, &urls) { return Err(Stop::new("remote", dead)); }
    if urls.len() == 1 { Ok(urls.remove(0)) } else { Err(Stop::new("push", format!("remote outcome UNKNOWN: {remote} has no single readable push destination"))) }
}

/// gen3 land/lander.py dead_destination: why a push to `remote` can never move `branch`, else None.
pub(crate) fn dead_destination(where_: &Path, remote: &str, branch: &str, bound: Duration) -> Option<String> {
    dead_destination_urls(where_, remote, branch, &push_urls(where_, remote, bound))
}

fn dead_destination_urls(where_: &Path, remote: &str, branch: &str, urls: &[String]) -> Option<String> {
    let Some(url) = urls.first() else {
        return Some(format!(
            "the trunk's remote '{remote}' is not configured here (git remote get-url --push {remote}: error: No such remote '{remote}')"
        ));
    };
    let target = local_destination_path(where_, url)?;
    let config_path = target.join(".git").join("config");
    if !config_path.is_file() {
        return None;
    }
    let bare = config_values(&config_path, "core.bare");
    if bare.first().map(|b| b.to_lowercase()) == Some("true".into()) {
        return None;
    }
    let head = std::fs::read_to_string(target.join(".git").join("HEAD")).ok()?;
    if git::py_strip(&head).strip_prefix("ref: refs/heads/") != Some(branch) {
        return None;
    }
    let policy = config_values(&config_path, "receive.denycurrentbranch");
    if policy.last().is_some_and(|p| ["ignore", "warn", "updateinstead", "false", "no", "off", "0"].contains(&p.to_lowercase().as_str())) {
        return None;
    }
    Some(format!(
        "push destination '{remote}' is the local checkout {}, which has {branch} checked out and refuses updates to its current branch (receive.denyCurrentBranch); land from a checkout whose '{remote}' is a push remote: a `fab work claim` worktree carries the shared checkout's own remote config",
        target.display()
    ))
}

/// gen3 land/lander.py runs_tests: None when the checkout's pre-push hook calls the push-tests rung, else why not.
fn runs_tests(where_: &Path) -> Option<NoRung> {
    let hooks = checkout_root(where_)
        .and_then(|c| common_gitdir(&c))
        .map(|common| {
            config_values(&common.join("config"), "core.hookspath")
                .last()
                .map(|p| {
                    let p = PathBuf::from(p);
                    if p.is_absolute() { p } else { checkout_root(where_).unwrap_or_default().join(p) }
                })
                .unwrap_or_else(|| common.join("hooks"))
        });
    let path = hooks.map(|h| h.join("pre-push"));
    let text = path.as_ref().and_then(|p| {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(p).ok()?;
        (meta.permissions().mode() & 0o111 != 0).then(|| std::fs::read(p).ok()).flatten()
    });
    let Some(text) = text else { return Some(NoRung { why: "this checkout has no executable pre-push hook".into(), leak: false }) };
    let text = String::from_utf8_lossy(&text);
    // Preserve the Gen3 declaration marker. Documentation mentioning the old Python
    // path is not evidence of a call in the installed native hook.
    let called = text.lines().map(str::trim_start).any(|line| {
        line == "# fab_run_rung push-tests" || (!line.starts_with('#') && TEST_RUNG_CALLS.iter().any(|call| line.contains(call)))
    });
    if !called {
        let head: Vec<&str> = text.lines().take(8).collect();
        let leak = crate::commitguard::hooks::sealed(&text)
            && head.contains(&crate::commitguard::hooks::MARK)
            && head.iter().any(|l| l.starts_with(&format!("{} pre-push leak-profile ", crate::commitguard::hooks::MANAGED)));
        let why = if leak {
            "this checkout's pre-push hook is the leak profile's, which calls no push-tests rung"
        } else {
            "this checkout's pre-push hook calls no push-tests rung"
        };
        return Some(NoRung { why: why.into(), leak });
    }
    None
}

// ------------------------------------------------------------------------------------------- where the record lives

/// gen3 fleetd/gitident.py _normalize_remote, as the land has always spelled it: the push-destination comparator
/// ([`canonical_destination`], the station lock) and the persisted project keys below. Kept apart from
/// fleetd-infra routeread's port on purpose: that one's scp and path rules answer some valid remotes differently, and a
/// moved answer here moves a station lock or a state dir.
pub(crate) fn normalize_remote(url: &str) -> String {
    let mut u = git::py_strip(url).to_owned();
    if u.is_empty() {
        return u;
    }
    for scheme in ["https://", "http://", "ssh://", "git://"] {
        if let Some(rest) = u.strip_prefix(scheme) {
            u = rest.to_owned();
            break;
        }
    }
    if let Some((user, rest)) = u.split_once('@') {
        if !user.is_empty() && user.chars().all(|c| c.is_alphanumeric() || "_.+-".contains(c)) {
            if let Some((host, path)) = rest.split_once(':') {
                if !host.contains('/') {
                    u = format!("{host}/{path}");
                }
            }
        }
    }
    if let Some(i) = u.rfind('@') {
        u = u[i + 1..].to_owned();
    }
    if u.starts_with(['/', '.', '~']) {
        let home = std::env::var("HOME").unwrap_or_default();
        let expanded = if u == "~" { home } else if let Some(r) = u.strip_prefix("~/") { format!("{}/{r}", home.trim_end_matches('/')) } else { u };
        u = realpath(Path::new(&expanded)).to_string_lossy().into_owned();
    }
    let u = u.trim_end_matches('/');
    u.strip_suffix(".git").unwrap_or(u).to_lowercase()
}

/// gen3 fleetd/gitident.py project_identity, read as git reads the config (quoted values, inline comments, any case of
/// section and key). Its digest names the land's state dir and a legacy dir's `.repo-id` must equal it, so it keeps
/// these bytes; routeread's gen3 line reader is not a drop-in (persisted_keys_keep_the_landers_own_spelling_reads).
pub(crate) fn project_identity(root: &Path) -> String {
    let real = realpath(root);
    match common_gitdir(&real) {
        Some(common) => {
            let url = trunk_config_in(&common).remote_origin_url.unwrap_or_default();
            let norm = if url.is_empty() { String::new() } else { normalize_remote(&url) };
            if norm.is_empty() { common.to_string_lossy().into_owned() } else { norm }
        }
        None => real.to_string_lossy().into_owned(),
    }
}

/// The state dir a project's land record, meter and train width share: `<fab home>/<keyed project>/.state/landfast`. Free so
/// the width record (lander/width.rs) reads the same dir a `LandDuty`'s `state_dir` resolves, from a fresh `Lander`.
/// Also the conflict reader's latch dir (fleetd-bones conflict.rs): the writer's `Lander::latch` and this resolve the
/// same path, train root included.
pub fn state_dir_path(fab_home: &Path, fleet_home: &Path, root: &Path) -> PathBuf {
    repo_state_dir(fab_home, &train_root(root, fleet_home)).join(".state").join("landfast")
}

/// gen3 fleetd/gitident.py repo_state_dir.
pub(crate) fn repo_state_dir(fab_home: &Path, root: &Path) -> PathBuf {
    let base = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let digest = fleetd_infra::crypto::sha256_hex(project_identity(root).as_bytes());
    let keyed = fab_home.join(format!("{base}-{}", &digest[..8]));
    if keyed.is_dir() {
        return keyed;
    }
    let legacy = fab_home.join(&base);
    if !legacy.is_dir() {
        return keyed;
    }
    match std::fs::read_to_string(legacy.join(".repo-id")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => legacy,
        Ok(owner) if !owner.trim().is_empty() && owner.trim() == project_identity(root) => legacy,
        _ => keyed,
    }
}

/// gen3 land/reads.py train_root: the checkout whose ledgers hold `root`'s reads, by the fleet's registry.
pub(crate) fn train_root(root: &Path, fleet_home: &Path) -> PathBuf {
    let mut real = realpath(root);
    if let Some(common) = checkout_root(&real).and_then(|c| common_gitdir(&c)) {
        if common.file_name().is_some_and(|n| n == ".git") {
            if let Some(parent) = common.parent() {
                real = parent.to_owned();
            }
        }
    }
    let paths = registered(fleet_home);
    if paths.contains(&real) {
        return real;
    }
    let mine = project_identity(&real);
    let same: Vec<&PathBuf> = paths.iter().filter(|p| p.is_dir() && project_identity(p) == mine).collect();
    match same.as_slice() {
        [one] => (*one).clone(),
        _ => real,
    }
}

/// gen3 land/reads.py _registered: the registered checkouts' real paths.
fn registered(fleet_home: &Path) -> Vec<PathBuf> {
    let Ok(raw) = std::fs::read(fleet_home.join("_global").join("registry.json")) else { return Vec::new() };
    let Ok(doc) = serde_json::from_slice::<Value>(&raw) else { return Vec::new() };
    let rows: Vec<&Value> = match doc.get("projects") {
        Some(Value::Object(m)) => m.values().collect(),
        Some(Value::Array(a)) => a.iter().collect(),
        _ => Vec::new(),
    };
    rows.into_iter()
        .filter_map(|r| r.get("path").and_then(Value::as_str))
        .map(|p| {
            let home = std::env::var("HOME").unwrap_or_default();
            let p = if let Some(r) = p.strip_prefix("~/") { format!("{}/{r}", home.trim_end_matches('/')) } else { p.to_owned() };
            realpath(Path::new(&p))
        })
        .collect()
}

impl Lander {
    /// The lander's repos and stations, and each station's line (its waiters, riders and pulled tips).
    pub fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        use fleetd_infra::heap::{peek, shallow_hash, shallow_vec, take_sampled, HeapSize, Reading};
        let reading = Reading::new("gates.lander.stations", "land/lander.rs:Lander::stations", "repos x trunks");
        let (repos, (stations, mut bytes)) = match (peek(&self.repos), peek(&self.stations)) {
            (Ok(repos), Ok(stations)) => (repos.len(), (stations.values().cloned().collect::<Vec<Arc<Station>>>(), shallow_hash(&stations))),
            (Err(why), _) | (_, Err(why)) => return vec![reading.skipped(why)],
        };
        let mut entries = 0usize;
        let mut sampled = take_sampled();
        for station in &stations {
            // A station whose line a land holds is not waited for.
            match peek(&station.line) {
                Ok(line) => {
                    entries += line.waiting.len() + line.riding.len() + line.pulled.len();
                    bytes += shallow_vec(&line.waiting) + line.riding.heap_bytes() + line.pulled.heap_bytes();
                    sampled |= take_sampled();
                }
                Err(why) => return vec![reading.entries(entries + repos + stations.len()).skipped(why)],
            }
        }
        let reading = reading.entries(entries + repos + stations.len()).bytes(bytes as u64);
        vec![if sampled { reading.estimate() } else { reading }]
    }
}

#[cfg(test)]
mod tests {
    use super::{
        attached_refusal, canonical_destination, git_anonymized, json, project_identity, push_attribution, push_reported_destination,
        ref_told, repo_state_dir, station_key, Arc, Instant, MutexGuard, Path, Preflight, PushAttribution::*, Repo,
        Ride, Station, Ticket, Told,
    };

    #[test]
    fn ticket_retires_before_releasing_the_turn() {
        // Observe the line at the turn's release boundary, while still holding its guard.
        struct AtRelease<'a> {
            station: &'a Station,
            _guard: MutexGuard<'a, ()>,
        }
        impl Drop for AtRelease<'_> {
            fn drop(&mut self) {
                let line = self.station.line.lock().unwrap();
                assert!(line.riding.is_empty(), "the turn still has a rider at release");
                assert_eq!(line.waiting.len(), 1);
                assert_eq!(line.waiting[0].attempt, "next");
            }
        }

        let station = Station::default();
        let Ride { ticket, _turn } = Ticket::submit_or_incumbent(&station, "tip-a", "lane/a", "done").unwrap().board().unwrap();
        let _next = Ticket::submit_or_incumbent(&station, "tip-b", "lane/b", "next").unwrap();
        assert_eq!(station.line.lock().unwrap().riding, ["done"]);
        drop(Ride { ticket, _turn: AtRelease { station: &station, _guard: _turn } });
        assert!(station.turn.try_lock().is_ok());
    }

    #[test]
    fn ticket_board_refusal_consumes_the_pull_and_releases_the_turn() {
        let station = Station::default();
        let ticket = Ticket::submit_or_incumbent(&station, "tip-a", "lane/a", "pulled").unwrap();
        {
            let mut line = station.line.lock().unwrap();
            line.waiting.clear();
            line.pulled.insert("pulled".into(), "superseded".into());
        }
        assert_eq!(ticket.board().err().as_deref(), Some("superseded"));
        let _turn = station.turn.try_lock().unwrap();
        let line = station.line.lock().unwrap();
        assert!(line.waiting.is_empty() && line.pulled.is_empty() && line.riding.is_empty());
    }

    #[test]
    fn ticket_retires_on_unwind() {
        let station = Station::default();
        let result = std::panic::catch_unwind(|| {
            let _ride = Ticket::submit_or_incumbent(&station, "tip-a", "lane/a", "unwound").unwrap().board().unwrap();
            std::panic::resume_unwind(Box::new("synthetic unwind"));
        });
        assert!(result.is_err());
        let _next = Ticket::submit_or_incumbent(&station, "tip-b", "lane/b", "next").unwrap().board().unwrap();
        let line = station.line.lock().unwrap();
        assert_eq!(line.waiting.len(), 1);
        assert_eq!(line.riding, ["next"]);
    }

    #[test]
    fn readback_attributes_landing_to_this_run_only_on_an_accepted_ref_update() {
        for current in ["candidate", "descendant"] {
            assert_eq!(push_attribution(0, true, true, "candidate", current), Some(Landed { writer_proved: true }));
            // `Everything up-to-date` is a successful Git command, not an accepted ref update.
            assert_eq!(push_attribution(0, false, true, "candidate", current), Some(Landed { writer_proved: false }));
        }
        // An unsuccessful push, and the destination holds a different commit containing the head: carried, never landed.
        for code in [1, -1] {
            assert_eq!(push_attribution(code, false, true, "candidate", "descendant"), Some(Carried("descendant")));
            assert_eq!(push_attribution(code, true, true, "candidate", "descendant"), Some(Carried("descendant")));
        }
        // An unsuccessful push, and the destination holds exactly the head: on main, but the writer is proved only by
        // git's own acceptance line (gen3 12-02: a lost client status still wrote the ref; a git that sent nothing did not).
        for code in [1, -1] {
            assert_eq!(push_attribution(code, false, true, "candidate", "candidate"), Some(Landed { writer_proved: false }));
            assert_eq!(push_attribution(code, true, true, "candidate", "candidate"), Some(Landed { writer_proved: true }));
        }
        for code in [0, 1, -1] {
            assert_eq!(push_attribution(code, true, false, "candidate", "unrelated"), None);
        }
    }

    #[test]
    fn only_gits_own_line_for_the_pushed_ref_tells_a_stale_base_or_an_acceptance() {
        let head = "6100c76444cc8b7e8c573ffecf5c6a8c0c4dc30a";
        let lines = |rows: &[&str]| rows.iter().map(|r| r.replace("HEAD_", head)).collect::<Vec<_>>();
        let told = |rows: &[&str]| ref_told(&lines(rows), head, "main");
        assert_eq!(told(&["To /o.git", "   fbdadd8..6100c76  HEAD_ -> main"]), Told::Accepted("fbdadd8".into()));
        assert_eq!(told(&["To /o.git", " ! [rejected]        HEAD_ -> main (fetch first)", "error: failed"]), Told::Stale);
        assert_eq!(told(&["To /o.git", " ! [rejected]        HEAD_ -> main (non-fast-forward)"]), Told::Stale);
        assert_eq!(told(&["To /o.git", " ! [remote rejected] HEAD_ -> main (incorrect old value provided)"]), Told::Stale);
        assert_eq!(
            told(&["To /o.git", " ! [remote rejected] HEAD_ -> main (cannot lock ref 'refs/heads/main': is at f67a244c but expected 03755a)"]),
            Told::Stale
        );
        // A hook's refusal, a hook's words before git's table, another ref's line, and a hook-declined remote are not.
        assert_eq!(told(&["[fab push-tests] REFUSED: 1 NEW RED", "error: failed to push some refs"]), Told::Other);
        assert_eq!(told(&[" ! [rejected] HEAD_ -> main (fetch first)", "To /o.git", " ! [remote rejected] HEAD_ -> main (pre-receive hook declined)"]), Told::Other);
        assert_eq!(told(&["To /o.git", " ! [rejected]        0000000000000000000000000000000000000000 -> main (fetch first)"]), Told::Other);
        assert_eq!(told(&["To /o.git", " ! [rejected]        HEAD_ -> other (fetch first)"]), Told::Other);
    }

    #[test]
    fn canonical_destination_and_reported_dest_parse() {
        let w = std::path::Path::new("/tmp");
        assert_eq!(canonical_destination(w, "https://user:pw@example.invalid/Org/Repo.git"), canonical_destination(w, "git@example.invalid:org/repo"));
        assert_eq!(station_key(w, "file://localhost/tmp/", "main"), station_key(w, "/tmp", "main"));
        assert_eq!(push_reported_destination(&["To /tmp/a.git".into(), "To /tmp/b.git".into()]), Some("/tmp/b.git"));
        assert_eq!(push_reported_destination(&["error: failed to push some refs to '/tmp/b.git'".into()]), Some("/tmp/b.git"));
        assert_eq!(push_reported_destination(&["Everything up-to-date".into()]), None);
        // git prints an scp destination with no `user@` (12-11 06:00Z: "git push reported target
        // github.com:example-org-community-dev/clockdag-protocol.git"); it is the scp URL it pushed to, and no other.
        let scp = "git@example.invalid:org/repo.git";
        assert_eq!(git_anonymized(scp), "example.invalid:org/repo.git");
        assert_eq!(canonical_destination(w, "example.invalid:org/repo.git"), canonical_destination(w, &git_anonymized(scp)));
        assert_eq!(canonical_destination(w, "ssh://example.invalid/org/repo.git"), canonical_destination(w, &git_anonymized("ssh://git@example.invalid/org/repo.git")));
        assert_eq!(canonical_destination(w, "https://example.invalid/org/repo.git"), canonical_destination(w, &git_anonymized("https://u:pw@example.invalid/org/repo.git")));
        assert_ne!(canonical_destination(w, "example.invalid:org/other.git"), canonical_destination(w, &git_anonymized(scp)));
        assert_eq!(git_anonymized("/srv/a@b:c/repo.git"), "/srv/a@b:c/repo.git");
    }

    #[test]
    fn persistence_audit11_teeth_record_refuses_lock_and_ledger_symlinks() {
        use super::{Lander, Map, LEDGER};
        use std::os::unix::fs::symlink;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("audit11-lander-{}-{nanos}", std::process::id()));
        let fleet = dir.join("fleet");
        let fab = dir.join("fab");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&fleet).unwrap();
        std::fs::create_dir_all(&fab).unwrap();
        std::fs::create_dir_all(&repo).unwrap();

        let lander = Lander::new(&fleet, &fab);
        let sdir = lander.state_dir(&repo);
        std::fs::create_dir_all(&sdir).unwrap();

        let lock_victim = dir.join("created-via-dangling-lock");
        let lock_path = sdir.join(format!("{LEDGER}.lock"));
        symlink(&lock_victim, &lock_path).unwrap();
        let row = Map::new();
        assert!(lander.record(&repo, &row).is_err(), "dangling symlink lock must refuse");
        assert!(
            !lock_victim.exists(),
            "Lander::record must never pre-open lock_path without O_NOFOLLOW and create symlink target"
        );
        std::fs::remove_file(&lock_path).unwrap();

        let ledger_victim = dir.join("victim-ledger.txt");
        std::fs::write(&ledger_victim, b"SENTINEL").unwrap();
        symlink(&ledger_victim, sdir.join(LEDGER)).unwrap();
        assert!(lander.record(&repo, &row).is_err(), "symlinked lands.jsonl must refuse");
        assert_eq!(std::fs::read_to_string(&ledger_victim).unwrap(), "SENTINEL");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The keys the land persists (its state dir's `<base>-<8 hex>` name, a legacy dir's `.repo-id`) and its push
    /// destination verdicts answer each valid spelling as the lander answered it at f3b169446. fleetd-infra routeread's
    /// gen3 line reader answers the quoted, commented and capitalized ones (and a unicode scp user) differently, so a
    /// lander folded onto it would move a project's state dir and its station lock.
    #[test]
    fn persisted_keys_keep_the_landers_own_spelling_reads() {
        let home = std::env::temp_dir().join(format!("lander-keys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let same = "example.invalid/org/repo";
        let digest = fleetd_infra::crypto::sha256_hex(same.as_bytes());
        let spellings: &[(&str, &str)] = &[
            ("https", "[remote \"origin\"]\n\turl = https://example.invalid/Org/Repo.git\n"),
            ("slash", "[remote \"origin\"]\n\turl = https://example.invalid/Org/Repo/\n"),
            ("scp", "[remote \"origin\"]\n\turl = git@example.invalid:Org/Repo.git\n"),
            ("ssh", "[remote \"origin\"]\n\turl = ssh://git@example.invalid/Org/Repo\n"),
            ("quoted", "[remote \"origin\"]\n\turl = \"https://example.invalid/Org/Repo.git\"\n"),
            ("comment", "[remote \"origin\"]\n\turl = https://example.invalid/Org/Repo.git # mirror\n"),
            ("section-case", "[Remote \"origin\"]\n\turl = https://example.invalid/Org/Repo.git\n"),
            ("key-case", "[remote \"origin\"]\n\tURL = https://example.invalid/Org/Repo.git\n"),
        ];
        for (name, config) in spellings {
            let root = home.join(name);
            std::fs::create_dir_all(root.join(".git")).unwrap();
            std::fs::write(root.join(".git").join("config"), config).unwrap();
            assert_eq!(project_identity(&root), same, "{name}");
            let fab = home.join("fab");
            assert_eq!(repo_state_dir(&fab, &root), fab.join(format!("{name}-{}", &digest[..8])), "{name}");
        }
        let w = std::path::Path::new("/tmp");
        assert_eq!(canonical_destination(w, "jörg@example.invalid:Org/Repo.git"), same);
        assert_eq!(canonical_destination(w, "ssh://git@example.invalid/Org/Repo/"), same);
        assert_eq!(canonical_destination(w, "HTTPS://example.invalid/Org/Repo.git"), "https://example.invalid/org/repo");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn attached_refusal_clears_earlier_refusal_when_later_landed_or_already_row_exists() {
        let pre = Preflight {
            t: Instant::now(),
            repo: Arc::new(Repo::new(Path::new("/tmp"))),
            remote: "origin".into(),
            branch: "main".into(),
            url: "/tmp/origin.git".into(),
            tip: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            lane: "lane/x".into(),
            base: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
        };
        let since = 1_700_000_000.0;
        for later in ["landed", "already"] {
            let rows = vec![
                json!({
                    "ts": since - 2.0,
                    "tip": pre.tip,
                    "lane": pre.lane,
                    "apply": true,
                    "outcome": "refused:push",
                    "why": "earlier push refusal",
                }),
                json!({
                    "ts": since + 1.0,
                    "tip": pre.tip,
                    "lane": pre.lane,
                    "apply": true,
                    "outcome": later,
                }),
            ];
            assert_eq!(
                attached_refusal(&rows, &pre, "attempt-holder", since),
                None,
                "later {later} row must clear an earlier refusal within 5s"
            );
        }
        // A concurrent dry-run row does not mask the holder's refusal.
        let with_dry_run = vec![
            json!({
                "ts": since + 0.5,
                "tip": pre.tip,
                "lane": pre.lane,
                "apply": true,
                "attempt": "attempt-holder",
                "outcome": "refused:push",
                "why": "holder push failed",
            }),
            json!({
                "ts": since + 0.6,
                "tip": pre.tip,
                "lane": pre.lane,
                "apply": false,
                "outcome": "dry-run",
            }),
        ];
        assert_eq!(
            attached_refusal(&with_dry_run, &pre, "attempt-holder", since),
            Some(("refused:push".to_owned(), "holder push failed".to_owned())),
            "dry-run row must not clear a holder refusal"
        );
        // An earlier refusal from a different attempt is ignored when rows carry attempt ids.
        let other_attempt = vec![json!({
            "ts": since - 1.0,
            "tip": pre.tip,
            "lane": pre.lane,
            "apply": true,
            "attempt": "attempt-prior",
            "outcome": "refused:push",
            "why": "prior attempt failed",
        })];
        assert_eq!(
            attached_refusal(&other_attempt, &pre, "attempt-holder", since),
            None,
            "a different attempt's refusal must not be attributed to holder"
        );
    }

    #[test]
    fn station_admits_at_most_one_live_waiter_per_tip_or_lane() {
        let station = Arc::new(Station::default());
        let threads = 8;
        let start = Arc::new(std::sync::Barrier::new(threads));
        let done = Arc::new(std::sync::Barrier::new(threads));
        let results: Vec<Result<String, String>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..threads)
                .map(|i| {
                    let station = Arc::clone(&station);
                    let start = Arc::clone(&start);
                    let done = Arc::clone(&done);
                    scope.spawn(move || {
                        let attempt = format!("a{i}");
                        start.wait();
                        let res = Ticket::submit_or_incumbent(&station, "tip-a", "lane/a", &attempt);
                        let outcome = match &res {
                            Ok(_) => Ok(attempt),
                            Err(holder) => Err(holder.attempt.clone()),
                        };
                        done.wait();
                        drop(res);
                        outcome
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let winners: Vec<&str> = results.iter().filter_map(|r| r.as_ref().ok().map(String::as_str)).collect();
        let losers: Vec<&str> = results.iter().filter_map(|r| r.as_ref().err().map(String::as_str)).collect();
        assert_eq!(winners.len(), 1, "exactly one concurrent caller may be admitted: {results:?}");
        assert_eq!(losers.len(), threads - 1);
        assert!(losers.iter().all(|h| *h == winners[0]), "every attached caller sees the one winner: {results:?}");
        assert!(station.line.lock().unwrap().waiting.is_empty(), "dropping the winning ticket clears the line");

        // has_attempt tracks the exact holder attempt, not a later replacement on the same (tip, lane).
        let first = Ticket::submit_or_incumbent(&station, "tip-a", "lane/a", "a-first").unwrap();
        assert!(station.has_attempt("a-first"));
        drop(first);
        let _second = Ticket::submit_or_incumbent(&station, "tip-a", "lane/a", "a-second").unwrap();
        assert!(!station.has_attempt("a-first"));
        assert!(station.has_attempt("a-second"));
    }
}

#[cfg(test)]
mod unshallow_helper_tests {
    use super::*;

    fn git(dir: &Path, line: &str) {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(line)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()
            .unwrap();
        assert!(out.status.success(), "{line}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// fleet-codex 34636224: the push's pre-effect fast-forward guard reads exact ancestry under the pinned object policy.
    /// A replace ref or a graft written between the pin and the check can lend the head a parent it does not have; the
    /// guard answers from the real commit graph, so a head that does not descend from the read base never passes it.
    #[test]
    fn the_push_guard_reads_ancestry_past_a_replace_ref_or_a_graft() {
        let root = std::env::temp_dir().join(format!("lander-guard-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        git(
            &root,
            "git init -q -b main && echo r > r.txt && git add r.txt && git commit -qm root && git branch side && \
             echo b > b.txt && git add b.txt && git commit -qm base && git checkout -q side && echo h > h.txt && \
             git add h.txt && git commit -qm head && git checkout -q main",
        );
        let rev = |r: &str| {
            let out = std::process::Command::new("git").args(["rev-parse", r]).current_dir(&root).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let (base, head) = (rev("main"), rev("side"));
        let bound = Duration::from_secs(30);
        let plain = |root: &Path| {
            std::process::Command::new("git")
                .args(["merge-base", "--is-ancestor", &base, &head])
                .current_dir(root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .status()
                .unwrap()
                .success()
        };
        assert_eq!(exact_descends(&root, &base, &head, bound), Some(false));
        git(&root, &format!("git replace --graft {head} {base}"));
        assert!(plain(&root), "the replace ref must lend the head the base as its parent to an unpinned read");
        assert_eq!(exact_descends(&root, &base, &head, bound), Some(false), "a replace ref passed the push guard");
        git(&root, &format!("git replace -d {head} && printf '%s %s\\n' {head} {base} > .git/info/grafts"));
        assert!(plain(&root), "the graft must lend the head the base as its parent to an unpinned read");
        assert_eq!(exact_descends(&root, &base, &head, bound), Some(false), "a graft passed the push guard");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// neon 197ecc6e P1 (lander.rs whole_history): the repository a land keeps holds helpers that read .git/shallow when
    /// they started. An unshallow that leaves those helpers kept leaves every later read on the cut history; the
    /// unshallow drops the kept repository, so the next read is a new one.
    #[test]
    fn an_unshallow_drops_the_kept_repository_and_its_helpers() {
        let root = std::env::temp_dir().join(format!("lander-unshallow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        let src = root.join("src");
        git(&src, "git init -q -b main && for n in a b c; do echo $n > $n.txt && git add $n.txt && git commit -qm $n; done");
        let url = format!("file://{}", src.display());
        git(&root, &format!("git clone -q --depth=1 {url} work"));
        let work = root.join("work");
        assert!(shallow_cut(&work, Duration::from_secs(10)).is_some(), "the plant must be shallow");
        let lander = Lander::pinned(Settings::default(), &root.join("fleet"), &root.join("fab"));
        let kept = lander.repo(&checkout_root(&work).unwrap());
        let mut say = Vec::new();
        lander.whole_history(&work, "origin", "main", &url, &[], &mut say).unwrap();
        assert!(shallow_cut(&work, Duration::from_secs(10)).is_none(), "the checkout is whole after the unshallow: {say:?}");
        let next = lander.repo(&checkout_root(&work).unwrap());
        assert!(!Arc::ptr_eq(&kept, &next), "the repository kept over the shallow cut must not answer after the unshallow");
        let _ = std::fs::remove_dir_all(&root);
    }
}
