//! Duty 4's land meter: `fleet land meter [--json] [--days N] [--repo DIR]` and the pass the land service runs after each applied land settles.

mod reviews;

use super::super::git::{self, is_oid};
use super::super::ports::Filing;
use super::readycost;
use super::{checkout_root, common_gitdir, now, over, project_root, round, train_root, trunk_of, Lander, LEDGER};
use crate::watch::lands::ProofJob;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use fleetd_infra::tail::{StatKey, Tail};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// Commits one pass reads past the trunk cursor; a longer run is read newest first up to this many and the rest is said.
const CITES_MAX_COMMITS: usize = 500;
/// The meter's own state key for the trunk cursor (`land-meter.json`).
const CITES_KEY: &str = "trunk_cites";
/// Minimum spacing between automatic dead-seat sweeps on the 2-minute resident clock pass (`meter_pass_clock`):
/// the sweep walks `/proc` and reads seat verdicts for every open-task owner, and is documented as the daily sweep.
/// Explicit `fleet land meter` CLI calls still sweep on demand, and so does the first clock pass after any seat's rest
/// record is written (`TaskDoor::rests_changed_since`), so an ordered rest's rows move within one `land.meter.every_s`.
const DEAD_SEAT_SWEEP_CLOCK_INTERVAL_S: f64 = 1800.0;
/// Seconds per minute for converting release-lag seconds to minutes.
const SECS_PER_MIN: f64 = 60.0;

/// Every whole `task/N` token in a commit message, each once, in the order written.
pub(crate) fn task_tokens(message: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tok in message.split(|c: char| !(c.is_alphanumeric() || c == '/' || c == '_' || c == '-')) {
        let exact = tok.strip_prefix("task/").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if exact && !out.iter().any(|t| t == tok) {
            out.push(tok.to_owned());
        }
    }
    out
}

impl Lander {
    fn trunk_cites(
        &self,
        where_: &Path,
        state: &mut Map<String, Value>,
        resolved_head: Option<(&str, &str, &str)>,
        conf: &MeterSettings,
    ) -> Map<String, Value> {
        let mut said = Map::new();
        let Some(door) = self.tasks() else {
            said.insert("why".into(), json!("no task door is bound to this land meter"));
            return said;
        };
        let (remote, branch, head) = match resolved_head {
            Some((r, b, h)) if is_oid(h) => (r.to_owned(), b.to_owned(), h.to_owned()),
            _ => {
                let (remote, branch) = match trunk_of(where_) {
                    Ok(t) => t,
                    Err(why) => {
                        said.insert("why".into(), json!(why));
                        return said;
                    }
                };
                let trunk = format!("refs/remotes/{remote}/{branch}");
                let r = git::run(where_, &["rev-parse", "--verify", "-q", &trunk], Duration::from_secs(conf.git_probe_s), &[]);
                let head = git::py_strip(&r.out).to_owned();
                if !r.ok() || !is_oid(&head) {
                    said.insert("why".into(), json!(format!("{trunk} does not read in {}", where_.display())));
                    return said;
                }
                (remote, branch, head)
            }
        };
        let trunk = format!("refs/remotes/{remote}/{branch}");
        let kept = state.get(CITES_KEY).and_then(|c| c.get("cursor")).and_then(Value::as_str).map(str::to_owned);
        state.insert(CITES_KEY.into(), json!({"cursor": head}));
        said.insert("cursor".into(), json!(head));
        let Some(cursor) = kept.filter(|c| is_oid(c)) else {
            said.insert("why".into(), json!("first pass: the cursor is set at the trunk head; nothing before it is read"));
            return said;
        };
        if cursor == head {
            return said;
        }
        if !git::run(where_, &["merge-base", "--is-ancestor", &cursor, &head], Duration::from_secs(conf.git_probe_s), &[]).ok() {
            said.insert("why".into(), json!(format!("the cursor {} is not under {trunk}; restarted at its head", &cursor[..12])));
            return said;
        }
        let range = format!("{cursor}..{head}");
        let max = format!("--max-count={}", CITES_MAX_COMMITS + 1);
        let log = git::run(where_, &["log", &max, "--format=%H%x1f%B%x1e", &range], Duration::from_secs(conf.git_read_s), &[]);
        if !log.ok() {
            said.insert("why".into(), json!(format!("git log {range} does not read: {}", git::py_strip(&log.err))));
            return said;
        }
        let mut commits: Vec<(&str, &str)> = log
            .out
            .split('\x1e')
            .filter_map(|c| c.trim_start_matches('\n').split_once('\x1f'))
            .filter(|(sha, _)| is_oid(sha))
            .collect();
        if commits.len() > CITES_MAX_COMMITS {
            commits.truncate(CITES_MAX_COMMITS);
            said.insert("skipped".into(), json!(format!("more than {CITES_MAX_COMMITS} commits past the cursor; the oldest were not read")));
        }
        // One observation per row per pass, citing the newest commit that names it (a train lands several commits that
        // name one row; the row's one `observed` slot keeps the newest anyway, and history keeps the rest in git).
        let mut named: Vec<(String, &str)> = Vec::new();
        for (sha, message) in &commits {
            for id in task_tokens(message) {
                if !named.iter().any(|(seen, _)| *seen == id) {
                    named.push((id, sha));
                }
            }
        }
        let (mut observed, mut passed, mut refused) = (Vec::new(), Vec::new(), Vec::new());
        for (id, sha) in named.into_iter().rev() {
            match door.state(&id).as_deref() {
                Some("open" | "active" | "late" | "met" | "orphaned") => {}
                other => {
                    passed.push(json!({"task": id, "sha": sha, "state": other}));
                    continue;
                }
            }
            let evidence = format!("trunk: commit {sha} reached {remote}/{branch} and its message names {id}");
            match door.observed(&id, &evidence, false, Some(where_)) {
                Ok(()) => observed.push(json!({"task": id, "sha": sha})),
                Err(why) => refused.push(json!({"task": id, "sha": sha, "why": why})),
            }
        }
        said.insert("observed".into(), json!(observed));
        said.insert("passed".into(), json!(passed));
        said.insert("refused".into(), json!(refused));
        said
    }
}

impl Lander {
    /// LEDGER FOLLOW-ON ITEM (2): the dead-seat sweep the meter's pass runs. Through duty 8's task door,
    /// `fleetd_tasks::handoff::dead_seat_sweep`: every open task row whose owner seat reads Gone or Archived, or rests on
    /// a person's order, is handed to its project lead through the bulk handoff, one notice per lead naming the reason;
    /// when that rest ends, the rows the lead still holds from it go back to the seat. No latch and no cursor:
    /// the sweep is idempotent (a row already with its lead is not a dead seat's row), so the clock's `pass:landmeter`
    /// runs it on every pass (at start, on each land record row, every `land.meter.every_s`); a production front's land
    /// record turns over daily, so this reads as the daily sweep. Activation: the pass is duty 5's clock with NO land
    /// binding, so the sweep runs on this front's clock whether or not any land is bound here; `fleet land meter`
    /// itself is refused until the registry-bindings fix lands, and the sweep does not wait on it.
    ///
    /// A pass with no task door, or a door serving no sweep, says so and reports nothing. A pass that moved rows says
    /// what it moved; a pass that moved none reads `{"swept": true}`, with `lines` naming each row it left and why when
    /// there are any, else nothing more (the meter's report is read every day). The key is `swept`, not the keeper
    /// `ran` span's name: prior_hotfix_05c5688a945c's tooth bans any non-comment `"ran"` line in this crate until the
    /// span is ported for real, and this report is unrelated to it. A fault (the record did not read, a write refused)
    /// is `why`, which the pass reports as errors.dead_seat_sweep.
    fn dead_seat_sweep(&self, at: f64, clock_pass: bool) -> Map<String, Value> {
        let mut said = Map::new();
        let Some(door) = self.tasks() else {
            said.insert("why".into(), json!("no task door is bound to this land meter"));
            return said;
        };
        if clock_pass {
            let last = *self.last_dead_sweep.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(prev) = last {
                // A rest written since the last sweep sweeps now: an ordered rest hands its rows over on this pass.
                if at >= prev && (at - prev) < DEAD_SEAT_SWEEP_CLOCK_INTERVAL_S && !door.rests_changed_since(prev) {
                    said.insert("swept".into(), json!(true));
                    return said;
                }
            }
        }
        match door.sweep_dead_seats() {
            Err(why) => {
                said.insert("why".into(), json!(why));
            }
            Ok((0, lines)) => {
                if clock_pass {
                    *self.last_dead_sweep.lock().unwrap_or_else(|p| p.into_inner()) = Some(at);
                }
                said.insert("swept".into(), json!(true));
                // Why each row stayed (and what the door refused) reaches the report even when nothing moved.
                if !lines.is_empty() {
                    said.insert("lines".into(), json!(lines));
                }
            }
            Ok((moved, lines)) => {
                if clock_pass {
                    *self.last_dead_sweep.lock().unwrap_or_else(|p| p.into_inner()) = Some(at);
                }
                said.insert("moved".into(), json!(moved));
                said.insert("lines".into(), json!(lines));
            }
        }
        said
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LateFlight {
    pub lane: String,
    pub age_s: f64,
    pub expected_s: f64,
}

pub(crate) const STATE_NAME: &str = "land-meter.json";
pub const REPORT_NAME: &str = "land-meter-report.json";
const STATE_VERSION: i64 = 1;
const DAY: f64 = 86400.0;
pub(crate) const USAGE: &str = "usage: fleet land meter [--json] [--days N] [--repo DIR]\n  The land outcomes from the records that already exist: moves of main and landed lanes, push-tests rung minutes and rung CPU-seconds per landed lane, over 24 h and --days (default land.meter.retain_days), and each stage against its own band (land.meter.history_*). An outcome its records cannot give reads UNKNOWN with why.";
const RUNG_MIN: &str = "rung_min_per_land";
const RUNG_CPU: &str = "rung_cpu_s";
const LAND_P50: &str = "land_p50_min";
const RELEASE_LAG: &str = "release_lag_min";
const LAG_KEY: &str = "release_lag";
/// The follower's state file in its estate (fleetd-release release_follower.rs `follow-state.json`).
const FOLLOW_STATE: &str = "follow-state.json";
const DRIVER_LOG_KEY: &str = "release.follow.land_runs";
const FOLLOW_ROOT_KEY: &str = "release.follow.estate_root";
const FOLLOW_REPO_KEY: &str = "release.follow.repo";
const NODE_WAIT: &str = "node_wait_s";
const KEEPER_WALL_UNREAD: &str = "the trunk keeper's pass wall (a pass's start to its \
     publication): fleetd-gates keeper appends its verdict rows (<fab home>/<project>/.state/\
     trunk-keeper.verdicts.jsonl) with no pass_wall and an `at` equal to `published_at`, so no pass start is kept to measure from";
const STAGES: [(&str, &str, &str, Option<&str>); 6] = [
    (LAND_P50, "commit-to-main p50", "min", None),
    // The land service's record (landfast/land_runs.jsonl): push and requalify seconds over landed lanes.
    (RUNG_MIN, "push-tests rung minutes per landed lane", "min", None),
    (NODE_WAIT, "rung node wait p50", "s", None),
    // The land service's record (landfast/land_runs.jsonl): each landed row's rung_cpu_s, shared by its lanes.
    (RUNG_CPU, "rung CPU-seconds per landed lane", "s", None),
    // The release follower's reading (<estate>/follow-state.json lag.age_s), sampled into the meter's state.
    (RELEASE_LAG, "release lag behind main", "min", None),
    ("keeper_wall_min", "trunk keeper pass wall", "min", Some(KEEPER_WALL_UNREAD)),
];

#[derive(Clone, Debug)]
pub(crate) struct MeterSettings {
    pub retain_days: i64,
    pub read_deadline_s: i64,
    pub history_days: i64,
    pub history_rise_pct: f64,
    pub history_min_days: usize,
    pub history_min_samples: usize,
    pub auto_revert_keys: Vec<String>,
    pub fix_due_h: i64,
    pub fix_priority: String,
    pub fix_project: String,
    pub seat: String,
    pub heal_recheck_s: f64,
    pub band_rows_kept: usize,
    pub trunk_graphs_kept: usize,
    pub git_probe_s: u64,
    pub git_read_s: u64,
    pub slack_x: f64,
    pub target_p50_min: i64,
    pub red_min_per_day: i64,
}

impl Default for MeterSettings {
    fn default() -> Self {
        MeterSettings {
            retain_days: 7,
            read_deadline_s: 86_400,
            history_days: 7,
            history_rise_pct: 50.0,
            history_min_days: 3,
            history_min_samples: 3,
            auto_revert_keys: Vec::new(),
            fix_due_h: 4,
            fix_priority: "P1".into(),
            fix_project: "fleet".into(),
            seat: String::new(),
            heal_recheck_s: 600.0,
            band_rows_kept: 8,
            trunk_graphs_kept: TRUNK_GRAPHS_KEPT,
            git_probe_s: 10,
            git_read_s: 30,
            slack_x: 1.5,
            target_p50_min: 5,
            red_min_per_day: 30,
        }
    }
}

impl MeterSettings {
    /// The host overrides at `at`, each key within its law, else its default (the land settings' own read,
    /// lander.rs Settings::load). Every `land.meter.*`/`land.late.*`/`land.target.*`/`land.red_minutes_cap_per_day`
    /// key is fleet-cataloged, so its override lives in the fleet home's settings.json and is read first; the fab
    /// home's doc answers what the fleet doc does not name (readycost::read_config's own pick order). Only
    /// `land.read.deadline_s` is fab-cataloged and reads the fab doc alone.
    pub(crate) fn read(fleet_home: &Path, fab_home: &Path, at: f64) -> MeterSettings {
        let mut s = MeterSettings::default();
        let fleet_doc = super::cached_override_doc(fleet_home).unwrap_or_default();
        let fab_doc = super::cached_override_doc(fab_home).unwrap_or_default();
        let pick = |key: &str| over(&fleet_doc, key, at).or_else(|| over(&fab_doc, key, at));
        let int = |key: &str, min: i64, max: i64| pick(key).and_then(Value::as_i64).filter(|n| (min..=max).contains(n));
        let text = |key: &str| pick(key).and_then(Value::as_str).filter(|t| !t.trim().is_empty()).map(str::to_owned);
        if let Some(n) = over(&fab_doc, "land.read.deadline_s", at).and_then(Value::as_i64).filter(|n| (60..=604800).contains(n)) {
            s.read_deadline_s = n;
        }
        if let Some(n) = int("land.meter.retain_days", 1, 90) {
            s.retain_days = n;
        }
        if let Some(n) = int("land.meter.history_days", 1, 90) {
            s.history_days = n;
        }
        if let Some(x) = pick("land.meter.history_rise_pct").and_then(Value::as_f64).filter(|x| (1.0..=10000.0).contains(x)) {
            s.history_rise_pct = x;
        }
        if let Some(n) = int("land.meter.history_min_days", 1, 90) {
            s.history_min_days = n as usize;
        }
        if let Some(n) = int("land.meter.history_min_samples", 1, 10000) {
            s.history_min_samples = n as usize;
        }
        if let Some(keys) = pick("land.meter.auto_revert_keys").and_then(Value::as_array) {
            if keys.iter().all(Value::is_string) {
                s.auto_revert_keys = keys.iter().filter_map(Value::as_str).map(str::to_owned).collect();
            }
        }
        if let Some(n) = int("land.meter.fix_due_h", 1, 720) {
            s.fix_due_h = n;
        }
        if let Some(t) = text("land.meter.fix_priority") {
            s.fix_priority = t;
        }
        if let Some(t) = text("land.meter.fix_project") {
            s.fix_project = t;
        }
        if let Some(t) = text("land.meter.seat") {
            s.seat = t.trim().to_owned();
        }
        if let Some(n) = int("land.late.heal_recheck_s", 0, 86400) {
            s.heal_recheck_s = n as f64;
        }
        if let Some(n) = int("land.meter.band_rows_kept", 1, 1000) {
            s.band_rows_kept = n as usize;
        }
        if let Some(n) = int("land.meter.trunk_graphs_kept", 1, 64) {
            s.trunk_graphs_kept = n as usize;
        }
        if let Some(n) = int("land.meter.git_probe_s", 1, 600) {
            s.git_probe_s = n as u64;
        }
        if let Some(n) = int("land.meter.git_read_s", 1, 3600) {
            s.git_read_s = n as u64;
        }
        if let Some(x) = pick("land.target.slack_x").and_then(Value::as_f64).filter(|x| (1.0..=100.0).contains(x)) {
            s.slack_x = x;
        }
        if let Some(n) = int("land.target.p50_min", 1, 10080) {
            s.target_p50_min = n;
        }
        if let Some(n) = int("land.red_minutes_cap_per_day", 0, 1440) {
            s.red_min_per_day = n;
        }
        s
    }
}

/// One move of main: when it reached main, the lanes it landed and its gate's CPU-seconds.
#[derive(Clone, Debug)]
struct Move {
    at: f64,
    lanes: usize,
    rung_cpu_s: Option<f64>,
}

/// One push the gate judged: when, and the gate's seconds (its push and any requalifying pushes).
#[derive(Clone, Debug)]
struct Push {
    at: f64,
    rung_s: f64,
}

#[derive(Clone, Debug)]
struct TrainSeen {
    driver: String,
    width: usize,
    outcome: String,
}

/// One applied `land` row of the land record, as the fold reads it (`meter_records`): its train, its time, its rung log,
/// its gate seconds when it pushed, and its move when it landed one.
#[derive(Clone, Debug)]
struct LandRow {
    train: Option<TrainSeen>,
    at: Option<f64>,
    rung_log: Option<String>,
    push: Option<f64>,
    landed: Option<Landed>,
}

/// A landed row's move: its pushed head, its lanes, its gate's CPU-seconds and the trunk it was pushed over.
#[derive(Clone, Debug)]
struct Landed {
    pushed: String,
    lanes: usize,
    cpu: Option<f64>,
    base: Option<String>,
}

/// One followed record: its cursor, the parsed rows read so far, and the file's stat key when last read.
type Followed<T> = (Tail, T, StatKey);

/// Each land record's applied land rows, read once and followed by offset (`fleetd_infra::tail::Tail`): a pass reads only the rows appended since the one before; a record replaced, cut short, or rewritten in place at the same length is read afresh.
static FOLLOWED: Mutex<BTreeMap<PathBuf, Followed<Vec<LandRow>>>> = Mutex::new(BTreeMap::new());
/// Records followed at once; past it the oldest-named is dropped and read afresh when next asked.
const FOLLOWED_MAX: usize = 64;
/// Bytes one read of a record takes at a time, so a long record is never one allocation.
const FOLLOW_CHUNK: u64 = 16 << 20;

/// Immutable first-parent commit metadata (`oid -> (committer_time, first_parent)`), shared across `unnamed_moves` passes
/// so walking the trunk's recent history costs 0 `git cat-file` calls on commits already seen.
static COMMIT_META: Mutex<BTreeMap<String, (i64, Option<String>)>> = Mutex::new(BTreeMap::new());
const COMMIT_META_MAX: usize = 16_384;

/// Compact parsed row of `<common_gitdir>/fleet-push-reuse.jsonl`, followed by offset so `reuse_summary` reads O(change)
/// bytes per pass instead of re-reading the whole multi-MB reuse ledger every 2 minutes.
#[derive(Clone, Debug)]
struct ReuseRow {
    at: f64,
    has_job: bool,
    rung_s: f64,
    main_debt: u64,
    clean: bool,
    outcome: String,
    rerun: Option<u64>,
    rerun_by: Option<BTreeMap<String, u64>>,
    pair_off: bool,
    selected: Option<u64>,
    head: Value,
}

static FOLLOWED_REUSE: Mutex<BTreeMap<PathBuf, Followed<Vec<ReuseRow>>>> = Mutex::new(BTreeMap::new());

/// Parsed driver outcomes of `release.follow.land_runs`, followed by offset and stat key.
static FOLLOWED_CURRENT_RUNS: Mutex<BTreeMap<PathBuf, Followed<reviews::Driver>>> = Mutex::new(BTreeMap::new());
/// Parsed meter state (`land-meter.json`) cached by `(path, StatKey)` so unchanged passes read 0 bytes from disk.
type StateCacheEntry = (StatKey, Map<String, Value>);
static STATE_CACHE: Mutex<BTreeMap<PathBuf, StateCacheEntry>> = Mutex::new(BTreeMap::new());
/// Parsed release-lag reading from `follow-state.json` cached by `(path, StatKey)` so unchanged passes read 0 bytes.
type FollowLagCacheEntry = (StatKey, Result<(f64, f64), String>);
static FOLLOW_STATE_CACHE: Mutex<BTreeMap<PathBuf, FollowLagCacheEntry>> = Mutex::new(BTreeMap::new());

/// Memoized `commit_to_main` output keyed by `(repo_dir, trunk_head_oid, runs_path, runs_stat_key, window_row_count)`
/// so passes where neither the trunk ref nor the active window of `land_runs.jsonl` moved run 0 `git log` subprocesses.
type CommitToMainKey = (PathBuf, String, PathBuf, (u64, u64, u64, i128, i128), usize);
type CommitToMainVal = (Vec<(f64, f64)>, usize);
static COMMIT_TO_MAIN_CACHE: Mutex<BTreeMap<CommitToMainKey, CommitToMainVal>> = Mutex::new(BTreeMap::new());
const COMMIT_TO_MAIN_CACHE_MAX: usize = 32;
/// Immutable per-land `first_at` epoch keyed by `(base, main, tip)`: a row read once is never walked again.
type CommitToMainRowKey = (String, String, String);
static COMMIT_TO_MAIN_ROWS: Mutex<BTreeMap<CommitToMainRowKey, Option<f64>>> = Mutex::new(BTreeMap::new());
const COMMIT_TO_MAIN_ROWS_MAX: usize = 4_096;
/// The trunk history each checkout's last pass read (`TrunkGraph`, kept by checkout): a pass at the head it was
/// read to runs no `git log`, and a pass after main moved reads only the commits the new head brought (`<trunk>
/// ^<last head> ^<floor>`), never the whole window again. A pass takes its checkout's graph out and runs git with
/// this lock released.
static TRUNK_GRAPHS: Mutex<TrunkGraphs> = Mutex::new(TrunkGraphs::new());
/// `land.meter.trunk_graphs_kept`'s default: checkouts whose trunk graph is kept at once (one measured checkout per
/// project); past it the least recently stored graph goes.
const TRUNK_GRAPHS_KEPT: usize = 4;
/// Commits a kept trunk graph may hold; a longer window is read whole each pass and not kept.
const TRUNK_GRAPH_NODES_MAX: usize = 200_000;

pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{peek, Reading};
    let mut out = Vec::new();
    let r = Reading::new("gates.meter.followed", "land/lander/meter.rs:FOLLOWED", "FOLLOWED_MAX").bound(FOLLOWED_MAX);
    out.push(match peek(&FOLLOWED) {
        Ok(m) => r.entries(m.len()),
        Err(why) => r.skipped(why),
    });
    let r = Reading::new("gates.meter.commit_meta", "land/lander/meter.rs:COMMIT_META", "COMMIT_META_MAX")
        .bound(COMMIT_META_MAX);
    out.push(match peek(&COMMIT_META) {
        Ok(m) => r.entries(m.len()),
        Err(why) => r.skipped(why),
    });
    let r = Reading::new("gates.meter.followed_reuse", "land/lander/meter.rs:FOLLOWED_REUSE", "FOLLOWED_MAX")
        .bound(FOLLOWED_MAX);
    out.push(match peek(&FOLLOWED_REUSE) {
        Ok(m) => r.entries(m.len()),
        Err(why) => r.skipped(why),
    });
    let r = Reading::new("gates.meter.followed_current_runs", "land/lander/meter.rs:FOLLOWED_CURRENT_RUNS", "FOLLOWED_MAX")
        .bound(FOLLOWED_MAX);
    out.push(match peek(&FOLLOWED_CURRENT_RUNS) {
        Ok(m) => r.entries(m.len()),
        Err(why) => r.skipped(why),
    });
    let r = Reading::new("gates.meter.commit_to_main", "land/lander/meter.rs:COMMIT_TO_MAIN_CACHE", "COMMIT_TO_MAIN_CACHE_MAX")
        .bound(COMMIT_TO_MAIN_CACHE_MAX);
    out.push(match peek(&COMMIT_TO_MAIN_CACHE) {
        Ok(m) => r.entries(m.len()),
        Err(why) => r.skipped(why),
    });
    let r = Reading::new("gates.meter.commit_to_main_rows", "land/lander/meter.rs:COMMIT_TO_MAIN_ROWS", "COMMIT_TO_MAIN_ROWS_MAX")
        .bound(COMMIT_TO_MAIN_ROWS_MAX);
    out.push(match peek(&COMMIT_TO_MAIN_ROWS) {
        Ok(m) => r.entries(m.len()),
        Err(why) => r.skipped(why),
    });
    let r = Reading::new("gates.meter.trunk_graphs", "land/lander/meter.rs:TRUNK_GRAPHS", "land.meter.trunk_graphs_kept");
    out.push(match peek(&TRUNK_GRAPHS) {
        Ok(m) => r.bound(m.cap).entries(m.kept.len()),
        Err(why) => r.bound(TRUNK_GRAPHS_KEPT).skipped(why),
    });
    let r = Reading::new("gates.meter.state_cache", "land/lander/meter.rs:STATE_CACHE", "FOLLOWED_MAX")
        .bound(FOLLOWED_MAX);
    out.push(match peek(&STATE_CACHE) {
        Ok(m) => r.entries(m.len()),
        Err(why) => r.skipped(why),
    });
    let r = Reading::new("gates.meter.follow_state_cache", "land/lander/meter.rs:FOLLOW_STATE_CACHE", "FOLLOWED_MAX")
        .bound(FOLLOWED_MAX);
    out.push(match peek(&FOLLOW_STATE_CACHE) {
        Ok(m) => r.entries(m.len()),
        Err(why) => r.skipped(why),
    });
    out
}

/// Drop a followed record when it shrank or was rewritten in place (same inode, did not grow past the cursor, yet the
/// stat key moved), so the pass reads it afresh. A genuine append grows past the cursor and keeps the O(change) delta
/// read; inode replacement resets inside `Tail::read`.
fn reset_if_rewritten_in_place<T>(followed: &mut BTreeMap<PathBuf, Followed<T>>, path: &Path, now: StatKey) {
    if followed
        .get(path)
        .is_some_and(|(tail, _, key)| tail.at() > now.size || (key != &now && key.ino == now.ino && tail.at() >= now.size))
    {
        followed.remove(path);
    }
}

/// A land record's applied land rows, the bytes appended since the last pass alone read.
fn land_rows<'a>(followed: &'a mut BTreeMap<PathBuf, Followed<Vec<LandRow>>>, ledger: &Path) -> std::io::Result<&'a [LandRow]> {
    let Some(now) = fleetd_infra::tail::stat_key(ledger)? else {
        followed.remove(ledger);
        return Ok(&[]);
    };
    if followed.get(ledger).is_some_and(|(tail, _, key)| *key == now && tail.at() == now.size) {
        return Ok(followed.get(ledger).map_or(&[], |(_, rows, _)| rows.as_slice()));
    }
    if !followed.contains_key(ledger) {
        while followed.len() >= FOLLOWED_MAX {
            let Some(first) = followed.keys().next().cloned() else { break };
            followed.remove(&first);
        }
    }
    reset_if_rewritten_in_place(followed, ledger, now);
    let (tail, rows, key) = followed
        .entry(ledger.to_path_buf())
        .or_insert_with(|| (Tail::new(ledger), Vec::new(), now));
    *key = now;
    loop {
        let delta = match tail.read(FOLLOW_CHUNK) {
            Ok(d) => d,
            Err(e) => {
                followed.remove(ledger);
                return Err(e);
            }
        };
        if delta.reset {
            rows.clear();
        }
        if delta.bytes.is_empty() {
            break;
        }
        for line in String::from_utf8_lossy(&delta.bytes).lines() {
            if let Some(row) = land_row(line) {
                rows.push(row);
            }
        }
    }
    Ok(followed.get(ledger).map_or(&[], |(_, rows, _)| rows.as_slice()))
}

/// One record line as the fold reads it: None for a row that is no applied land.
fn land_row(line: &str) -> Option<LandRow> {
    let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else { return None };
    if row.get("kind").and_then(Value::as_str) != Some("land") || row.get("apply").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let train = row.get("train").and_then(Value::as_object).filter(|t| t.get("role").and_then(Value::as_str) == Some("train")).map(|t| {
        let width = t.get("lanes").and_then(Value::as_array).map_or(0, Vec::len);
        let outcome = if row.get("budget_ended") == Some(&json!(true)) {
            super::width::BUDGET.to_owned()
        } else {
            row.get("outcome").and_then(Value::as_str).unwrap_or("").to_owned()
        };
        TrainSeen { driver: t.get("driver").and_then(Value::as_str).unwrap_or("?").to_owned(), width, outcome }
    });
    let phases = row.get("phases").and_then(Value::as_object);
    let push = phases.filter(|p| p.contains_key("push")).map(|p| ["push", "requalify"].iter().filter_map(|k| p.get(*k)).filter_map(Value::as_f64).sum::<f64>());
    let pushed = row.get("pushed").and_then(Value::as_str).filter(|p| is_oid(p));
    let landed = pushed.filter(|_| row.get("outcome").and_then(Value::as_str) == Some("landed")).map(|pushed| Landed {
        pushed: pushed.to_owned(),
        lanes: row_lanes(&row).len(),
        cpu: row.get("rung_cpu_s").and_then(Value::as_f64),
        base: row.get("base").and_then(Value::as_str).filter(|b| is_oid(b)).map(str::to_owned),
    });
    Some(LandRow {
        train,
        at: row_at(&row),
        rung_log: row.get("rung_log").and_then(Value::as_str).filter(|l| !l.is_empty()).map(str::to_owned),
        push,
        landed,
    })
}

#[derive(Default)]
struct Records {
    reviews: Option<Result<reviews::Evidence, String>>,
    moves: Vec<Move>,
    pushes: Vec<Push>,
    rung_logs: Vec<(f64, String)>,
    trains: Vec<TrainSeen>,
    trunk_fault: Option<String>,
    record_fault: Option<String>,
    commit_to_main: Vec<(f64, f64)>,
    commit_fault: Option<String>,
    /// RELEASE_LAG's samples: (the follower's reading time, minutes), as the meter's state keeps them.
    lag: Vec<(f64, f64)>,
    /// Why this pass took no release-lag sample.
    lag_fault: Option<String>,
    node_wait: Vec<(f64, f64)>,
    node_wait_fault: Option<String>,
    /// What each read stage reads, said in its band.
    reads: BTreeMap<&'static str, String>,
}

fn median(xs: &[f64]) -> Option<f64> {
    let mut xs: Vec<f64> = xs.iter().copied().filter(|x| x.is_finite()).collect();
    if xs.is_empty() {
        return None;
    }
    xs.sort_by(|a, b| a.total_cmp(b));
    let mid = xs.len() / 2;
    Some(if xs.len() % 2 == 1 { xs[mid] } else { (xs[mid - 1] + xs[mid]) / 2.0 })
}

fn pct(xs: &[f64], q: f64) -> Option<f64> {
    let mut xs: Vec<f64> = xs.iter().copied().filter(|x| x.is_finite()).collect();
    if xs.is_empty() {
        return None;
    }
    xs.sort_by(|a, b| a.total_cmp(b));
    let rank = q * (xs.len() - 1) as f64;
    let i = if q == 0.5 { rank.round_ties_even() } else { rank.round() };
    Some(xs[(i as usize).min(xs.len() - 1)])
}

fn day_of(at: f64) -> i64 {
    (at / DAY).floor() as i64
}

fn clock_day_hm(at: f64) -> String {
    let secs = at.floor() as i64;
    let (_, m, d) = fleetd_infra::time::civil_from_days(secs.div_euclid(86400));
    let rest = secs.rem_euclid(86400);
    format!("{m:02}-{d:02} {:02}:{:02}Z", rest / 3600, rest % 3600 / 60)
}

fn value_said(value: Option<f64>, unit: &str) -> String {
    match value {
        None => "?".into(),
        Some(v) if v.abs() < 10.0 => format!("{v:.1} {unit}"),
        Some(v) => format!("{v:.0} {unit}"),
    }
}

fn band_words(got: &Map<String, Value>) -> String {
    let unit = got.get("unit").and_then(Value::as_str).unwrap_or("");
    let num = |k: &str| got.get(k).and_then(Value::as_f64);
    format!(
        "the {} regressed over its own band: {} over the last 24 h against its {}-day median {} (limit {})",
        got.get("label").and_then(Value::as_str).unwrap_or(""),
        value_said(num("current"), unit),
        got.get("days").and_then(Value::as_u64).unwrap_or(0),
        value_said(num("base"), unit),
        value_said(num("limit"), unit)
    )
}

fn row_lanes(row: &Map<String, Value>) -> Vec<String> {
    let train = row.get("train").and_then(Value::as_object);
    if train.and_then(|t| t.get("role")).and_then(Value::as_str) == Some("train") {
        let lanes: Vec<String> =
            train.and_then(|t| t.get("lanes")).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
        if !lanes.is_empty() {
            return lanes;
        }
    }
    vec![row.get("lane").and_then(Value::as_str).unwrap_or("").to_owned()]
}

/// A row's moment: when it pushed (ignoring `pushed_ts` on `settled_unknown_push` reconciliation rows, which stamped
/// confirmation rather than the push), else its start plus its wall, else its start.
fn row_at(row: &Map<String, Value>) -> Option<f64> {
    let num = |k: &str| row.get(k).and_then(Value::as_f64);
    let pushed = if fleetd_infra::json::truthy_opt(row.get("settled_unknown_push")) { None } else { num("pushed_ts") };
    pushed.or_else(|| Some(num("ts")? + num("wall_s").unwrap_or(0.0)))
}

/// Parsed `fleet land meter` arguments before any repository or filesystem effects.
pub(crate) enum MeterArgs {
    Help,
    Run { where_: PathBuf, days: Option<i64>, json_out: bool },
}

pub(crate) fn parse_args(args: &[String], cwd: &Path, spelling: &str) -> Result<MeterArgs, super::Answer> {
    let (mut json_out, mut days, mut repo) = (false, None::<i64>, None::<String>);
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match (a, args.get(i + 1)) {
            ("--json", _) => json_out = true,
            ("--days", Some(n)) if n.parse::<i64>().is_ok_and(|n| n >= 1) => {
                days = n.parse().ok();
                i += 1;
            }
            ("--repo", Some(r)) => {
                repo = Some(r.clone());
                i += 1;
            }
            ("-h" | "--help", _) => return Ok(MeterArgs::Help),
            _ => {
                let mut out = super::Answer::default();
                out.notes.push(format!("{spelling} meter: unknown or incomplete argument {}\n{USAGE}", super::shell_quote(a)));
                out.notes.push(super::announce_exit(super::RC_USAGE, spelling));
                out.rc = super::RC_USAGE;
                return Err(out);
            }
        }
        i += 1;
    }
    let where_ = match repo {
        Some(r) if Path::new(&r).is_absolute() => PathBuf::from(r),
        Some(r) => cwd.join(r),
        None => cwd.to_owned(),
    };
    Ok(MeterArgs::Run { where_, days, json_out })
}

impl Lander {
    /// One `fleet land meter` call's words after `meter`, answered: the pass (`meter_pass`), then its report.
    pub fn meter(&self, args: &[String], cwd: &Path, spelling: &str) -> super::Answer {
        match parse_args(args, cwd, spelling) {
            Err(out) => out,
            Ok(MeterArgs::Help) => super::Answer { lines: vec![USAGE.into()], ..super::Answer::default() },
            Ok(MeterArgs::Run { where_, days, json_out }) => {
                let mut out = super::Answer::default();
                let at = now();
                let report = self.meter_pass(&where_, at, days);
                if json_out {
                    out.lines.push(fleetd_infra::pyjson::dumps_value(&Value::Object(report), None, true));
                } else {
                    out.lines.extend(report_lines(&report));
                }
                out
            }
        }
    }

    /// `fleet land meter` for a served caller with no land binding (duty.rs): the clock's last published pass over the
    /// measured checkout (`pass:landmeter`, `published`), read and never run again, since a pass keeps the meter's state and
    /// steps band rows through duty 8. The answer names its source: the report file and how old its pass is.
    pub fn meter_kept(&self, measured: &Path, days: Option<i64>, json_out: bool) -> super::Answer {
        let dir = self.state_dir(&project_root(measured));
        let path = dir.join(REPORT_NAME);
        let mut out = super::Answer::default();
        let mut unknown = |why: String| {
            out.notes.push(format!("fleet land meter: UNKNOWN: {why}"));
            out.rc = 1;
        };
        let doc = match published(&dir) {
            Ok(Some(doc)) => doc,
            Ok(None) => {
                unknown(format!("no kept land meter report at {} yet: the clock's pass:landmeter has published none", path.display()));
                return out;
            }
            Err(why) => {
                unknown(why);
                return out;
            }
        };
        let mut report = doc.get("report").and_then(Value::as_object).cloned().unwrap_or_default();
        let kept_days = report.get("days").and_then(Value::as_i64);
        if let Some(d) = days.filter(|d| Some(*d) != kept_days) {
            unknown(format!(
                "the kept report covers {} days; a pass over --days {d} keeps the meter's state, which needs this caller's land binding",
                kept_days.map_or_else(|| "UNKNOWN".to_owned(), |k| k.to_string())
            ));
            return out;
        }
        let at = doc.get("at").and_then(Value::as_f64);
        let age = at.map_or_else(|| "UNKNOWN".to_owned(), |at| format!("{:.0} s", (now() - at).max(0.0)));
        if json_out {
            let why = "this caller has no land project/repository binding, so the clock's last pass answers and none runs";
            report.insert("source".into(), json!({"kind": "kept-report", "path": path.to_string_lossy(), "at": at, "why": why}));
            out.lines.push(fleetd_infra::pyjson::dumps_value(&Value::Object(report), None, true));
        } else {
            out.lines.push(format!(
                "source: the kept report {} (its pass {age} old); this caller has no land binding, so no pass ran",
                path.display()
            ));
            out.lines.extend(report_lines(&report));
        }
        out
    }

    /// The clock's last published report for the measured checkout (`pass:landmeter`, `published`): its path, and the
    /// document, None when the clock has published none yet. Read, never run (`fleet landproj`, duty.rs).
    pub fn kept_report(&self, measured: &Path) -> (PathBuf, Result<Option<Map<String, Value>>, String>) {
        let dir = self.state_dir(&project_root(measured));
        (dir.join(REPORT_NAME), published(&dir))
    }

    pub(crate) fn meter_pass(&self, where_: &Path, at: f64, days: Option<i64>) -> Map<String, Value> {
        self.meter_pass_inner(where_, at, days, false, None)
    }

    /// Resident clock pass (`timer:pass:landmeter`): identical to `meter_pass`, except the daily dead-seat sweep runs
    /// on its bounded `DEAD_SEAT_SWEEP_CLOCK_INTERVAL_S` cadence instead of walking `/proc` every 2 minutes.
    /// `jobs` is the clock pass's Fab job read (watch/cap.rs), the clocks NODE_WAIT reads; None reads it UNKNOWN.
    pub(crate) fn meter_pass_clock(&self, where_: &Path, at: f64, jobs: Option<&[ProofJob]>) -> Map<String, Value> {
        self.meter_pass_inner(where_, at, None, true, jobs)
    }

    fn meter_pass_inner(&self, where_: &Path, at: f64, days: Option<i64>, clock_pass: bool, jobs: Option<&[ProofJob]>) -> Map<String, Value> {
        let _one = self.meter_turn.lock().unwrap_or_else(|p| p.into_inner());
        let root = project_root(where_);
        let conf = MeterSettings::read(&self.fleet_home, &self.fab_home, at);
        let days = days.unwrap_or(conf.retain_days);
        let today = day_of(at);
        let oldest = (today - conf.history_days).min(day_of(at - days as f64 * DAY)) as f64 * DAY;
        let dir = self.state_dir(&root);
        let state_path = dir.join(STATE_NAME);
        let (mut state, state_fault) = load_state(&state_path);
        let before = state.clone();
        // Resolve trunk declaration and head OID ONCE via the persistent Repo helper (zero redundant .git/config or
        // `git rev-parse` subprocess spawns across unnamed_moves, follower_records, commit_to_main, and trunk_cites).
        let trunk_resolved: Option<(String, String, String)> = trunk_of(where_).ok().and_then(|(remote, branch)| {
            let repo_dir = checkout_root(where_).unwrap_or_else(|| where_.to_owned());
            let reference = format!("refs/remotes/{remote}/{branch}");
            let head = self.repo(&repo_dir).resolve_commit(&reference).ok().flatten()?;
            is_oid(&head).then_some((remote, branch, head))
        });
        let resolved_ref = trunk_resolved.as_ref().map(|(r, b, h)| (r.as_str(), b.as_str(), h.as_str()));
        let mut records = self.meter_records(where_, &dir.join(LEDGER), oldest);
        let lag_keep = (today - conf.history_days).min(day_of(at - conf.retain_days as f64 * DAY)) as f64 * DAY;
        self.follower_records(&mut records, &mut state, where_, &dir, (oldest, lag_keep, conf.trunk_graphs_kept), (resolved_ref, jobs), Duration::from_secs(conf.git_probe_s));
        let band = band(&records, &conf, at);
        let mut steps = Vec::new();
        for (stage, got) in &band {
            if let Some(said) = self.band_step(&mut state, stage, got, &conf, at) {
                steps.push(said);
            }
        }
        let cites = self.trunk_cites(where_, &mut state, resolved_ref, &conf);
        // ledger follow-on (2): the daily dead-seat sweep, run through the task door after the cites (it reads the
        // record; the cites read git).
        let sweep = self.dead_seat_sweep(at, clock_pass);
        // ledger follow-on (3): a daily count of trunk observations as a board number. trunk_cites records the
        // pass's trunk observations; tally them per whole UTC day in the meter state so a board reads one number
        // a day. The clock pass (pass:landmeter) reads no land binding, so the count starts on the first pass
        // after this lands. trunk_cites is cursor- and latch-idempotent (one observation per commit per pass),
        // so the tally never double-counts.
        let obs_now = cites.get("observed").and_then(Value::as_array).map_or(0, |a| a.len());
        let mut obs_daily: Map<String, Value> = state.get("trunk_obs_daily").and_then(Value::as_object).cloned().unwrap_or_default();
        if obs_now > 0 {
            let key = today.to_string();
            let n = obs_daily.get(&key).and_then(Value::as_i64).unwrap_or(0);
            obs_daily.insert(key, json!(n + obs_now as i64));
            let keep_from = today - conf.history_days;
            obs_daily.retain(|k, _| k.parse::<i64>().map_or(true, |d| d >= keep_from));
            state.insert("trunk_obs_daily".into(), Value::Object(obs_daily.clone()));
        }
        let mut errors = Map::new();
        if let Some(fault) = &records.trunk_fault {
            errors.insert("lands".into(), json!(fault));
        }
        if let Some(fault) = &records.record_fault {
            errors.insert("record".into(), json!(fault));
        }
        if let Some(Value::String(fault)) = sweep.get("why") {
            errors.insert("dead_seat_sweep".into(), json!(fault.clone()));
        }
        if let Some(fault) = state_fault {
            errors.insert("state".into(), json!(fault));
        }
        if state != before {
            let bytes = fleetd_infra::pyjson::dumps_value(&Value::Object(state.clone()), None, true);
            let kept = std::fs::create_dir_all(&dir).map_err(|e| e.to_string()).and_then(|()| {
                fleetd_infra::fs::replace_atomic(&state_path, bytes.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
                    .map_err(|e| e.to_string())
            });
            match kept {
                Ok(()) => match super::stat_no_follow(&state_path) {
                    Ok(Some(key)) => cache_state(&state_path, key, state.clone()),
                    Ok(None) | Err(_) => {
                        STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(&state_path);
                    }
                },
                Err(e) => {
                    STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(&state_path);
                    errors.insert("state".into(), json!(format!("{}: {e}", state_path.display())));
                }
            }
        }
        let mut windows = Map::new();
        for (name, start) in [("24h".to_owned(), at - DAY), (format!("{days}d"), at - days as f64 * DAY)] {
            let mut counts = window(&records, start, at);
            let reads = match records.reviews.as_ref() {
                Some(Ok(evidence)) => evidence.summary(start, at, conf.read_deadline_s),
                Some(Err(why)) => json!({"unknown": why}),
                None => Value::Null,
            };
            counts.insert("reviews".into(), reads);
            windows.insert(name, Value::Object(counts));
        }
        let landed = windows["24h"]["landed_lanes"].as_u64().filter(|&n| n > 0 && records.trunk_fault.is_none());
        let (reuse, reuse_fault) = reuse_summary(where_, &self.fleet_home, at - DAY, at, landed);
        if let Some(fault) = reuse_fault {
            errors.insert("reuse".into(), json!(fault));
        }
        let top = top_modules(&records.rung_logs, at - DAY, at);
        let mut out = Map::new();
        out.insert("now".into(), json!(at));
        out.insert("repo".into(), json!(root.to_string_lossy()));
        out.insert("days".into(), json!(days));
        out.insert("targets".into(), json!({"p50_min": conf.target_p50_min, "red_min_per_day": conf.red_min_per_day}));
        let (show_ready, stale_s, extra_specs) = readycost::read_config(&self.fleet_home, &self.fab_home, at);
        if show_ready {
            let (rows, truncated) = if records.record_fault.is_some() {
                (None, false)
            } else {
                readycost::read_tail_rows(&dir.join(LEDGER), 4 * 1024 * 1024)
            };
            let mut extra = Vec::new();
            for spec in &extra_specs {
                extra.extend(readycost::extra_refs(
                    |p, a| {
                        let r = git::run(Path::new(p), a, Duration::from_secs(conf.git_read_s), &[]);
                        if r.ok() { Ok(r.out) } else { Err(r.err) }
                    },
                    spec,
                ));
            }
            let mut trunk_head: Option<Option<String>> = None;
            let mut on_main = |tip: &str| -> bool {
                let head = trunk_head.get_or_insert_with(|| {
                    let (remote, branch) = trunk_of(where_).unwrap_or_else(|_| ("origin".into(), "main".into()));
                    let r = git::run(where_, &["rev-parse", "--verify", "-q", &format!("refs/remotes/{remote}/{branch}")], Duration::from_secs(conf.git_probe_s), &[]);
                    let sha = git::py_strip(&r.out);
                    (r.ok() && !sha.is_empty()).then(|| sha.to_owned())
                });
                let Some(head) = head.as_deref() else { return false };
                git::run(where_, &["merge-base", "--is-ancestor", tip, head], Duration::from_secs(conf.git_probe_s), &[]).ok()
            };
            let cost = readycost::ready_cost(rows.as_deref(), at, &[], &[], &extra, stale_s, truncated, Some(&mut on_main));
            let mut cost_val = cost.to_value();
            if let Some(m) = cost_val.as_object_mut() {
                m.insert("headline".into(), json!(readycost::headline(&cost)));
            }
            out.insert("ready_cost".into(), cost_val);
        }
        out.insert("errors".into(), Value::Object(errors));
        out.insert("windows".into(), Value::Object(windows));
        out.insert("band".into(), Value::Object(band.into_iter().map(|(k, v)| (k, Value::Object(v))).collect()));
        out.insert("band_steps".into(), json!(steps));
        out.insert("trunk_cites".into(), Value::Object(cites));
        out.insert("dead_seat_sweep".into(), Value::Object(sweep));
        out.insert("trunk_obs_daily".into(), Value::Object(obs_daily));
        out.insert("reuse".into(), Value::Object(reuse));
        out.insert("cpu_per_land".into(), json!({"top": top}));
        let s = self.settings();
        out.insert(
            "train_width".into(),
            Value::Object(train_widths(&records, s.train_budget_width_floor, s.train_budget_regrow)),
        );
        if days == conf.retain_days {
            if let Err(why) = publish(&dir, &out, at) {
                if let Some(errors) = out.get_mut("errors").and_then(Value::as_object_mut) {
                    errors.insert("published".into(), json!(why));
                }
            }
        }
        out
    }

    pub fn meter_late(&self, _where_: &Path, at: f64, flying: &[LateFlight]) -> Vec<String> {
        let (show_ready, _, _) = readycost::read_config(&self.fleet_home, &self.fab_home, at);
        if show_ready {
            return Vec::new();
        }
        let conf = MeterSettings::read(&self.fleet_home, &self.fab_home, at);
        flying
            .iter()
            .filter(|f| f.expected_s > 0.0 && f.age_s > conf.slack_x * f.expected_s)
            .map(|f| {
                format!(
                    "land late: {} has run {:.0}s (expected {:.0}s, limit {:.0}s)",
                    f.lane,
                    f.age_s,
                    f.expected_s,
                    conf.slack_x * f.expected_s
                )
            })
            .collect()
    }

    fn current_follow_paths(&self) -> (PathBuf, PathBuf, PathBuf) {
        let global = self.fleet_home.join("_global");
        let g_stat = super::stat_no_follow(&global.join("settings.json")).ok().flatten();
        let f_stat = super::stat_no_follow(&self.fab_home.join("_global").join("settings.json")).ok().flatten();
        {
            let guard = self.current_follow.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((gs, fs, runs, follow, followed)) = guard.as_ref() {
                if *gs == g_stat && *fs == f_stat {
                    return (runs.clone(), follow.clone(), followed.clone());
                }
            }
        }
        use fleetd_store::settings::{catalog::Catalog, products::Product};
        let fleet = Product::fleet(&global, Some(&self.fab_home), Catalog::shipped_fleet_arc());
        let path = |key: &str| expand(&fleet.lookup(key, None).and_then(|(v, _)| v.as_str().map(str::to_owned)).unwrap_or_default(), &global);
        let runs = path(DRIVER_LOG_KEY);
        let follow = path(FOLLOW_ROOT_KEY).join(FOLLOW_STATE);
        let followed = path(FOLLOW_REPO_KEY);
        *self.current_follow.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((g_stat, f_stat, runs.clone(), follow.clone(), followed.clone()));
        (runs, follow, followed)
    }

    // The record's own inputs, each one a distinct source the meter must name in `reads`; grouping them would hide
    // which source a reading came from. Same shape as the rest of this module's readers.
    #[allow(clippy::too_many_arguments)]
    fn follower_records(
        &self,
        records: &mut Records,
        state: &mut Map<String, Value>,
        where_: &Path,
        dir: &Path,
        (oldest, lag_keep, trunk_graphs_kept): (f64, f64, usize),
        (resolved_head, jobs): (TrunkHead<'_>, Option<&[ProofJob]>),
        git_probe: Duration,
    ) {
        let (runs, follow, followed) = self.current_follow_paths();
        let ledger = dir.join(LEDGER);
        let trunk = match resolved_head {
            Some((r, b, _)) => format!("refs/remotes/{r}/{b}"),
            None => trunk_of(where_).map_or_else(|_| "the trunk".to_owned(), |(r, b)| format!("refs/remotes/{r}/{b}")),
        };
        records.reads.insert(
            LAND_P50,
            format!("the land driver's record {} (release.follow.land_runs): each pushed row's lane, its first authored commit to its ts, over {trunk}", runs.display()),
        );
        records.reads.insert(
            RUNG_MIN,
            format!("the land service's record {} (each applied land's push and requalify seconds) over landed lanes, an unnamed move of {trunk} one lane", ledger.display()),
        );
        records.reads.insert(
            RUNG_CPU,
            format!("the land service's record {} (each landed row's rung_cpu_s); the land driver's record {} carries none", ledger.display(), runs.display()),
        );
        records.reads.insert(
            NODE_WAIT,
            format!("the land driver's record {} (each pushed row's preflight_job, pregate_job and train_job), each job's created to started as fabd keeps it", runs.display()),
        );
        records.reads.insert(
            RELEASE_LAG,
            format!("the release follower's reading {} (lag.age_s at lag.at), one sample per reading kept in {}", follow.display(), dir.join(STATE_NAME).display()),
        );
        let root = project_root(where_);
        if super::project_identity(&project_root(&followed)) != super::project_identity(&root) {
            let why = format!(
                "the land and release records follow release.follow.repo {}, another project than this meter's {}",
                followed.display(),
                root.display()
            );
            records.reviews = Some(Err(why.clone()));
            records.commit_fault = Some(why.clone());
            records.node_wait_fault = Some(why.clone());
            records.lag_fault = Some(why);
            return;
        }
        records.reviews = Some(with_driver(&runs, |driver, _| driver.attempts(oldest))
            .map(|attempts| reviews::Evidence::join(attempts, &root, self.tasks.as_deref())));
        match commit_to_main(where_, &runs, oldest, resolved_head, trunk_graphs_kept, git_probe) {
            Ok((samples, unread)) => {
                if samples.is_empty() && unread > 0 {
                    records.commit_fault = Some(format!("{trunk} holds the commits of none of {unread} pushed row(s) of {}", runs.display()));
                }
                records.commit_to_main = samples;
            }
            Err(why) => records.commit_fault = Some(why),
        }
        match (jobs, driver_pushed_rows(&runs, oldest)) {
            (_, Err(why)) => records.node_wait_fault = Some(why),
            (None, Ok(_)) => records.node_wait_fault = Some("no Fab job reader is bound to this pass (the clock's pass:landmeter reads fabd's job record)".into()),
            (Some(jobs), Ok((rows, _))) => (records.node_wait, records.node_wait_fault) = node_wait_samples(&rows, jobs),
        }
        records.lag_fault = sample_release_lag(state, &follow, lag_keep);
        records.lag = lag_ring(state);
    }

    /// The moves of main and the gate's pushes since `oldest`, from the land record and the trunk's first-parent history.
    fn meter_records(&self, where_: &Path, ledger: &Path, oldest: f64) -> Records {
        let mut moves: Vec<Move> = Vec::new();
        let mut pushes = Vec::new();
        let mut rung_logs = Vec::new();
        let mut trains: Vec<TrainSeen> = Vec::new();
        // pushed head -> (its move's index, the trunk it was pushed over)
        let mut named: HashMap<String, (usize, Option<String>)> = HashMap::new();
        let mut followed = FOLLOWED.lock().unwrap_or_else(|p| p.into_inner());
        // An absent record is no land yet; one that does not read is UNKNOWN, never no lands (readers never collapse).
        let rows = match land_rows(&mut followed, ledger) {
            Ok(rows) => rows,
            Err(e) => {
                return Records { record_fault: Some(format!("{}: {e}", ledger.display())), ..Records::default() };
            }
        };
        for row in rows {
            if let Some(t) = &row.train {
                trains.push(t.clone());
            }
            let Some(at) = row.at.filter(|at| *at >= oldest) else { continue };
            if let Some(log) = &row.rung_log {
                rung_logs.push((at, log.clone()));
            }
            if let Some(gate) = row.push {
                pushes.push(Push { at, rung_s: gate });
            }
            let Some(landed) = &row.landed else { continue };
            match named.get(&landed.pushed) {
                // Two landed rows naming one move (a member and its train) are one move of their lanes together.
                Some((i, _)) => {
                    let m = &mut moves[*i];
                    m.lanes += landed.lanes;
                    m.rung_cpu_s = m.rung_cpu_s.or(landed.cpu);
                }
                None => {
                    named.insert(landed.pushed.clone(), (moves.len(), landed.base.clone()));
                    moves.push(Move { at, lanes: landed.lanes.max(1), rung_cpu_s: landed.cpu });
                }
            }
        }
        drop(followed);
        let trunk_fault = match self.unnamed_moves(where_, &named, oldest) {
            Ok(more) => {
                moves.extend(more);
                None
            }
            Err(why) => Some(why),
        };
        Records { moves, pushes, rung_logs, trains, trunk_fault, ..Records::default() }
    }

    /// The trunk's moves since `oldest` no landed row names (a plain push, a revert): each first-parent commit that is no
    /// landed row's `pushed` and lies in no landed row's `base`..`pushed` range is one move landing one lane, at its
    /// committer time. Read through the repository's long-lived git helpers, from the trunk's remote-tracking ref.
    fn unnamed_moves(&self, where_: &Path, named: &HashMap<String, (usize, Option<String>)>, oldest: f64) -> Result<Vec<Move>, String> {
        let s = self.settings();
        let (remote, branch) = trunk_of(where_)?;
        let repo = self.repo(&checkout_root(where_).unwrap_or_else(|| where_.to_owned()));
        let reference = format!("refs/remotes/{remote}/{branch}");
        let mut at = repo.resolve_commit(&reference)?.ok_or_else(|| format!("{reference} names no commit here"))?;
        let floor = oldest - s.clock_skew as f64;
        let (mut out, mut walked, mut claim_until) = (Vec::new(), 0usize, None::<String>);
        let mut seen = HashSet::new();
        loop {
            if walked >= s.walk_max {
                return Err(format!("the trunk's first-parent walk passed land.git_walk_max ({} commits)", s.walk_max));
            }
            walked += 1;
            if !seen.insert(at.clone()) {
                break;
            }
            let (time_i, first_parent) = {
                let hit = COMMIT_META.lock().unwrap_or_else(|p| p.into_inner()).get(&at).cloned();
                match hit {
                    Some(v) => v,
                    None => {
                        let commit = repo.commit(&at)?;
                        let v = (commit.time, commit.parents.into_iter().next());
                        let mut cache = COMMIT_META.lock().unwrap_or_else(|p| p.into_inner());
                        if cache.len() >= COMMIT_META_MAX && !cache.contains_key(&at) {
                            cache.clear();
                        }
                        cache.insert(at.clone(), v.clone());
                        v
                    }
                }
            };
            let time = time_i as f64;
            if time < floor {
                break;
            }
            if claim_until.as_deref() == Some(at.as_str()) {
                claim_until = None;
            }
            if let Some((_, base)) = named.get(&at) {
                claim_until = base.clone();
            } else if claim_until.is_none() && time >= oldest {
                out.push(Move { at: time, lanes: 1, rung_cpu_s: None });
            }
            match first_parent {
                Some(parent) => at = parent,
                None => break,
            }
        }
        Ok(out)
    }

    fn band_step(&self, state: &mut Map<String, Value>, stage: &str, got: &Map<String, Value>, conf: &MeterSettings, at: f64) -> Option<String> {
        let regressed = got.get("regressed").and_then(Value::as_bool);
        let latches = state.entry("latches").or_insert_with(|| json!({}));
        let latch = latches.as_object_mut().and_then(|l| l.get(stage).cloned());
        match (regressed, latch) {
            (Some(true), None) => {
                let mut latch = Map::new();
                latch.insert("since".into(), json!(at));
                let band: Map<String, Value> =
                    ["base", "limit", "current", "days"].iter().filter_map(|k| got.get(*k).map(|v| ((*k).to_owned(), v.clone()))).collect();
                latch.insert("band".into(), Value::Object(band));
                if !conf.auto_revert_keys.is_empty() {
                    latch.insert("dose_fault".into(), json!("no settings door is bound to the land service; nothing was reverted"));
                }
                let said = self.band_file(state, stage, got, &mut latch, conf, at);
                set_latch(state, stage, latch);
                Some(said)
            }
            (Some(true), Some(Value::Object(mut latch))) if !latch.contains_key("posted") => {
                if let Some(dose) = latch.get("dose").and_then(Value::as_object) {
                    let store = dose.get("store").and_then(Value::as_str).unwrap_or("fleet");
                    let key = dose.get("key").and_then(Value::as_str).unwrap_or("?");
                    let to = dose.get("to").map(|v| v.to_string()).unwrap_or_else(|| "null".into());
                    let since = got.get("current").and_then(Value::as_f64);
                    let prev = latch.get("band").and_then(|b| b.get("current")).and_then(Value::as_f64);
                    let limit = latch.get("band").and_then(|b| b.get("limit")).and_then(Value::as_f64);
                    let label = got.get("label").and_then(Value::as_str).unwrap_or(stage);
                    let unit = unit_of(got);
                    let cure = format!("the timed revert of {store} {key} -> {to}");
                    let what = match since {
                        None => cure,
                        Some(s_val) => format!(
                            "{cure} moved the {label} from {} to {} (band limit {})",
                            value_said(prev, unit),
                            value_said(Some(s_val), unit),
                            value_said(limit, unit)
                        ),
                    };
                    let fc_settings = fleetd_bones::stack_pass::framecard::FrameCardSettings::default();
                    let card = fleetd_bones::stack_pass::framecard::cure_missed(
                        &what,
                        &fc_settings,
                        since.is_some(),
                    );
                    if !card.is_empty() {
                        latch.insert("frame".into(), json!(card));
                    }
                }
                let said = self.band_file(state, stage, got, &mut latch, conf, at);
                set_latch(state, stage, latch);
                Some(said)
            }
            (Some(false), Some(Value::Object(mut latch))) => {
                let Some(tid) = latch.get("task").and_then(Value::as_str).map(str::to_owned) else {
                    drop_latch(state, stage);
                    return Some(format!("{stage}: back inside its band"));
                };
                let rule = format!(
                    "the median {} of its last {} days, +{}%",
                    value_said(got.get("base").and_then(Value::as_f64), unit_of(got)),
                    got.get("days").and_then(Value::as_u64).unwrap_or(0),
                    conf.history_rise_pct
                );
                let evidence = format!(
                    "the land meter reads the {} at {}, back inside its band (limit {}: {rule}); the regression of {} that opened this row has cleared",
                    got.get("label").and_then(Value::as_str).unwrap_or(stage),
                    value_said(got.get("current").and_then(Value::as_f64), unit_of(got)),
                    value_said(got.get("limit").and_then(Value::as_f64), unit_of(got)),
                    value_said(latch.get("band").and_then(|b| b.get("current")).and_then(Value::as_f64), unit_of(got))
                );
                let why = match self.tasks() {
                    None => Some("no task door is bound to this land meter".to_owned()),
                    Some(door) => door.observed(&tid, &evidence, true, None).err(),
                };
                match why {
                    None => {
                        drop_latch(state, stage);
                        Some(format!("{stage}: back inside its band; {tid} observed closed"))
                    }
                    Some(why) => {
                        let first = latch.get("close_fault_since").and_then(Value::as_f64).unwrap_or(at);
                        latch.insert("close_fault_since".into(), json!(first));
                        latch.insert("close_fault".into(), json!(why));
                        if self.tasks().is_some() && at - first < conf.heal_recheck_s {
                            set_latch(state, stage, latch);
                            Some(format!("{stage}: back inside its band; closing {tid} was refused ({why}), retried next pass"))
                        } else {
                            drop_latch(state, stage);
                            Some(format!("{stage}: back inside its band, but {tid} could not be closed ({why}); close it by hand"))
                        }
                    }
                }
            }
            _ => None,
        }
    }

    fn band_file(&self, state: &mut Map<String, Value>, stage: &str, got: &Map<String, Value>, latch: &mut Map<String, Value>, conf: &MeterSettings, at: f64) -> String {
        let since = latch.get("since").and_then(Value::as_f64).unwrap_or(at);
        let mut words = got.clone();
        if let Some(Value::Object(band)) = latch.get("band") {
            words.extend(band.clone());
        }
        let reading = band_words(&words);
        let Some(door) = self.tasks() else {
            latch.insert("file_fault".into(), json!("no task door is bound to this land meter"));
            latch.insert("posted".into(), json!(at));
            return format!("{stage}: {reading}; no task row could be opened (no task door is bound to this land meter)");
        };
        let rows = band_rows(state, stage);
        if !latch.contains_key("filing") {
            if let Some(open) = rows.iter().rev().find(|tid| matches!(door.state(tid).as_deref(), Some("open" | "active"))) {
                let line = format!("a new episode since {}: {reading}; this row stays the stage's one open row", clock_day_hm(since));
                let said = door.observed(open, &line, false, None).err();
                latch.insert("task".into(), json!(open));
                latch.insert("adopted".into(), said.clone().map_or(json!(true), Value::from));
                latch.insert("posted".into(), json!(at));
                return format!("{stage}: {reading}; a new episode on the open {open}{}", said.map(|w| format!(" (its line was refused: {w})")).unwrap_or_default());
            }
        }
        let frame_lines: Vec<String> = latch
            .get("frame")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let filing = latch.entry("filing").or_insert_with(|| {
            let label = got.get("label").and_then(Value::as_str).unwrap_or(stage);
            let unit = unit_of(got);
            let band = latch_band(got);
            let cause = format!("land-meter-band/{stage}/{}", since as i64);
            let mut note_lines = vec![reading.clone()];
            note_lines.extend(frame_lines.iter().cloned());
            json!({
                "cause": cause, "event_id": cause,
                "title": format!("land meter: the {label} regressed over its own {}-day band", conf.history_days),
                "act": format!(
                    "the {label} regressed from its {}-day median {} (limit {}) to {}; find the cause and fix it",
                    band.1,
                    value_said(band.0, unit),
                    value_said(got.get("limit").and_then(Value::as_f64), unit),
                    value_said(got.get("current").and_then(Value::as_f64), unit),
                ),
                "note": note_lines.join("\n"),
                "priority": conf.fix_priority, "project": conf.fix_project, "owner": conf.seat,
                "due": format!("{}h", conf.fix_due_h),
            })
        });
        let word = |k: &str| filing.get(k).and_then(Value::as_str).unwrap_or("").replace('\0', "");
        let filing = Filing {
            cause: word("cause"),
            event_id: Some(word("event_id")).filter(|e| !e.is_empty()).unwrap_or_else(|| word("cause")),
            title: word("title"),
            act: word("act"),
            note: word("note"),
            priority: word("priority"),
            project: word("project"),
            owner: word("owner"),
            due: word("due"),
        };
        match door.report(&filing) {
            Ok(tid) => {
                latch.insert("task".into(), json!(tid));
                latch.insert("posted".into(), json!(at));
                let mut kept = rows;
                if !kept.contains(&tid) {
                    kept.push(tid.clone());
                }
                let from = kept.len().saturating_sub(conf.band_rows_kept);
                let map = state.entry("band_rows").or_insert_with(|| json!({}));
                if let Some(m) = map.as_object_mut() {
                    m.insert(stage.into(), json!(kept[from..]));
                }
                format!("{stage}: {reading}; opened {tid}")
            }
            Err(why) => {
                let first = latch.get("file_fault_since").and_then(Value::as_f64).unwrap_or(at);
                latch.insert("file_fault_since".into(), json!(first));
                latch.insert("file_fault".into(), json!(why));
                if at - first >= conf.heal_recheck_s {
                    latch.insert("posted".into(), json!(at));
                    format!("{stage}: {reading}; no task row could be opened ({why})")
                } else {
                    format!("{stage}: {reading}; the filing was refused ({why}), retried next pass")
                }
            }
        }
    }
}

fn unit_of(got: &Map<String, Value>) -> &str {
    got.get("unit").and_then(Value::as_str).unwrap_or("")
}

/// (median, days) of a band reading.
fn latch_band(got: &Map<String, Value>) -> (Option<f64>, u64) {
    (got.get("base").and_then(Value::as_f64), got.get("days").and_then(Value::as_u64).unwrap_or(0))
}

fn set_latch(state: &mut Map<String, Value>, stage: &str, latch: Map<String, Value>) {
    if let Some(l) = state.entry("latches").or_insert_with(|| json!({})).as_object_mut() {
        l.insert(stage.into(), Value::Object(latch));
    }
}

fn drop_latch(state: &mut Map<String, Value>, stage: &str) {
    if let Some(l) = state.get_mut("latches").and_then(Value::as_object_mut) {
        l.remove(stage);
    }
}

/// The rows this meter filed for `stage`, oldest first.
fn band_rows(state: &Map<String, Value>, stage: &str) -> Vec<String> {
    state
        .get("band_rows")
        .and_then(|r| r.get(stage))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn cache_state(path: &Path, key: StatKey, state: Map<String, Value>) {
    let mut cache = STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if !cache.contains_key(path) {
        while cache.len() >= FOLLOWED_MAX {
            let Some(first) = cache.keys().next().cloned() else { break };
            cache.remove(&first);
        }
    }
    cache.insert(path.to_path_buf(), (key, state));
}

/// The meter's own state, or a fresh one and why the kept one did not read (a state that does not read
/// is started over, never the pass's failure). A latch of a version this meter does not know is dropped with it.
/// Cached in memory by `(path, StatKey)` so unchanged passes read 0 bytes from disk.
fn load_state(path: &Path) -> (Map<String, Value>, Option<String>) {
    let fresh = || {
        let mut m = Map::new();
        m.insert("v".into(), json!(STATE_VERSION));
        m.insert("band_rows".into(), json!({}));
        m.insert("latches".into(), json!({}));
        m
    };
    let key = match super::stat_no_follow(path) {
        Ok(Some(k)) => k,
        Ok(None) => {
            STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
            return (fresh(), None);
        }
        Err(e) => {
            STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
            return (fresh(), Some(format!("{}: {e}", path.display())));
        }
    };
    if let Some((cached_key, cached)) = STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).get(path) {
        if *cached_key == key {
            return (cached.clone(), None);
        }
    }
    match fleetd_infra::fs::read_regular(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
            (fresh(), None)
        }
        Err(e) => {
            STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
            (fresh(), Some(format!("{}: {e}", path.display())))
        }
        Ok(raw) => match serde_json::from_slice::<Value>(&raw) {
            Ok(Value::Object(mut m)) if fleetd_infra::json::py_eq_int(m.get("v"), STATE_VERSION) => {
                m.entry("band_rows").or_insert_with(|| json!({}));
                m.entry("latches").or_insert_with(|| json!({}));
                m.retain(|k, _| matches!(k.as_str(), "v" | "band_rows" | "latches" | CITES_KEY | LAG_KEY | "trunk_obs_daily"));
                match super::stat_no_follow(path) {
                    Ok(Some(after)) if after == key => cache_state(path, key, m.clone()),
                    _ => {
                        STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
                    }
                }
                (m, None)
            }
            _ => {
                STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
                (fresh(), Some(format!("{} does not read as a version {STATE_VERSION} land meter state; started over", path.display())))
            }
        },
    }
}

fn publish(dir: &Path, report: &Map<String, Value>, at: f64) -> Result<(), String> {
    let path = dir.join(REPORT_NAME);
    let doc = json!({"v": STATE_VERSION, "at": at, "report": report});
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    fleetd_infra::fs::replace_atomic(&path, fleetd_infra::pyjson::dumps_value(&doc, None, true).as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{}: {e}", path.display()))
}

pub fn published(dir: &Path) -> Result<Option<Map<String, Value>>, String> {
    let path = dir.join(REPORT_NAME);
    let bytes = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(doc)) if fleetd_infra::json::py_eq_int(doc.get("v"), STATE_VERSION) && doc.get("report").is_some_and(Value::is_object) => Ok(Some(doc)),
        _ => Err(format!("{} does not read as a version {STATE_VERSION} land meter report", path.display())),
    }
}

fn lane_shares(moves: &[&Move]) -> Vec<f64> {
    moves
        .iter()
        .filter_map(|m| m.rung_cpu_s.map(|c| (c, m.lanes.max(1))))
        .flat_map(|(c, n)| std::iter::repeat_n(c / n as f64, n))
        .collect()
}

fn expand(raw: &str, global: &Path) -> PathBuf {
    let fleet = global.parent().unwrap_or(global);
    let text = raw.replace("{global}", &global.to_string_lossy()).replace("{fleet}", &fleet.to_string_lossy());
    match (text.strip_prefix('~'), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => PathBuf::from(format!("{}{rest}", home.to_string_lossy())),
        _ => PathBuf::from(text),
    }
}

#[derive(Clone, Debug)]
struct PushedRow {
    at: f64,
    tip: String,
    base: String,
    main: String,
    /// The gate jobs its ticket clock names (scripts/land: preflight_job, pregate_job, train_job); none before that clock.
    jobs: Vec<String>,
    /// The seat that queued it, when the row names one.
    seat: Option<String>,
}

fn pushed_row(row: &Value, at: f64, tip: &str) -> Option<PushedRow> {
    let oid = |k: &str| row.get(k).and_then(Value::as_str).filter(|s| is_oid(s)).map(str::to_owned);
    let jobs = ["preflight_job", "pregate_job", "train_job"]
        .iter()
        .filter_map(|k| row.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned))
        .collect();
    let seat = row.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let main = crate::watch::lands::driver_main(row.as_object()?).filter(|s| is_oid(s))?;
    Some(PushedRow { at, tip: tip.to_owned(), base: oid("base")?, main: main.to_owned(), jobs, seat })
}

fn driver_pushed_rows(runs: &Path, oldest: f64) -> Result<(Vec<PushedRow>, StatKey), String> {
    with_driver(runs, |driver, key| (driver.pushed(oldest), key))
}

fn with_driver<T>(runs: &Path, read: impl FnOnce(&reviews::Driver, StatKey) -> T) -> Result<T, String> {
    let now = match fleetd_infra::tail::stat_key(runs) {
        Ok(Some(k)) => k,
        Ok(None) => {
            FOLLOWED_CURRENT_RUNS.lock().unwrap_or_else(|p| p.into_inner()).remove(runs);
            return Err(format!("{} does not exist: no land driver run has written it", runs.display()));
        }
        Err(e) => return Err(format!("{}: {e}", runs.display())),
    };
    let mut followed = FOLLOWED_CURRENT_RUNS.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((tail, all, key)) = followed.get(runs) {
        if *key == now && tail.at() == now.size {
            return Ok(read(all, now));
        }
    }
    if !followed.contains_key(runs) {
        while followed.len() >= FOLLOWED_MAX {
            let Some(first) = followed.keys().next().cloned() else { break };
            followed.remove(&first);
        }
    }
    reset_if_rewritten_in_place(&mut followed, runs, now);
    let (tail, all, key) = followed
        .entry(runs.to_path_buf())
        .or_insert_with(|| (Tail::new(runs), reviews::Driver::default(), now));
    *key = now;
    loop {
        let delta = match tail.read(FOLLOW_CHUNK) {
            Ok(d) => d,
            Err(e) => {
                followed.remove(runs);
                return Err(format!("{}: {e}", runs.display()));
            }
        };
        if delta.reset {
            *all = reviews::Driver::default();
        }
        if delta.bytes.is_empty() {
            break;
        }
        for line in String::from_utf8_lossy(&delta.bytes).lines() {
            all.append(line);
        }
    }
    Ok(read(all, now))
}

pub fn trunk_lands(repo: &Path, fleet_home: &Path, fab_home: &Path, since: f64) -> Result<Vec<Value>, String> {
    let root = project_root(repo);
    let ledger = super::state_dir_path(fab_home, fleet_home, &root).join(LEDGER);
    let mut lands: HashMap<String, (f64, Option<String>)> = HashMap::new();
    let driver = crate::watch::lands::current_runs_path(&ledger, &root, fleet_home, fab_home);
    if let Some(runs) = &driver {
        for row in driver_pushed_rows(runs, since)?.0 {
            let land = lands.entry(row.main).or_insert((row.at, None));
            land.0 = land.0.min(row.at);
            land.1 = land.1.take().or(row.seat);
        }
    }
    let unread = |e: std::io::Error| format!("{}: {e}", ledger.display());
    if driver.is_none() && fleetd_infra::tail::stat_key(&ledger).map_err(unread)?.is_none() {
        return Err(format!("{} does not exist: no land has written it", ledger.display()));
    }
    let mut followed = FOLLOWED.lock().unwrap_or_else(|p| p.into_inner());
    for row in land_rows(&mut followed, &ledger).map_err(unread)? {
        if let (Some(at), Some(landed)) = (row.at.filter(|at| *at >= since), &row.landed) {
            let land = lands.entry(landed.pushed.clone()).or_insert((at, None));
            land.0 = land.0.min(at);
        }
    }
    drop(followed);
    let mut out: Vec<(String, (f64, Option<String>))> = lands.into_iter().collect();
    out.sort_by(|a, b| b.1 .0.total_cmp(&a.1 .0).then_with(|| a.0.cmp(&b.0)));
    Ok(out.into_iter().map(|(sha, (ts, by))| json!({"sha": sha, "ts": ts, "by": by})).collect())
}

/// The trunk a pass resolved once: (remote, branch, head oid).
type TrunkHead<'a> = Option<(&'a str, &'a str, &'a str)>;

/// NODE_WAIT's samples: each pushed row that names its gate jobs, the seconds those jobs waited for a node (created to
/// started, as fabd keeps them), summed. A row whose named jobs carry no such clock is no sample; no sample says why.
fn node_wait_samples(rows: &[PushedRow], jobs: &[ProofJob]) -> (Vec<(f64, f64)>, Option<String>) {
    let clock: HashMap<&str, (f64, f64)> = jobs.iter().filter_map(|j| Some((j.job_id.as_str(), (j.created?, j.started?)))).collect();
    let (mut out, mut named) = (Vec::new(), 0usize);
    for r in rows.iter().filter(|r| !r.jobs.is_empty()) {
        named += 1;
        let waits: Vec<f64> = r.jobs.iter().filter_map(|j| clock.get(j.as_str())).map(|(c, s)| (s - c).max(0.0)).collect();
        if !waits.is_empty() {
            out.push((r.at, waits.iter().sum()));
        }
    }
    let why = match (rows.len(), named, out.len()) {
        (_, _, n) if n > 0 => None,
        (0, _, _) => Some("the land driver record holds no pushed row in the retained window".to_owned()),
        (n, 0, _) => Some(format!(
            "none of its {n} pushed row(s) names a gate job (preflight_job, pregate_job, train_job): rows written before scripts/land kept its ticket clock"
        )),
        (_, k, _) => Some(format!("fabd's job record holds no created and started clock for the gate jobs {k} pushed row(s) name")),
    };
    (out, why)
}

/// The trunk's history over `floor..head` as one topo-order `git log --format='%H %at %P'` reads it, kept so the next pass
/// extends it: each commit's author time and parents, the first-parent chain of moves of main (oldest first), each move's
/// place on it, and each commit's arrival (the first move that reaches it). A commit arrived with the first move of main
/// that reaches it, so the graph a pass extends is the graph a cold read of the same window builds.
#[derive(Clone, Debug, Default)]
struct TrunkGraph {
    floor: String,
    head: String,
    index: HashMap<String, usize>,
    nodes: Vec<(i64, Vec<String>)>,
    chain: Vec<usize>,
    position: HashMap<usize, usize>,
    arrival: Vec<usize>,
}

const UNSEEN: usize = usize::MAX;

/// The trunk graphs kept by checkout, each with the store it was last kept at, and the cap the last store applied.
#[derive(Debug)]
struct TrunkGraphs {
    kept: BTreeMap<PathBuf, (u64, TrunkGraph)>,
    stores: u64,
    cap: usize,
}

impl TrunkGraphs {
    const fn new() -> TrunkGraphs {
        TrunkGraphs { kept: BTreeMap::new(), stores: 0, cap: TRUNK_GRAPHS_KEPT }
    }

    /// Take `dir`'s graph out, so its pass runs git without the lock and no other pass reads the graph it is extending.
    fn take(&mut self, dir: &Path) -> Option<TrunkGraph> {
        self.kept.remove(dir).map(|(_, g)| g)
    }

    /// Keep `graph` as `dir`'s, unless another pass kept one meanwhile that holds this graph's head (read to it or past it),
    /// which stays; past `cap` checkouts the least recently kept graph goes, never every one. -> the graphs it let go, for
    /// the caller to drop once the lock is released.
    fn keep(&mut self, dir: PathBuf, graph: TrunkGraph, cap: usize) -> Vec<TrunkGraph> {
        self.stores += 1;
        self.cap = cap;
        let stamp = self.stores;
        if let Some((at, there)) = self.kept.get_mut(&dir) {
            if there.index.contains_key(&graph.head) {
                *at = stamp;
                return vec![graph];
            }
        }
        let mut gone: Vec<TrunkGraph> = self.kept.remove(&dir).map(|(_, g)| g).into_iter().collect();
        while self.kept.len() >= self.cap {
            let Some(oldest) = self.kept.iter().min_by_key(|(_, (at, _))| *at).map(|(d, _)| d.clone()) else { break };
            gone.extend(self.kept.remove(&oldest).map(|(_, g)| g));
        }
        self.kept.insert(dir, (stamp, graph));
        gone
    }
}
/// How long one trunk log may run: a cold read of the whole window (about 10,000 commits on a busy trunk) takes well under
/// a second, so a log still running at this bound is a stuck git, and the stage reads UNKNOWN naming it.
const TRUNK_LOG_WAIT: Duration = Duration::from_secs(60);

impl TrunkGraph {
    /// A cold read of `floor..reference`, whose head `head` names when the log holds no commit.
    fn read(dir: &Path, floor: &str, reference: &str, head: &str) -> Result<TrunkGraph, String> {
        let range = format!("{floor}..{reference}");
        let ran = git::run(dir, &["log", "--topo-order", "--format=%H %at %P", &range], TRUNK_LOG_WAIT, &[]);
        if !ran.ok() {
            return Err(format!("git log {range}: {}", ran.said(300)));
        }
        let mut g = TrunkGraph { floor: floor.to_owned(), head: head.to_owned(), ..TrunkGraph::default() };
        if let (Some(tip), Some(oid)) = g.take(&ran.out) {
            g.head = oid;
            let moves = g.first_parents(tip, 0);
            g.arrive(moves);
        }
        Ok(g)
    }

    /// Extend by the log of the commits a new head brought (`<trunk> ^<head> ^<floor>`): -> false, the graph unusable, when
    /// the log is empty or the new head's first-parent chain does not come down onto the last head.
    fn extend(&mut self, log: &str) -> bool {
        let old = self.nodes.len();
        let Some(&last) = self.index.get(&self.head) else { return false };
        let (Some(tip), Some(oid)) = self.take(log) else { return false };
        let moves = self.first_parents(tip, old);
        let below = moves.first().and_then(|&m| self.nodes[m].1.first()).and_then(|p| self.index.get(p)).copied();
        if below != Some(last) {
            return false;
        }
        self.head = oid;
        self.arrive(moves);
        true
    }

    /// One log's commits, each once: -> the first one's index and oid (a one-tip topo-order log's first line is its tip).
    fn take(&mut self, log: &str) -> (Option<usize>, Option<String>) {
        let (mut tip, mut tip_oid) = (None, None);
        for line in log.lines() {
            let mut words = line.split(' ');
            let (Some(oid), Some(Ok(t))) = (words.next(), words.next().map(str::parse::<i64>)) else { continue };
            if is_oid(oid) && !self.index.contains_key(oid) {
                if tip.is_none() {
                    (tip, tip_oid) = (Some(self.nodes.len()), Some(oid.to_owned()));
                }
                self.index.insert(oid.to_owned(), self.nodes.len());
                self.nodes.push((t, words.filter(|p| is_oid(p)).map(str::to_owned).collect()));
                self.arrival.push(UNSEEN);
            }
        }
        (tip, tip_oid)
    }

    /// The first-parent chain down from `tip` over commits at index `from` or later, oldest first.
    fn first_parents(&self, tip: usize, from: usize) -> Vec<usize> {
        let mut moves = Vec::new();
        let mut step = Some(tip);
        while let Some(i) = step.filter(|&i| i >= from) {
            moves.push(i);
            step = self.nodes[i].1.first().and_then(|p| self.index.get(p)).copied();
        }
        moves.reverse();
        moves
    }

    /// Append `moves` (oldest first) to the chain, each commit arriving with the first of them that reaches it.
    fn arrive(&mut self, moves: Vec<usize>) {
        for m in moves {
            let k = self.chain.len();
            self.position.insert(m, k);
            self.chain.push(m);
            let mut stack = vec![m];
            while let Some(n) = stack.pop() {
                if self.arrival[n] != UNSEEN {
                    continue;
                }
                self.arrival[n] = k;
                stack.extend(self.nodes[n].1.iter().filter_map(|p| self.index.get(p).copied()).filter(|&j| self.arrival[j] == UNSEEN));
            }
        }
    }

    fn on_main(&self, oid: &str) -> Option<usize> {
        self.index.get(oid).and_then(|i| self.position.get(i)).copied()
    }

    fn covers_floor(&self, floor: &str) -> bool {
        floor == self.floor || self.on_main(floor).is_some()
    }

    fn should_compact(&self, floor: &str) -> bool {
        let Some(fk) = self.on_main(floor) else { return false };
        (fk.saturating_mul(2) >= self.chain.len() && self.nodes.len() > 2_048)
            || self.nodes.len() > TRUNK_GRAPH_NODES_MAX / 2
    }

    /// Drop commits already reachable from `floor` (an existing first-parent move on `self.chain`)
    /// in memory with zero git calls so a sliding window stays bounded at ~1x window size.
    fn rebase_floor(&mut self, floor: &str) -> bool {
        let Some(fk) = self.on_main(floor) else { return false };
        let shift = fk + 1;
        let old_len = self.nodes.len();
        let mut oids: Vec<Option<String>> = vec![None; old_len];
        for (oid, &idx) in &self.index {
            if idx < old_len {
                oids[idx] = Some(oid.clone());
            }
        }
        let mut remap: Vec<usize> = vec![UNSEEN; old_len];
        let mut new_index = HashMap::new();
        let mut new_nodes = Vec::new();
        let mut new_arrival = Vec::new();
        for (old_idx, arr) in self.arrival.iter().copied().enumerate() {
            if arr == UNSEEN || arr <= fk {
                continue;
            }
            let Some(oid) = oids[old_idx].take() else { continue };
            let new_idx = new_nodes.len();
            remap[old_idx] = new_idx;
            new_index.insert(oid, new_idx);
            new_nodes.push(self.nodes[old_idx].clone());
            new_arrival.push(arr - shift);
        }
        let mut new_chain = Vec::with_capacity(self.chain.len().saturating_sub(shift));
        let mut new_position = HashMap::with_capacity(self.chain.len().saturating_sub(shift));
        for &old_m in &self.chain[shift..] {
            let new_m = remap[old_m];
            if new_m == UNSEEN {
                return false;
            }
            new_position.insert(new_m, new_chain.len());
            new_chain.push(new_m);
        }
        self.floor = floor.to_owned();
        self.index = new_index;
        self.nodes = new_nodes;
        self.chain = new_chain;
        self.position = new_position;
        self.arrival = new_arrival;
        true
    }

    /// A pushed row's first authored time: the oldest author time among the commits its tip reaches that arrived after its
    /// `base` and by its `main` (main merged into the lane arrived earlier and is not its own); None while the trunk holds
    /// no such move.
    #[cfg(test)]
    fn first_at(&self, row: &PushedRow) -> Option<f64> {
        self.first_at_from(row, &self.floor)
    }

    /// Like `first_at`, evaluated as if the graph's floor were `floor` (either `self.floor` or a
    /// newer first-parent move already on `self.chain`), giving exact parity with a cold read of `floor..head`.
    fn first_at_from(&self, row: &PushedRow, floor: &str) -> Option<f64> {
        let floor_k: i64 = if floor == self.floor { -1 } else { self.on_main(floor)? as i64 };
        // The floor sits before the first move the window holds.
        let base = if row.base == floor {
            Some(floor_k)
        } else {
            self.on_main(&row.base).map(|k| k as i64).filter(|&k| k > floor_k)
        };
        let main = self.on_main(&row.main).filter(|&k| k as i64 > floor_k);
        let (Some(base), Some(main), Some(&tip)) = (base, main, self.index.get(row.tip.as_str())) else { return None };
        let (mut first_at, mut seen, mut stack) = (None::<i64>, HashSet::new(), vec![tip]);
        while let Some(n) = stack.pop() {
            let k = self.arrival[n];
            if !seen.insert(n) || k == UNSEEN || k as i64 <= base || k > main {
                continue;
            }
            first_at = Some(first_at.map_or(self.nodes[n].0, |f| f.min(self.nodes[n].0)));
            stack.extend(self.nodes[n].1.iter().filter_map(|p| self.index.get(p).copied()));
        }
        first_at.map(|t| t as f64)
    }
}

fn commit_to_main(
    where_: &Path,
    runs: &Path,
    oldest: f64,
    resolved_head: Option<(&str, &str, &str)>,
    trunk_graphs_kept: usize,
    git_probe: Duration,
) -> Result<(Vec<(f64, f64)>, usize), String> {
    let (rows, runs_key) = driver_pushed_rows(runs, oldest)?;
    let Some(first) = rows.iter().min_by(|a, b| a.at.total_cmp(&b.at)) else { return Ok((Vec::new(), 0)) };
    let dir = checkout_root(where_).unwrap_or_else(|| where_.to_owned());
    let (reference, head_oid, head_ok) = match resolved_head {
        Some((r, b, h)) if is_oid(h) => (format!("refs/remotes/{r}/{b}"), h.to_owned(), true),
        _ => {
            let (remote, branch) = trunk_of(where_)?;
            let reference = format!("refs/remotes/{remote}/{branch}");
            let head_ran = git::run(&dir, &["rev-parse", "--verify", "-q", &reference], git_probe, &[]);
            let head_oid = git::py_strip(&head_ran.out).to_owned();
            let ok = head_ran.ok() && is_oid(&head_oid);
            (reference, head_oid, ok)
        }
    };
    let cache_key = head_ok.then(|| {
        (
            dir.clone(),
            head_oid.clone(),
            runs.to_path_buf(),
            (runs_key.dev, runs_key.ino, runs_key.size, runs_key.mtime_ns, runs_key.ctime_ns),
            rows.len(),
        )
    });
    if let Some(ref ck) = cache_key {
        if let Some(hit) = COMMIT_TO_MAIN_CACHE.lock().unwrap_or_else(|p| p.into_inner()).get(ck).cloned() {
            return Ok(hit);
        }
    }

    // What a pushed row reads is fixed once read (`COMMIT_TO_MAIN_ROWS`, by `(base, main, tip)`); a row whose move the trunk
    // does not hold reads nothing and is asked again next pass, against the trunk history the checkout's last pass kept
    // (`TRUNK_GRAPHS`, taken out so git runs with the lock released). At the same head that history is complete, so no `git log` runs: the driver's record also changes for
    // queued and refused rows, and for pushed rows the measured clone has not fetched yet. After main moved along its first
    // parents, only the commits the new head brought are read; a floor that moved, a rewound head or one whose first-parent
    // chain misses the last head reads the window whole, as a cold pass does.
    let row_key = |row: &PushedRow| (row.base.clone(), row.main.clone(), row.tip.clone());
    let mut firsts: Vec<Option<f64>> = vec![None; rows.len()];
    let mut uncached_rows = Vec::new();
    {
        let row_cache = COMMIT_TO_MAIN_ROWS.lock().unwrap_or_else(|p| p.into_inner());
        for (idx, row) in rows.iter().enumerate() {
            match row_cache.get(&row_key(row)) {
                Some(&hit) => firsts[idx] = hit,
                None => uncached_rows.push((idx, row)),
            }
        }
    }
    if !uncached_rows.is_empty() {
        let kept = TRUNK_GRAPHS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take(&dir)
            .filter(|g| head_ok && g.covers_floor(&first.base));
        let mut graph = match kept {
            Some(g) if g.head == head_oid => g,
            Some(mut g) => {
                let (past, floor) = (format!("^{}", g.head), format!("^{}", g.floor));
                let ran = git::run(&dir, &["log", "--topo-order", "--format=%H %at %P", &reference, &past, &floor], TRUNK_LOG_WAIT, &[]);
                if ran.ok() && g.extend(&ran.out) && g.head == head_oid {
                    g
                } else {
                    TrunkGraph::read(&dir, &first.base, &reference, &head_oid)?
                }
            }
            None => TrunkGraph::read(&dir, &first.base, &reference, &head_oid)?,
        };
        let mut row_cache = COMMIT_TO_MAIN_ROWS.lock().unwrap_or_else(|p| p.into_inner());
        for (idx, row) in &uncached_rows {
            let first_at = graph.first_at_from(row, &first.base);
            firsts[*idx] = first_at;
            if first_at.is_some() {
                if row_cache.len() >= COMMIT_TO_MAIN_ROWS_MAX {
                    row_cache.clear();
                }
                row_cache.insert(row_key(row), first_at);
            }
        }
        drop(row_cache);
        if head_ok && graph.should_compact(&first.base) {
            let _ = graph.rebase_floor(&first.base);
        }
        if head_ok && graph.nodes.len() <= TRUNK_GRAPH_NODES_MAX {
            let gone = TRUNK_GRAPHS.lock().unwrap_or_else(|p| p.into_inner()).keep(dir.clone(), graph, trunk_graphs_kept);
            drop(gone);
        }
    }
    let (mut samples, mut unread) = (Vec::new(), 0usize);
    for (row, first_at) in rows.iter().zip(firsts) {
        match first_at {
            Some(t) => samples.push((row.at, ((row.at - t) / 60.0).max(0.0))),
            None => unread += 1,
        }
    }
    if let Some(ck) = cache_key {
        let mut cache = COMMIT_TO_MAIN_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if cache.len() >= COMMIT_TO_MAIN_CACHE_MAX && !cache.contains_key(&ck) {
            cache.clear();
        }
        cache.insert(ck, (samples.clone(), unread));
    }
    Ok((samples, unread))
}

fn read_follow_lag(follow: &Path) -> Result<(f64, f64), String> {
    let key = match super::stat_no_follow(follow) {
        Ok(Some(k)) => k,
        Ok(None) => {
            FOLLOW_STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(follow);
            return Err(format!("{} does not exist: the release follower has kept no reading", follow.display()));
        }
        Err(e) => {
            FOLLOW_STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(follow);
            return Err(format!("{}: {e}", follow.display()));
        }
    };
    if let Some((cached_key, cached)) = FOLLOW_STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).get(follow) {
        if *cached_key == key {
            return cached.clone();
        }
    }
    let raw = match fleetd_infra::fs::read_regular(follow) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            FOLLOW_STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(follow);
            return Err(format!("{} does not exist: the release follower has kept no reading", follow.display()));
        }
        Err(e) => {
            FOLLOW_STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(follow);
            return Err(format!("{}: {e}", follow.display()));
        }
    };
    let parsed = match serde_json::from_slice::<Value>(&raw) {
        Ok(doc) => match doc.get("lag") {
            None => Err(format!("{} holds no release-lag reading (lag)", follow.display())),
            Some(lag) if lag.get("state").and_then(Value::as_str) == Some("UNKNOWN") => Err(format!(
                "the release follower's last reading ({}) is UNKNOWN: {}",
                follow.display(),
                lag.get("why").and_then(Value::as_str).unwrap_or("")
            )),
            Some(lag) => match (lag.get("at").and_then(Value::as_f64), lag.get("age_s").and_then(Value::as_f64)) {
                (Some(at), Some(age)) if at.is_finite() && age.is_finite() && age >= 0.0 => Ok((at, age)),
                _ => Err(format!("the release follower's last reading ({}) carries no at and age_s", follow.display())),
            },
        },
        Err(_) => Err(format!("{} holds no release-lag reading (lag)", follow.display())),
    };
    match super::stat_no_follow(follow) {
        Ok(Some(after)) if after == key => {
            let mut cache = FOLLOW_STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner());
            if !cache.contains_key(follow) {
                while cache.len() >= FOLLOWED_MAX {
                    let Some(first) = cache.keys().next().cloned() else { break };
                    cache.remove(&first);
                }
            }
            cache.insert(follow.to_path_buf(), (key, parsed.clone()));
        }
        _ => {
            FOLLOW_STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(follow);
        }
    }
    parsed
}

/// RELEASE_LAG's sample this pass: the release follower's last reading (`follow`'s `lag`: `age_s`, how long the oldest
/// main commit the live release does not hold has waited, at its `at`), kept in `state` once per reading, the ring cut
/// to `keep`. -> why no sample was taken.
fn sample_release_lag(state: &mut Map<String, Value>, follow: &Path, keep: f64) -> Option<String> {
    let mut ring: Vec<Value> = state.get(LAG_KEY).and_then(Value::as_array).cloned().unwrap_or_default();
    ring.retain(|s| s.get(0).and_then(Value::as_f64).is_some_and(|at| at >= keep) && s.get(1).and_then(Value::as_f64).is_some());
    let fault = match read_follow_lag(follow) {
        Ok((at, age)) => {
            if at >= keep && !ring.iter().any(|s| s.get(0).and_then(Value::as_f64) == Some(at)) {
                ring.push(json!([at, age / SECS_PER_MIN]));
            }
            None
        }
        Err(why) => Some(why),
    };
    if ring.is_empty() {
        state.remove(LAG_KEY);
    } else {
        state.insert(LAG_KEY.into(), Value::Array(ring));
    }
    fault
}

/// The release-lag samples the meter's state keeps: (at, minutes).
fn lag_ring(state: &Map<String, Value>) -> Vec<(f64, f64)> {
    state
        .get(LAG_KEY)
        .and_then(Value::as_array)
        .map(|ring| ring.iter().filter_map(|s| Some((s.get(0)?.as_f64()?, s.get(1)?.as_f64()?))).collect())
        .unwrap_or_default()
}

fn stage_reading(records: &Records, stage: &str, start: f64, end: f64, min: usize) -> (Option<f64>, usize) {
    let within = |xs: &[(f64, f64)]| -> Vec<f64> { xs.iter().filter(|(at, _)| start <= *at && *at < end).map(|(_, v)| *v).collect() };
    match stage {
        LAND_P50 => {
            let xs = within(&records.commit_to_main);
            return (if xs.len() >= min { median(&xs) } else { None }, xs.len());
        }
        NODE_WAIT => {
            let xs = within(&records.node_wait);
            return (if xs.len() >= min { median(&xs) } else { None }, xs.len());
        }
        RELEASE_LAG => {
            let xs = within(&records.lag);
            return (if !xs.is_empty() && xs.len() >= min { Some(xs.iter().sum::<f64>() / xs.len() as f64) } else { None }, xs.len());
        }
        _ => {}
    }
    if records.record_fault.is_some() {
        return (None, 0); // an unread land record is no reading of any stage
    }
    let moves: Vec<&Move> = records.moves.iter().filter(|m| start <= m.at && m.at < end).collect();
    match stage {
        RUNG_CPU => {
            let xs = lane_shares(&moves);
            (if xs.len() >= min { median(&xs) } else { None }, xs.len())
        }
        RUNG_MIN => {
            if records.trunk_fault.is_some() {
                return (None, 0); // an unread trunk is no count of lands, so the per-land figure is UNKNOWN
            }
            let landed: usize = moves.iter().map(|m| m.lanes.max(1)).sum();
            let rung_s: f64 = records.pushes.iter().filter(|p| start <= p.at && p.at < end).map(|p| p.rung_s).sum();
            let per = (landed > 0).then(|| rung_s / 60.0 / landed as f64);
            (per.filter(|_| landed >= min), landed)
        }
        _ => (None, 0),
    }
}

/// One window's figures over [start, end).
fn window(records: &Records, start: f64, end: f64) -> Map<String, Value> {
    let moves: Vec<&Move> = records.moves.iter().filter(|m| start <= m.at && m.at < end).collect();
    let landed: usize = moves.iter().map(|m| m.lanes.max(1)).sum();
    let rung_s: f64 = records.pushes.iter().filter(|p| start <= p.at && p.at < end).map(|p| p.rung_s).sum();
    let shares = lane_shares(&moves);
    let mut w = Map::new();
    // An unread record counts nothing: its counts read UNKNOWN (null), never 0.
    let read = records.record_fault.is_none();
    w.insert("lands".into(), json!(read.then_some(moves.len())));
    w.insert("landed_lanes".into(), json!(read.then_some(landed)));
    w.insert("pushes".into(), json!(read.then(|| records.pushes.iter().filter(|p| start <= p.at && p.at < end).count())));
    w.insert("rung_min".into(), json!(read.then(|| round(rung_s / 60.0, 3))));
    let (per, _) = stage_reading(records, RUNG_MIN, start, end, 1);
    w.insert("rung_min_per_land".into(), json!(per));
    w.insert("rung_cpu_s".into(), json!({"p50": median(&shares), "p90": pct(&shares, 0.9), "known": shares.len()}));
    let mut why = Map::new();
    if let Some(fault) = &records.record_fault {
        why.insert("record".into(), json!(fault));
    }
    if let Some(fault) = &records.trunk_fault {
        why.insert("lands".into(), json!(fault));
    } else if per.is_none() {
        why.insert("rung".into(), json!("no move of main in the window"));
    }
    if shares.is_empty() {
        why.insert("rung_cpu".into(), json!("no landed run in the window carries its gate's rung_cpu_s"));
    }
    w.insert("why".into(), Value::Object(why));
    w
}

fn band(records: &Records, conf: &MeterSettings, at: f64) -> BTreeMap<String, Map<String, Value>> {
    let today = day_of(at);
    let first = (day_of(at - conf.retain_days as f64 * DAY) + 1).max(today - conf.history_days);
    let mut out = BTreeMap::new();
    for (stage, label, unit, unread) in STAGES {
        let mut got = Map::new();
        got.insert("label".into(), json!(label));
        got.insert("unit".into(), json!(unit));
        for k in ["base", "limit", "current", "regressed", "why"] {
            got.insert(k.into(), Value::Null);
        }
        got.insert("days".into(), json!(0));
        got.insert("samples".into(), json!(0));
        got.insert("reads".into(), json!(records.reads.get(stage)));
        if let Some(record) = unread {
            got.insert("why".into(), json!(format!("UNKNOWN: this stage reads {record}")));
            out.insert(stage.to_owned(), got);
            continue;
        }
        let past: Vec<f64> = (first..today)
            .filter_map(|d| stage_reading(records, stage, d as f64 * DAY, (d + 1) as f64 * DAY, conf.history_min_samples).0)
            .collect();
        let (current, samples) = stage_reading(records, stage, at - DAY, at, conf.history_min_samples);
        got.insert("days".into(), json!(past.len()));
        got.insert("current".into(), json!(current));
        got.insert("samples".into(), json!(samples));
        // Why the stage has no current reading, when its record did not read (each stage's own record).
        let fault = match stage {
            LAND_P50 => records.commit_fault.as_ref().map(|f| format!("the land driver record did not read: {f}")),
            NODE_WAIT => records.node_wait_fault.as_ref().map(|f| format!("no node wait read: {f}")),
            RELEASE_LAG => records.lag_fault.as_ref().map(|f| format!("this pass took no release-lag sample: {f}")),
            _ => match (&records.record_fault, &records.trunk_fault) {
                (Some(f), _) => Some(format!("the land record did not read: {f}")),
                (None, Some(f)) if stage == RUNG_MIN => Some(format!("the trunk did not read: {f}")),
                _ => None,
            },
        };
        let why = if let Some(fault) = fault.filter(|_| current.is_none()) {
            Some(fault)
        } else if past.len() < conf.history_min_days {
            Some(format!("{} day(s) of history, land.meter.history_min_days is {}", past.len(), conf.history_min_days))
        } else if let Some(current) = current {
            let base = median(&past).unwrap_or(0.0);
            got.insert("base".into(), json!(base));
            if base <= 0.0 {
                Some("its band is 0: a rise over nothing has no scale".to_owned())
            } else {
                let limit = base * (1.0 + conf.history_rise_pct / 100.0);
                got.insert("limit".into(), json!(limit));
                got.insert("regressed".into(), json!(current > limit));
                None
            }
        } else {
            Some(format!("the last 24 h read {samples} sample(s), land.meter.history_min_samples is {}", conf.history_min_samples))
        };
        if let Some(why) = why {
            let reads = records.reads.get(stage).map(|r| format!("; it reads {r}")).unwrap_or_default();
            got.insert("why".into(), json!(format!("{why}{reads}")));
        }
        out.insert(stage.to_owned(), got);
    }
    out
}

fn train_widths(records: &Records, floor: u64, regrow: u64) -> Map<String, Value> {
    if let Some(fault) = &records.record_fault {
        let mut out = Map::new();
        out.insert("unknown".into(), json!(true));
        out.insert("why".into(), json!(fault));
        return out;
    }
    let start = records.trains.len().saturating_sub(super::width::TRAIN_LOOKBACK);
    let seen = &records.trains[start..];
    let rides: Vec<(usize, &str)> = seen.iter().map(|t| (t.width, t.outcome.as_str())).collect();
    let (caps, cap) = super::width::budget_caps(&rides, floor, regrow);
    let trains: Vec<Value> = seen
        .iter()
        .zip(caps.iter())
        .rev()
        .take(6)
        .rev()
        .map(|(t, before)| {
            json!({
                "driver": t.driver,
                "width": t.width,
                "outcome": t.outcome,
                "cap": before,
                "breach": before.is_some_and(|c| t.width as u64 > c),
            })
        })
        .collect();
    let mut out = Map::new();
    out.insert("trains".into(), json!(trains));
    out.insert("cap".into(), json!(cap));
    out
}

fn train_width_line(tw: &Map<String, Value>) -> String {
    if tw.get("unknown").and_then(Value::as_bool) == Some(true) {
        return format!("train width: UNKNOWN ({})", tw.get("why").and_then(Value::as_str).unwrap_or(""));
    }
    let cap_said = |c: &Value| match c.as_u64() {
        Some(n) => n.to_string(),
        None => "none".to_owned(),
    };
    let trains = tw.get("trains").and_then(Value::as_array).cloned().unwrap_or_default();
    let said = trains
        .iter()
        .filter_map(Value::as_object)
        .map(|t| {
            format!(
                "{} {} {} (cap {})",
                t.get("driver").and_then(Value::as_str).unwrap_or("?"),
                t.get("width").and_then(Value::as_u64).unwrap_or(0),
                t.get("outcome").and_then(Value::as_str).unwrap_or("none"),
                t.get("cap").map(cap_said).unwrap_or_else(|| "none".to_owned())
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let over: Vec<&Map<String, Value>> = trains.iter().filter_map(Value::as_object).filter(|t| t.get("breach").and_then(Value::as_bool) == Some(true)).collect();
    let breached = if over.is_empty() {
        String::new()
    } else {
        format!(
            "  BREACHED: {} train(s) composed wider than the cap a refused:budget train set ({})",
            over.len(),
            over.iter()
                .map(|t| format!(
                    "{} {} over {}",
                    t.get("driver").and_then(Value::as_str).unwrap_or("?"),
                    t.get("width").and_then(Value::as_u64).unwrap_or(0),
                    t.get("cap").map(cap_said).unwrap_or_else(|| "none".to_owned())
                ))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    format!(
        "train width: {}; cap now {}{}",
        if said.is_empty() { "no train in the ledger".to_owned() } else { said },
        tw.get("cap").map(cap_said).unwrap_or_else(|| "none".to_owned()),
        breached
    )
}

pub fn lines(report: &Value) -> Vec<String> {
    report.as_object().map(report_lines).unwrap_or_default()
}

fn report_lines(rep: &Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(hl) = rep
        .get("ready_cost")
        .and_then(|c| c.get("headline"))
        .and_then(Value::as_str)
    {
        let repo = rep.get("repo").and_then(Value::as_str).unwrap_or("");
        out.push(format!("land meter: {repo}; {hl}"));
    }
    let windows = rep.get("windows").and_then(Value::as_object).cloned().unwrap_or_default();
    for (name, w) in &windows {
        let num = |k: &str| w.get(k).and_then(Value::as_f64);
        out.push(format!(
            "{name}: {} move(s) of main, {} landed lane(s); push-tests rung {} per landed lane; rung CPU p50 {} per landed lane",
            w.get("lands").and_then(Value::as_u64).unwrap_or(0),
            w.get("landed_lanes").and_then(Value::as_u64).unwrap_or(0),
            value_said(num("rung_min_per_land"), "min"),
            value_said(w.get("rung_cpu_s").and_then(|c| c.get("p50")).and_then(Value::as_f64), "s"),
        ));
        if let Some(why) = w.get("why").and_then(Value::as_object).filter(|m| !m.is_empty()) {
            out.push(format!("  UNKNOWN: {}", why.iter().map(|(k, v)| format!("{k}: {}", v.as_str().unwrap_or(""))).collect::<Vec<_>>().join("; ")));
        }
    }
    if let Some(band) = rep.get("band").and_then(Value::as_object) {
        for (stage, got) in band {
            let Some(got) = got.as_object() else { continue };
            let unit = unit_of(got);
            out.push(match got.get("regressed").and_then(Value::as_bool) {
                Some(true) => format!("band {stage}: REGRESSED: {}", band_words(got)),
                Some(false) => format!(
                    "band {stage}: inside: {} against its {}-day median {} (limit {})",
                    value_said(got.get("current").and_then(Value::as_f64), unit),
                    got.get("days").and_then(Value::as_u64).unwrap_or(0),
                    value_said(got.get("base").and_then(Value::as_f64), unit),
                    value_said(got.get("limit").and_then(Value::as_f64), unit)
                ),
                None => format!("band {stage}: UNKNOWN: {}", got.get("why").and_then(Value::as_str).unwrap_or("")),
            });
        }
    }
    for said in rep.get("band_steps").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        out.push(format!("band step: {said}"));
    }
    if let Some(reuse) = rep.get("reuse").and_then(Value::as_object).filter(|_| rep.get("errors").and_then(|e| e.get("reuse")).is_none()) {
        let count = |key: &str| reuse.get(key).and_then(Value::as_u64).unwrap_or(0);
        let rounded = |key: &str, unit: &str| {
            reuse.get(key).and_then(Value::as_f64).map_or_else(|| "?".to_owned(), |n| format!("{n:.0}{unit}"))
        };
        let mut line = format!("reuse: {} pushes", count("pushes"));
        if count("main_debt") > 0 {
            line.push_str(&format!("; main's untested debt paid {} on {} pushes", count("main_debt"), count("main_debt_pushes")));
        }
        line.push_str(&format!(
            "; reused by cone {} of {} selected on {} re-pushes ({}/land), rung p50 {}",
            count("cone_reused"), count("cone_selected"), count("cone_pushes"), rounded("cone_reused_per_land", ""), rounded("rung_s_p50", "s")
        ));
        out.push(line);
    }
    if let Some(top) = rep.get("cpu_per_land").and_then(|c| c.get("top")).and_then(Value::as_array) {
        if !top.is_empty() {
            let items: Vec<String> = top.iter().map(render_top_module).collect();
            out.push(format!(
                "top modules by wall summed over the day's rung runs (not CPU, not per land): {}",
                items.join(", ")
            ));
        }
    }
    if let Some(tw) = rep.get("train_width").and_then(Value::as_object) {
        out.push(train_width_line(tw));
    }
    if let Some(errors) = rep.get("errors").and_then(Value::as_object).filter(|e| !e.is_empty()) {
        for (k, v) in errors {
            out.push(format!("UNKNOWN {k}: {}", v.as_str().unwrap_or("")));
        }
    }
    out
}

fn render_top_module(it: &Value) -> String {
    let mut said = Vec::new();
    if let Some(runs) = it.get("runs").and_then(Value::as_u64) {
        let runs_all = it.get("runs_all").and_then(Value::as_bool).unwrap_or(false);
        let per_run = it.get("per_run_s").and_then(Value::as_f64).unwrap_or(0.0);
        said.push(format!(
            "{}{} run{}, {:.0}s a run",
            if runs_all { "" } else { "at least " },
            runs,
            if runs == 1 { "" } else { "s" },
            per_run
        ));
    }
    let build = it.get("build_s").and_then(Value::as_f64).unwrap_or(0.0);
    if build > 0.0 {
        said.push(format!("{build:.0}s of it cargo builds ahead of its runs"));
    }
    let commit = it.get("commit").and_then(Value::as_str).filter(|s| !s.is_empty());
    said.push(match commit {
        Some(c) => c.chars().take(10).collect(),
        None => "no commit found".into(),
    });
    let seconds = it.get("seconds").and_then(Value::as_f64).unwrap_or(0.0);
    let total = seconds + build;
    format!("{} {:.0}m ({})", it.get("module").and_then(Value::as_str).unwrap_or("?"), total / 60.0, said.join("; "))
}

fn build_seconds(text: &str) -> Option<BTreeMap<String, f64>> {
    let mut found_loop = false;
    let mut out = BTreeMap::new();
    for line in text.lines() {
        if line.starts_with("PUSH-LOOP ") {
            found_loop = true;
            break;
        }
        let Some(rest) = line.strip_prefix("rustbuild: ") else { continue };
        let Some((module, after_mod)) = rest.split_once(' ') else { continue };
        let Some((_, after_bracket)) = after_mod.split_once("] lease ") else { continue };
        let Some((_, after_cargo)) = after_bracket.split_once(" s, cargo ") else { continue };
        let Some((secs_str, _)) = after_cargo.split_once(" s") else { continue };
        if let Ok(secs) = secs_str.parse::<f64>() {
            if secs.is_finite() {
                *out.entry(module.to_owned()).or_insert(0.0) += secs;
            }
        }
    }
    (found_loop && !out.is_empty()).then_some(out)
}

fn module_seconds(text: &str) -> BTreeMap<String, (f64, u64)> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("PUSH-END ") else { continue };
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() >= 3 {
            if let Ok(secs) = parts[1].parse::<f64>() {
                if secs.is_finite() {
                    let entry = out.entry(parts[2].to_owned()).or_insert((0.0, 0));
                    entry.0 += secs;
                    entry.1 += 1;
                }
            }
        }
    }
    out
}

fn top_modules(logs: &[(f64, String)], start: f64, end: f64) -> Vec<Value> {
    let mut mods: BTreeMap<String, (f64, f64, u64)> = BTreeMap::new();
    for (at, log) in logs {
        if *at < start || *at >= end {
            continue;
        }
        for (m, (secs, runs)) in module_seconds(log) {
            let e = mods.entry(m).or_insert((0.0, 0.0, 0));
            e.0 += secs;
            e.2 += runs;
        }
        if let Some(builds) = build_seconds(log) {
            for (m, secs) in builds {
                let e = mods.entry(m).or_insert((0.0, 0.0, 0));
                e.1 += secs;
            }
        }
    }
    let mut ranked: Vec<(String, f64, f64, u64)> = mods.into_iter().map(|(m, (s, b, r))| (m, s, b, r)).collect();
    ranked.sort_by(|a, b| (b.1 + b.2).total_cmp(&(a.1 + a.2)).then_with(|| a.0.cmp(&b.0)));
    ranked
        .into_iter()
        .take(5)
        .map(|(m, secs, build_s, runs)| {
            let per_run = if runs > 0 { Some(round(secs / runs as f64, 1)) } else { None };
            json!({
                "module": m,
                "seconds": round(secs, 1),
                "build_s": round(build_s, 1),
                "runs": if runs > 0 { json!(runs) } else { Value::Null },
                "per_run_s": per_run,
                "runs_all": runs > 0,
                "commit": Value::Null,
            })
        })
        .collect()
}

const REUSE_COUNTER: &str = "fleet-push-reuse.jsonl";

/// Append one rung's measurements, not a custody claim (`prior` belongs to lost pushes).
pub(crate) fn record_rung(common: &Path, row: &Value, wait: Duration) -> Result<(), String> {
    let path = common.join(REUSE_COUNTER);
    let _guard = super::conflict::latch_lock(&path, wait)?;
    super::conflict::append_locked(&path, row)
}

fn parse_reuse_row(line: &str) -> Option<ReuseRow> {
    let Value::Object(row) = serde_json::from_str::<Value>(line).ok()? else { return None };
    let at = row.get("at").and_then(Value::as_f64)?;
    let has_job = fleetd_infra::json::truthy_opt(row.get("job"));
    let rung_s = row.get("rung_s").and_then(Value::as_f64).unwrap_or(0.0);
    let main_debt = row.get("main_debt").and_then(Value::as_u64).unwrap_or(0);
    let clean = row
        .get("clean_merge")
        .or_else(|| row.get("clean"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let outcome = row.get("outcome").and_then(Value::as_str).unwrap_or("").to_owned();
    let rerun = row.get("rerun").and_then(Value::as_u64);
    let rerun_by = row.get("rerun_by").and_then(Value::as_object).map(|by| {
        by.iter().filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n))).collect()
    });
    let pair_off = row.get("pair_scope").and_then(Value::as_str) == Some("off");
    let selected = row.get("selected").and_then(Value::as_u64);
    let head = row.get("head").cloned().unwrap_or(Value::Null);
    Some(ReuseRow { at, has_job, rung_s, main_debt, clean, outcome, rerun, rerun_by, pair_off, selected, head })
}

fn reuse_rows<'a>(followed: &'a mut BTreeMap<PathBuf, Followed<Vec<ReuseRow>>>, path: &Path) -> std::io::Result<&'a [ReuseRow]> {
    let Some(now) = fleetd_infra::tail::stat_key(path)? else {
        followed.remove(path);
        return Ok(&[]);
    };
    if followed.get(path).is_some_and(|(tail, _, key)| *key == now && tail.at() == now.size) {
        return Ok(followed.get(path).map_or(&[], |(_, rows, _)| rows.as_slice()));
    }
    if !followed.contains_key(path) {
        while followed.len() >= FOLLOWED_MAX {
            let Some(first) = followed.keys().next().cloned() else { break };
            followed.remove(&first);
        }
    }
    reset_if_rewritten_in_place(followed, path, now);
    let (tail, rows, key) = followed
        .entry(path.to_path_buf())
        .or_insert_with(|| (Tail::new(path), Vec::new(), now));
    *key = now;
    loop {
        let delta = match tail.read(FOLLOW_CHUNK) {
            Ok(d) => d,
            Err(e) => {
                followed.remove(path);
                return Err(e);
            }
        };
        if delta.reset {
            rows.clear();
        }
        if delta.bytes.is_empty() {
            break;
        }
        for line in String::from_utf8_lossy(&delta.bytes).lines().filter(|l| !l.trim().is_empty()) {
            if let Some(row) = parse_reuse_row(line) {
                rows.push(row);
            }
        }
    }
    Ok(followed.get(path).map_or(&[], |(_, rows, _)| rows.as_slice()))
}

fn reuse_summary(where_: &Path, fleet_home: &Path, start: f64, end: f64, landed: Option<u64>) -> (Map<String, Value>, Option<String>) {
    let mut out = Map::new();
    out.insert("pushes".into(), json!(0));
    out.insert("cone_reused".into(), json!(0));
    out.insert("cone_selected".into(), json!(0));
    out.insert("cone_pushes".into(), json!(0));
    out.insert("cone_reused_per_land".into(), json!(landed.map(|_| 0.0f64)));
    out.insert("rung_s_p50".into(), Value::Null);
    out.insert("main_debt".into(), json!(0));
    out.insert("main_debt_pushes".into(), json!(0));
    out.insert("rerun_faults".into(), json!([]));
    let owner = train_root(where_, fleet_home);
    let Some(common) = common_gitdir(&owner) else {
        return (out, None);
    };
    let path = common.join(REUSE_COUNTER);
    reuse_summary_path(&path, start, end, landed)
}

fn reuse_summary_path(path: &Path, start: f64, end: f64, landed: Option<u64>) -> (Map<String, Value>, Option<String>) {
    let mut out = Map::new();
    out.insert("pushes".into(), json!(0));
    out.insert("cone_reused".into(), json!(0));
    out.insert("cone_selected".into(), json!(0));
    out.insert("cone_pushes".into(), json!(0));
    out.insert("cone_reused_per_land".into(), Value::Null);
    out.insert("rung_s_p50".into(), Value::Null);
    out.insert("main_debt".into(), json!(0));
    out.insert("main_debt_pushes".into(), json!(0));
    out.insert("rerun_faults".into(), json!([]));
    let mut followed = FOLLOWED_REUSE.lock().unwrap_or_else(|p| p.into_inner());
    let (rows, fault): (Vec<&ReuseRow>, Option<String>) = match reuse_rows(&mut followed, path) {
        Ok(all) => {
            let mut filtered: Vec<&ReuseRow> = all.iter().filter(|r| r.at >= start && r.at < end).collect();
            filtered.sort_by(|a, b| a.at.total_cmp(&b.at));
            (filtered, None)
        }
        Err(e) => return (out, Some(format!("{}: {e}", path.display()))),
    };
    let mut total_debt = 0u64;
    let mut debt_pushes = 0u64;
    let (mut cone_reused, mut cone_selected, mut cone_pushes) = (0u64, 0u64, 0u64);
    let mut rung_seconds = Vec::new();
    let mut faults = Vec::new();
    for row in &rows {
        // All jobs contribute wall time, including fresh runs. A no-job reuse still saves modules.
        if row.has_job {
            rung_seconds.push(row.rung_s);
        }
        let debt = row.main_debt;
        if debt > 0 {
            total_debt += debt;
            debt_pushes += 1;
        }
        if !matches!(row.outcome.as_str(), "reused" | "partial") {
            continue;
        }
        let Some(rerun) = row.rerun else { continue };
        if let Some(selected) = row.selected {
            cone_pushes += 1;
            cone_selected = cone_selected.saturating_add(selected);
            cone_reused = cone_reused.saturating_add(selected.saturating_sub(rerun));
        }
        if row.clean && rerun > 0 {
            if let Some(by) = &row.rerun_by {
                let mut extra: BTreeMap<String, u64> = BTreeMap::new();
                for (k, &n) in by {
                    let ok = matches!(k.as_str(), "kept red" | "selector moved") || (!row.pair_off && k == "pair");
                    if !ok && n > 0 {
                        extra.insert(k.clone(), n);
                    }
                }
                if let Some(u) = extra.get_mut("untested") {
                    *u = u.saturating_sub(debt);
                    if *u == 0 {
                        extra.remove("untested");
                    }
                }
                if !extra.is_empty() {
                    let parts: Vec<String> = extra.iter().map(|(k, n)| format!("{n} {k}")).collect();
                    faults.push(json!({
                        "head": row.head.clone(),
                        "at": row.at,
                        "kind": "clean merge",
                        "said": format!("reran {} on a clean merge", parts.join(", ")),
                    }));
                }
            } else if row.selected.is_some_and(|sel| sel > 0 && rerun >= sel) {
                faults.push(json!({
                    "head": row.head.clone(),
                    "at": row.at,
                    "kind": "clean merge",
                    "said": format!("reran its whole selection ({}) on a clean merge", rerun),
                }));
            }
        }
    }
    let mut out = Map::new();
    out.insert("pushes".into(), json!(rows.len()));
    out.insert("cone_reused".into(), json!(cone_reused));
    out.insert("cone_selected".into(), json!(cone_selected));
    out.insert("cone_pushes".into(), json!(cone_pushes));
    out.insert("cone_reused_per_land".into(), json!(landed.filter(|_| fault.is_none()).map(|n| cone_reused as f64 / n as f64)));
    out.insert("rung_s_p50".into(), json!(pct(&rung_seconds, 0.5)));
    out.insert("main_debt".into(), json!(total_debt));
    out.insert("main_debt_pushes".into(), json!(debt_pushes));
    out.insert("rerun_faults".into(), json!(faults));
    (out, fault)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// landmeter.py: `doc.get("v") == STATE_VERSION`, Python's equality, so 1.0 and true are the version.
    #[test]
    fn a_state_whose_version_is_a_float_one_is_kept() {
        let dir = std::env::temp_dir().join(format!("g5meterv1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        for v in [json!(1.0), json!(true)] {
            std::fs::write(&path, json!({"v": v, "band_rows": {"r": 1}, "latches": {}}).to_string()).unwrap();
            let (m, fault) = load_state(&path);
            assert!(fault.is_none() && m["band_rows"]["r"] == 1, "v {v}: {fault:?}");
        }
        std::fs::write(&path, json!({"v": "1", "band_rows": {"r": 1}}).to_string()).unwrap();
        assert!(load_state(&path).1.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The meter keeps its own release-lag ring and daily trunk-observation tally across passes; anything else is dropped.
    #[test]
    fn a_kept_state_holds_the_lag_ring_and_the_daily_tally() {
        let dir = std::env::temp_dir().join(format!("g5meter-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let doc = json!({"v": 1, "release_lag": [[100.0, 5.0]], "trunk_obs_daily": {"20434": 3}, "stray": 1});
        std::fs::write(&path, doc.to_string()).unwrap();
        let (m, fault) = load_state(&path);
        assert!(fault.is_none(), "{fault:?}");
        assert_eq!(lag_ring(&m), vec![(100.0, 5.0)]);
        assert_eq!(m["trunk_obs_daily"]["20434"], 3);
        assert!(!m.contains_key("stray"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn published_report_with_v_float_or_bool_is_kept() {
        let dir = std::env::temp_dir().join(format!("g5meter-pub-v1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(REPORT_NAME);
        for v in [json!(1), json!(1.0), json!(true)] {
            std::fs::write(&path, json!({"v": v, "at": 100.0, "report": {"ok": true}}).to_string()).unwrap();
            let got = published(&dir).unwrap_or_else(|e| panic!("v {v}: {e}"));
            assert!(got.is_some(), "v {v}");
        }
        for v in [json!("1"), json!(false), json!(2)] {
            std::fs::write(&path, json!({"v": v, "at": 100.0, "report": {"ok": true}}).to_string()).unwrap();
            assert!(published(&dir).is_err(), "v {v} must fail");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn median_and_clock_read_as_prior_reads_them() {
        assert_eq!(median(&[100.0, 100.0, 100.0, 60.0]), Some(100.0));
        assert_eq!(median(&[300.0, 60.0]), Some(180.0));
        assert_eq!(median(&[]), None);
        assert_eq!(clock_day_hm(0.0), "01-01 00:00Z");
        assert_eq!(value_said(Some(2.44), "min"), "2.4 min");
        assert_eq!(value_said(Some(300.0), "s"), "300 s");
    }

    #[test]
    fn build_seconds_crlf_utf8_prelude_does_not_panic() {
        let log = "a\r\nrustbuild: foo [1] lease 0 s, cargo 1.5 s\r\naé\nPUSH-LOOP 1\n";
        let got = build_seconds(log).expect("prelude before PUSH-LOOP");
        assert_eq!(got.get("foo").copied(), Some(1.5));
    }

    #[test]
    fn timed_revert_that_missed_carries_cure_and_frame_while_revert_that_held_carries_none() {
        use super::super::super::ports::TaskDoor;
        use std::sync::{Arc, Mutex};

        struct RecordingDoor {
            filings: Mutex<Vec<Filing>>,
            closed: Mutex<Vec<(String, String)>>,
        }
        impl TaskDoor for RecordingDoor {
            fn report(&self, f: &Filing) -> Result<String, String> {
                self.filings.lock().unwrap().push(f.clone());
                Ok("task/900".into())
            }
            fn observed(&self, id: &str, text: &str, _close: bool, _repo: Option<&Path>) -> Result<(), String> {
                self.closed.lock().unwrap().push((id.into(), text.into()));
                Ok(())
            }
            fn state(&self, _id: &str) -> Option<String> {
                None
            }
        }

        let dir = std::env::temp_dir().join(format!("g5meter-framecard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let door = Arc::new(RecordingDoor {
            filings: Mutex::new(Vec::new()),
            closed: Mutex::new(Vec::new()),
        });
        let lander = Lander::new(&dir, &dir).with_tasks(door.clone());
        let conf = MeterSettings::default();

        // 1. Timed revert that did NOT bring the stage back inside its band -> files row carrying CURE: + FRAME:.
        let mut state = Map::new();
        let mut latches = Map::new();
        latches.insert(
            RUNG_MIN.into(),
            json!({
                "since": 1_765_000_000.0,
                "band": {"base": 2.0, "limit": 3.0, "current": 5.0, "days": 7},
                "dose": {"store": "fleet", "key": "land.train.width", "to": 2}
            }),
        );
        state.insert("latches".into(), Value::Object(latches));
        let mut got_missed = Map::new();
        got_missed.insert("label".into(), json!("push-tests rung minutes per landed lane"));
        got_missed.insert("unit".into(), json!("min"));
        got_missed.insert("base".into(), json!(2.0));
        got_missed.insert("limit".into(), json!(3.0));
        got_missed.insert("current".into(), json!(4.6));
        got_missed.insert("days".into(), json!(7));
        got_missed.insert("regressed".into(), json!(true));

        let step_missed = lander.band_step(&mut state, RUNG_MIN, &got_missed, &conf, 1_765_000_900.0);
        assert!(step_missed.is_some());
        let filings = door.filings.lock().unwrap();
        assert_eq!(filings.len(), 1);
        assert!(
            filings[0].note.contains("CURE: the timed revert of fleet land.train.width -> 2 moved the push-tests rung minutes per landed lane from 5.0 min to 4.6 min (band limit 3.0 min): this cure moved the number less than its band: before a second cure, question the frame"),
            "missed revert note missing CURE line:\n{}",
            filings[0].note
        );
        assert!(
            filings[0].note.contains("\nFRAME: "),
            "missed revert note missing FRAME line:\n{}",
            filings[0].note
        );
        drop(filings);

        // 2. Timed revert that HELD (stage back inside band) -> drops latch, files NO CURE/FRAME row.
        let mut state_ok = Map::new();
        let mut latches_ok = Map::new();
        latches_ok.insert(
            RUNG_MIN.into(),
            json!({
                "since": 1_765_000_000.0,
                "band": {"base": 2.0, "limit": 3.0, "current": 5.0, "days": 7},
                "dose": {"store": "fleet", "key": "land.train.width", "to": 2}
            }),
        );
        state_ok.insert("latches".into(), Value::Object(latches_ok));
        let mut got_held = got_missed.clone();
        got_held.insert("current".into(), json!(2.2));
        got_held.insert("regressed".into(), json!(false));
        let step_held = lander.band_step(&mut state_ok, RUNG_MIN, &got_held, &conf, 1_765_000_900.0);
        assert!(step_held.as_deref().is_some_and(|s| s.contains("back inside its band")));
        assert_eq!(door.filings.lock().unwrap().len(), 1, "revert that held must file no framecard row");
        assert!(
            state_ok["latches"].get(RUNG_MIN).is_none(),
            "revert that held must clear latch without frame"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reuse_summary_follows_appends_without_rereading_prefix() {
        let dir = std::env::temp_dir().join(format!("g5meter-reuse-follow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fleet-push-reuse.jsonl");
        let mut initial = String::new();
        for i in 0..4000 {
            initial.push_str(&json!({
                "at": 1_700_000_000.0 + i as f64,
                "main_debt": if i == 0 { 2 } else { 0 },
                "clean_merge": true,
                "outcome": "reused",
                "rerun": 0,
                "head": format!("{i:040x}")
            }).to_string());
            initial.push('\n');
        }
        std::fs::write(&path, &initial).unwrap();
        let (first, err) = reuse_summary_path(&path, 1_700_000_000.0, 1_700_010_000.0, None);
        assert!(err.is_none());
        assert_eq!(first["pushes"], json!(4000));
        assert_eq!(first["main_debt"], json!(2));

        let rchar = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .ok()
                .and_then(|s| s.lines().find_map(|l| l.strip_prefix("rchar:")?.trim().parse().ok()))
                .unwrap_or(0)
        };
        let b0 = rchar();
        let (second, err) = reuse_summary_path(&path, 1_700_000_000.0, 1_700_010_000.0, None);
        let b1 = rchar();
        assert!(err.is_none());
        assert_eq!(second["pushes"], json!(4000));
        assert!(b1.saturating_sub(b0) < 64 * 1024, "second pass must not re-read prefix: delta={}", b1.saturating_sub(b0));

        // Append one row: only the new row is read and counted.
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, "{}", json!({"at": 1_700_005_000.0, "main_debt": 3, "clean_merge": true, "outcome": "reused", "rerun": 0})).unwrap();
        drop(f);
        let b2 = rchar();
        let (third, err) = reuse_summary_path(&path, 1_700_000_000.0, 1_700_010_000.0, None);
        let b3 = rchar();
        assert!(err.is_none());
        assert_eq!(third["pushes"], json!(4001));
        assert_eq!(third["main_debt"], json!(5));
        assert!(b3.saturating_sub(b2) < 64 * 1024, "append pass must read O(change): delta={}", b3.saturating_sub(b2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TOOTH: a pass after main moved reads only the commits the new head brought, and the graph it extends reads every
    /// row as a cold read of the same window reads it; a head whose first-parent chain misses the last head is no
    /// extension.
    #[test]
    fn a_trunk_graph_extended_by_the_new_commits_reads_every_row_as_a_cold_read() {
        let dir = std::env::temp_dir().join(format!("g5meter-trunk-graph-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sh = |line: &str| -> String {
            let ran = std::process::Command::new("sh")
                .arg("-c")
                .arg(line)
                .current_dir(&dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "staging")
                .env("GIT_AUTHOR_EMAIL", "staging@example.invalid")
                .env("GIT_COMMITTER_NAME", "staging")
                .env("GIT_COMMITTER_EMAIL", "staging@example.invalid")
                .output()
                .unwrap();
            assert!(ran.status.success(), "{line}: {}", String::from_utf8_lossy(&ran.stderr));
            String::from_utf8_lossy(&ran.stdout).trim().to_owned()
        };
        // commit(time, parents...) -> oid, each over the empty tree, `time` seconds past EPOCH (git reads no tiny epoch).
        const EPOCH: i64 = 1_700_000_000;
        sh("git init -q -b main .");
        let tree = sh("git hash-object -t tree -w --stdin </dev/null");
        let commit = |at: i64, parents: &[&str]| -> String {
            let ps: String = parents.iter().map(|p| format!(" -p {p}")).collect();
            let at = at + EPOCH;
            sh(&format!("GIT_AUTHOR_DATE='{at} +0000' GIT_COMMITTER_DATE='{at} +0000' git commit-tree {tree}{ps} -m c{at}"))
        };
        let floor = commit(1_000, &[]);
        let m1 = commit(1_100, &[&floor]);
        // Lane a: two commits off m1, merged as move m2 (lane tip a2, base m1).
        let a1 = commit(1_150, &[&m1]);
        let a2 = commit(1_160, &[&a1]);
        let m2 = commit(1_200, &[&m1, &a2]);
        // Lane b merged main (m2) into itself before it landed as move m3: its own commit is b1 alone.
        let b1 = commit(1_170, &[&m1]);
        let b2 = commit(1_250, &[&b1, &m2]);
        let m3 = commit(1_300, &[&m2, &b2]);
        // After the first read: lane c lands as m4, then m5 a plain move; one row whose move the trunk never holds.
        let c1 = commit(1_320, &[&m3]);
        let m4 = commit(1_400, &[&m3, &c1]);
        let m5 = commit(1_500, &[&m4]);
        let gone = commit(1_550, &[&m5]);
        let row = |base: &str, tip: &str, main: &str| PushedRow { at: 2_000.0, tip: tip.into(), base: base.into(), main: main.into(), jobs: Vec::new(), seat: None };
        let rows = [row(&floor, &m1, &m1), row(&m1, &a2, &m2), row(&m2, &b2, &m3), row(&m3, &c1, &m4), row(&m4, &m5, &m5), row(&m1, &gone, &gone)];
        sh(&format!("git update-ref refs/heads/main {m3}"));
        let mut kept = TrunkGraph::read(&dir, &floor, "refs/heads/main", &m3).unwrap();
        assert_eq!(kept.head, m3);
        assert_eq!(kept.first_at(&rows[1]), Some((EPOCH + 1_150) as f64), "lane a's oldest own commit");
        assert_eq!(kept.first_at(&rows[2]), Some((EPOCH + 1_170) as f64), "lane b's own commit, not main merged into it");
        assert_eq!(kept.first_at(&rows[3]), None, "m4 is not on the trunk yet");

        sh(&format!("git update-ref refs/heads/main {m5}"));
        let log = sh(&format!("git log --topo-order --format='%H %at %P' refs/heads/main ^{m3} ^{floor}"));
        assert_eq!(log.lines().count(), 3, "the new head brought c1, m4 and m5 alone: {log}");
        assert!(kept.extend(&log), "m5's first parents come down onto m3");
        let cold = TrunkGraph::read(&dir, &floor, "refs/heads/main", &m5).unwrap();
        assert_eq!(kept.head, cold.head);
        assert_eq!(kept.nodes.len(), cold.nodes.len());
        assert_eq!(kept.chain.len(), cold.chain.len());
        for r in &rows {
            assert_eq!(kept.first_at(r), cold.first_at(r), "row {}..{} reads as a cold read does", &r.base[..8], &r.main[..8]);
        }
        assert_eq!(kept.first_at(&rows[3]), Some((EPOCH + 1_320) as f64));
        assert_eq!(kept.first_at(&rows[5]), None, "a move the trunk never holds reads nothing");

        // A head whose first parent is a side line and the last head only its second parent: read whole, never extended.
        let side = commit(1_600, &[&m4]);
        let swap = commit(1_700, &[&side, &m5]);
        sh(&format!("git update-ref refs/heads/main {swap}"));
        let log = sh(&format!("git log --topo-order --format='%H %at %P' refs/heads/main ^{m5} ^{floor}"));
        assert!(!kept.clone().extend(&log), "m5 is not on swap's first-parent chain");
        assert!(!kept.extend(""), "an empty log extends nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TOOTH: the kept trunk graphs sat behind one lock held across the trunk's `git log` (up to TRUNK_LOG_WAIT), so one checkout's slow or stuck log held every other checkout's land-meter pass.
    #[test]
    fn one_checkouts_stuck_trunk_log_never_holds_another_checkouts_pass() {
        use std::io::Read;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{mpsc, Arc};
        let root = std::env::temp_dir().join(format!("g5meter-trunk-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sh = |dir: &Path, line: &str| -> String {
            let ran = std::process::Command::new("sh")
                .arg("-c")
                .arg(line)
                .current_dir(dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "staging")
                .env("GIT_AUTHOR_EMAIL", "staging@example.invalid")
                .env("GIT_COMMITTER_NAME", "staging")
                .env("GIT_COMMITTER_EMAIL", "staging@example.invalid")
                .output()
                .unwrap();
            assert!(ran.status.success(), "{line}: {}", String::from_utf8_lossy(&ran.stderr));
            String::from_utf8_lossy(&ran.stdout).trim().to_owned()
        };
        // A checkout whose trunk holds one move over its floor, and the land driver's record of that move's land.
        let checkout = |name: &str, at: i64| -> (PathBuf, PathBuf, String) {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            sh(&dir, "git init -q -b main .");
            let tree = sh(&dir, "git hash-object -t tree -w --stdin </dev/null");
            let commit = |t: i64, parent: &str, msg: &str| {
                let p = if parent.is_empty() { String::new() } else { format!(" -p {parent}") };
                sh(&dir, &format!("GIT_AUTHOR_DATE='{t} +0000' GIT_COMMITTER_DATE='{t} +0000' git commit-tree {tree}{p} -m {msg}"))
            };
            let floor = commit(at, "", &format!("floor-{name}"));
            let head = commit(at + 60, &floor, &format!("move-{name}"));
            sh(&dir, &format!("git update-ref refs/remotes/origin/main {head}"));
            let landed = at + 120;
            let (y, mo, d) = fleetd_infra::time::civil_from_days(landed.div_euclid(86400));
            let s = landed.rem_euclid(86400);
            let ts = format!("{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}Z", s / 3600, s % 3600 / 60, s % 60);
            let runs = dir.join("land_runs.jsonl");
            let row = json!({"ts": ts, "outcome": "pushed", "lane": format!("lane/{name}"), "tip": head, "base": floor, "detail": head});
            std::fs::write(&runs, format!("{row}\n")).unwrap();
            (dir, runs, head)
        };
        let (stuck_dir, stuck_runs, stuck_head) = checkout("stuck", 1_700_000_000);
        let (free_dir, free_runs, free_head) = checkout("free", 1_700_100_000);
        // The stuck checkout's git: it writes to `started`, waits until `gate` is closed by its writer, then runs git.
        let (started, gate, bin) = (root.join("started.fifo"), root.join("gate.fifo"), root.join("bin"));
        sh(&root, "mkfifo started.fifo gate.fifo && mkdir bin");
        let path = std::env::var("PATH").unwrap_or_default();
        let script = format!(
            "#!/bin/sh\necho started > '{}'\ncat '{}' >/dev/null\nPATH='{path}' exec git \"$@\"\n",
            started.display(),
            gate.display()
        );
        std::fs::write(bin.join("git"), script).unwrap();
        sh(&root, "chmod 755 bin/git");
        let env: Arc<[(String, String)]> = vec![("PATH".to_owned(), format!("{}:{path}", bin.display()))].into();
        let stuck_done = Arc::new(AtomicBool::new(false));
        let stuck = {
            let done = Arc::clone(&stuck_done);
            std::thread::spawn(move || {
                let got = git::with_env(&env, || commit_to_main(&stuck_dir, &stuck_runs, 0.0, Some(("origin", "main", &stuck_head)), 4, Duration::from_secs(10)));
                done.store(true, Ordering::SeqCst);
                got
            })
        };
        // Wait (bounded) until the stuck checkout's git has started.
        let (said, heard) = mpsc::channel();
        std::thread::spawn(move || {
            let mut word = String::new();
            let _ = said.send(std::fs::File::open(&started).and_then(|mut f| f.read_to_string(&mut word)).map(|_| word));
        });
        assert_eq!(heard.recv_timeout(Duration::from_secs(20)).ok().and_then(Result::ok).as_deref(), Some("started\n"), "the stuck git started");
        let (tx, rx) = mpsc::channel();
        let free = std::thread::spawn(move || {
            let _ = tx.send(commit_to_main(&free_dir, &free_runs, 0.0, Some(("origin", "main", &free_head)), 4, Duration::from_secs(10)));
        });
        let free_got = rx.recv_timeout(Duration::from_secs(20));
        let stuck_was_running = !stuck_done.load(Ordering::SeqCst);
        // Let the stuck git go: open its gate and close it.
        drop(std::fs::OpenOptions::new().write(true).open(&gate).unwrap());
        let stuck_got = stuck.join().unwrap();
        free.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert!(stuck_was_running, "the stuck checkout's git ran until its gate was let go");
        let free_got = free_got.expect("the free checkout's pass ended while the other checkout's log was stuck");
        assert_eq!(free_got.map(|(s, unread)| (s.len(), unread)), Ok((1, 0)), "the free checkout reads its land");
        assert_eq!(stuck_got.map(|(s, unread)| (s.len(), unread)), Ok((1, 0)), "let go, the stuck checkout reads its land");
    }

    /// TOOTH: a fifth checkout's graph cleared all four kept ones, so with five checkouts every pass of each read its whole window.
    #[test]
    fn past_the_cap_only_the_least_recently_kept_trunk_graph_goes() {
        let graph = |head: &str, holds: &[&str]| {
            let mut g = TrunkGraph { head: head.to_owned(), ..TrunkGraph::default() };
            for (i, oid) in holds.iter().chain([&head]).enumerate() {
                g.index.insert((*oid).to_owned(), i);
            }
            g
        };
        let dirs: Vec<PathBuf> = (0..5).map(|i| PathBuf::from(format!("/checkout-{i}"))).collect();
        let mut kept = TrunkGraphs::new();
        for (i, d) in dirs[..4].iter().enumerate() {
            assert!(kept.keep(d.clone(), graph(&format!("h{i}"), &[]), 4).is_empty());
        }
        // checkout-0's next pass took its graph out and kept it read further: it is now the most recently kept.
        let out = kept.take(&dirs[0]).unwrap();
        assert!(kept.keep(dirs[0].clone(), graph("h0b", &[&out.head]), 4).is_empty());
        let gone = kept.keep(dirs[4].clone(), graph("h4", &[]), 4);
        assert_eq!(gone.iter().map(|g| g.head.as_str()).collect::<Vec<_>>(), ["h1"], "only the least recently kept graph goes");
        let held = |k: &TrunkGraphs| k.kept.iter().map(|(d, (_, g))| (d.clone(), g.head.clone())).collect::<Vec<_>>();
        assert_eq!(
            held(&kept),
            [(dirs[0].clone(), "h0b".into()), (dirs[2].clone(), "h2".into()), (dirs[3].clone(), "h3".into()), (dirs[4].clone(), "h4".into())]
        );
        // A graph the kept one does not hold replaces it. Then two passes over checkout-2 overlap: the one that read
        // further keeps its graph first, and the one that read less, keeping after it, leaves it in place.
        let back = kept.keep(dirs[2].clone(), graph("h2-older", &[]), 4);
        assert_eq!(back.iter().map(|g| g.head.as_str()).collect::<Vec<_>>(), ["h2"], "h2 does not hold h2-older: it is let go");
        let newer = graph("h2-newer", &["h2-older"]);
        assert!(kept.keep(dirs[2].clone(), newer, 4).iter().any(|g| g.head == "h2-older"));
        let stale = kept.keep(dirs[2].clone(), graph("h2-older", &[]), 4);
        assert_eq!(stale.iter().map(|g| g.head.as_str()).collect::<Vec<_>>(), ["h2-older"], "the older read is let go");
        assert_eq!(kept.kept[&dirs[2]].1.head, "h2-newer", "the graph that holds its head stays");
        // A lowered cap (land.meter.trunk_graphs_kept) lets the least recently kept go until the cap holds.
        let gone = kept.keep(dirs[1].clone(), graph("h1b", &[]), 2);
        let mut heads: Vec<&str> = gone.iter().map(|g| g.head.as_str()).collect();
        heads.sort_unstable();
        assert_eq!(heads, ["h0b", "h3", "h4"]);
        assert_eq!(held(&kept), [(dirs[1].clone(), "h1b".into()), (dirs[2].clone(), "h2-newer".into())]);
        assert_eq!(kept.cap, 2);
    }

    #[test]
    fn load_state_caches_unchanged_file_and_invalidates_on_change_or_replacement() {
        /// Upper bound on thread read bytes for a cached hit (only stat syscalls run; file bytes stay unread).
        const CACHE_HIT_READ_BOUND_BYTES: u64 = 16 * 1024;
        /// Sample count large enough that an uncached re-read clearly exceeds `CACHE_HIT_READ_BOUND_BYTES`.
        const SEED_LAG_SAMPLES: usize = 6_000;

        let dir = std::env::temp_dir().join(format!("meter-state-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("land-meter.json");
        let lag: Vec<Value> = (0..SEED_LAG_SAMPLES)
            .map(|i| json!([1_700_000_000.0 + i as f64, 1.5]))
            .collect();
        std::fs::write(
            &path,
            json!({"v": 1, "band_rows": {"r": ["task/1"]}, "latches": {}, "release_lag": lag}).to_string(),
        )
        .unwrap();

        let (first, err) = load_state(&path);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(lag_ring(&first).len(), SEED_LAG_SAMPLES);

        let b0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let (second, err) = load_state(&path);
        let b1 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(second, first);
        assert!(
            b1.saturating_sub(b0) < CACHE_HIT_READ_BOUND_BYTES,
            "second pass on unchanged state must hit cache with 0 file bytes read: delta={}",
            b1.saturating_sub(b0)
        );

        // Overwrite with a new record: cache invalidates and reads updated content.
        std::fs::write(
            &path,
            json!({"v": 1, "band_rows": {"r": ["task/2"]}, "latches": {}, "release_lag": [[1_700_009_000.0, 2.5]]}).to_string(),
        )
        .unwrap();
        let (updated, err) = load_state(&path);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(updated["band_rows"]["r"], json!(["task/2"]));
        assert_eq!(lag_ring(&updated), vec![(1_700_009_000.0, 2.5)]);

        // Atomic replacement (new inode): cache invalidates and reads the new file.
        let tmp = dir.join("land-meter.json.tmp");
        std::fs::write(
            &tmp,
            json!({"v": 1, "band_rows": {"r": ["task/3"]}, "latches": {}}).to_string(),
        )
        .unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        let (replaced, err) = load_state(&path);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(replaced["band_rows"]["r"], json!(["task/3"]));

        // Removal clears cached state and returns fresh defaults.
        std::fs::remove_file(&path).unwrap();
        let (absent, err) = load_state(&path);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(absent["band_rows"], json!({}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn driver_pushed_rows_cache_unchanged_follow_appends_and_reset_on_truncate_or_rotate() {
        /// Upper bound on thread read bytes for unchanged or single-line append passes.
        const DELTA_READ_BOUND_BYTES: u64 = 64 * 1024;
        /// Initial row count large enough that a full re-read clearly exceeds `DELTA_READ_BOUND_BYTES`.
        const INITIAL_ROWS: usize = 2_000;

        let dir = std::env::temp_dir().join(format!("meter-runs-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let runs = dir.join("land_runs.jsonl");
        let make_row = |i: usize| -> String {
            let tip = format!("{:040x}", i + 1);
            let base = format!("{:040x}", i + 10_001);
            let main = format!("{:040x}", i + 20_001);
            json!({
                "ts": "2026-12-18T12:00:00Z",
                "outcome": "pushed",
                "tip": tip,
                "base": base,
                "detail": main,
                "seat": "seat-a"
            })
            .to_string()
        };
        let mut initial = String::new();
        for i in 0..INITIAL_ROWS {
            initial.push_str(&make_row(i));
            initial.push('\n');
        }
        std::fs::write(&runs, &initial).unwrap();

        let (first, _) = driver_pushed_rows(&runs, 0.0).unwrap();
        assert_eq!(first.len(), INITIAL_ROWS);

        // Second pass on unchanged file hits stat-key cache without opening or reading the file.
        let b0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let (second, _) = driver_pushed_rows(&runs, 0.0).unwrap();
        let b1 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        assert_eq!(second.len(), INITIAL_ROWS);
        assert_eq!(second[0].tip, first[0].tip);
        assert!(
            b1.saturating_sub(b0) < DELTA_READ_BOUND_BYTES,
            "unchanged pass must not re-read ledger: delta={}",
            b1.saturating_sub(b0)
        );

        // Appending one row reads only the appended tail bytes incrementally.
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&runs).unwrap();
        writeln!(f, "{}", make_row(INITIAL_ROWS)).unwrap();
        drop(f);
        let b2 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let (third, _) = driver_pushed_rows(&runs, 0.0).unwrap();
        let b3 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        assert_eq!(third.len(), INITIAL_ROWS + 1);
        assert!(
            b3.saturating_sub(b2) < DELTA_READ_BOUND_BYTES,
            "append pass must read only the new tail: delta={}",
            b3.saturating_sub(b2)
        );

        // Truncation resets and re-reads cleanly.
        std::fs::write(&runs, format!("{}\n", make_row(99_001))).unwrap();
        let (truncated, _) = driver_pushed_rows(&runs, 0.0).unwrap();
        assert_eq!(truncated.len(), 1);
        assert_eq!(truncated[0].tip, format!("{:040x}", 99_002));

        // Rotation / atomic replacement (new inode) resets and re-reads cleanly.
        let tmp = dir.join("land_runs.jsonl.new");
        std::fs::write(&tmp, format!("{}\n{}\n", make_row(88_001), make_row(88_002))).unwrap();
        std::fs::rename(&tmp, &runs).unwrap();
        let (rotated, _) = driver_pushed_rows(&runs, 0.0).unwrap();
        assert_eq!(rotated.len(), 2);
        assert_eq!(rotated[0].tip, format!("{:040x}", 88_002));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sample_release_lag_caches_unchanged_follow_state_and_refreshes_on_update() {
        /// Upper bound on thread read bytes for a cached follow-state hit.
        const CACHE_HIT_READ_BOUND_BYTES: u64 = 16 * 1024;
        /// Padding size large enough that an uncached re-read clearly exceeds `CACHE_HIT_READ_BOUND_BYTES`.
        const PAD_LEN: usize = 128 * 1024;

        let dir = std::env::temp_dir().join(format!("meter-follow-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let follow = dir.join("follow-state.json");
        let pad = "x".repeat(PAD_LEN);
        std::fs::write(
            &follow,
            json!({"lag": {"at": 1_700_000_100.0, "age_s": 120.0}, "pad": pad}).to_string(),
        )
        .unwrap();

        let mut state = Map::new();
        assert!(sample_release_lag(&mut state, &follow, 1_700_000_000.0).is_none());
        assert_eq!(lag_ring(&state), vec![(1_700_000_100.0, 2.0)]);

        let b0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        assert!(sample_release_lag(&mut state, &follow, 1_700_000_000.0).is_none());
        let b1 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        assert!(
            b1.saturating_sub(b0) < CACHE_HIT_READ_BOUND_BYTES,
            "unchanged follow-state must hit cache: delta={}",
            b1.saturating_sub(b0)
        );

        // Replacing follow-state with a newer reading invalidates the cache and appends the new sample.
        let tmp = dir.join("follow-state.json.tmp");
        std::fs::write(
            &tmp,
            json!({"lag": {"at": 1_700_000_200.0, "age_s": 300.0}}).to_string(),
        )
        .unwrap();
        std::fs::rename(&tmp, &follow).unwrap();
        assert!(sample_release_lag(&mut state, &follow, 1_700_000_000.0).is_none());
        assert_eq!(lag_ring(&state), vec![(1_700_000_100.0, 2.0), (1_700_000_200.0, 5.0)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_to_main_extends_incrementally_across_sliding_floor_and_older_fork_base_and_falls_back_on_rewind() {
        use std::io::Write;
        use std::process::Command;
        use std::sync::Arc;

        const HISTORY_MOVES: usize = 30;
        const SLIDE_DROP: usize = 5;
        const FORK_INDEX: usize = 10;
        const REWIND_PARENT: usize = 24;
        const START_AT: i64 = 1_700_000_000;
        const STEP_S: i64 = 120;

        let dir = std::env::temp_dir().join(format!(
            "meter-sliding-floor-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        let sh = |cwd: &Path, line: &str| -> String {
            let ran = Command::new("sh")
                .args(["-c", line])
                .current_dir(cwd)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
                .env("GIT_COMMITTER_NAME", "tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
                .output()
                .unwrap();
            assert!(ran.status.success(), "{line}: {}", String::from_utf8_lossy(&ran.stderr));
            String::from_utf8_lossy(&ran.stdout).trim().to_owned()
        };
        let iso = |at: i64| -> String {
            let (y, mo, d) = fleetd_infra::time::civil_from_days(at.div_euclid(86400));
            let s = at.rem_euclid(86400);
            format!("{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}Z", s / 3600, s % 3600 / 60, s % 60)
        };
        let make_row = |at: i64, lane: &str, tip: &str, base: &str, main: &str| -> String {
            json!({
                "ts": iso(at),
                "outcome": "pushed",
                "lane": lane,
                "tip": tip,
                "base": base,
                "detail": main
            })
            .to_string()
        };

        sh(&repo, "git init -q -b main .");
        let tree = sh(&repo, "git hash-object -t tree -w --stdin </dev/null");
        let commit = |t: i64, parents: &[&str], msg: &str| -> String {
            let mut p = String::new();
            for par in parents {
                p.push_str(" -p ");
                p.push_str(par);
            }
            sh(
                &repo,
                &format!(
                    "GIT_AUTHOR_DATE='{t} +0000' GIT_COMMITTER_DATE='{t} +0000' git commit-tree {tree}{p} -m '{msg}'"
                ),
            )
        };

        let floor0 = commit(START_AT, &[], "root");
        let mut mains = vec![floor0.clone()];
        let mut rows = Vec::new();
        for i in 1..=HISTORY_MOVES {
            let prev = mains[i - 1].clone();
            let lane_at = START_AT + (i as i64) * STEP_S - 45;
            let land_at = START_AT + (i as i64) * STEP_S;
            let tip = commit(lane_at, &[&prev], &format!("lane-{i}"));
            let merged = commit(land_at, &[&prev, &tip], &format!("merge-{i}"));
            mains.push(merged.clone());
            rows.push(make_row(land_at + 15, &format!("lane/m{i}"), &tip, &prev, &merged));
        }
        // Include a permanently unread row (like real train records) so `uncached_rows` stays non-empty.
        let gone = "e".repeat(40);
        rows.push(make_row(
            START_AT + (HISTORY_MOVES as i64) * STEP_S + 20,
            "lane/gone",
            &gone,
            &mains[HISTORY_MOVES - 1],
            &gone,
        ));
        let head30 = mains[HISTORY_MOVES].clone();
        sh(&repo, &format!("git update-ref refs/remotes/origin/main {head30}"));

        let runs = dir.join("land_runs.jsonl");
        std::fs::write(&runs, rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();

        let trace = dir.join("git-trace2.jsonl");
        let env: Arc<[(String, String)]> =
            vec![("GIT_TRACE2_EVENT".to_owned(), trace.to_string_lossy().into_owned())].into();
        let topo_logs = || -> Vec<String> {
            std::fs::read_to_string(&trace)
                .unwrap_or_default()
                .lines()
                .filter(|l| l.contains(r#""event":"start""#) && l.contains("--topo-order"))
                .map(str::to_owned)
                .collect()
        };

        // Pass 1 (cold): populates TRUNK_GRAPHS with floor = mains[0], head = mains[30].
        let (cold1, unread1) = git::with_env(&env, || {
            commit_to_main(&repo, &runs, 0.0, Some(("origin", "main", &head30)), 4, Duration::from_secs(10))
        })
        .unwrap();
        assert_eq!(cold1.len(), HISTORY_MOVES);
        assert_eq!(unread1, 1);
        let logs_after_1 = topo_logs().len();
        assert_eq!(logs_after_1, 1, "cold pass runs one full topo-order log");

        // Pass 2: slide oldest forward so rows 1..=SLIDE_DROP age out (first.base moves from
        // mains[0] to mains[SLIDE_DROP]!) AND push a new train whose row.base is an OLDER fork
        // base (mains[FORK_INDEX] != head30) plus a boundary row whose base predates the new floor.
        let new_tip = commit(
            START_AT + (HISTORY_MOVES as i64 + 1) * STEP_S - 60,
            &[&mains[FORK_INDEX]],
            "lane-31-older-fork",
        );
        let head31 = commit(
            START_AT + (HISTORY_MOVES as i64 + 1) * STEP_S,
            &[&head30, &new_tip],
            "merge-31",
        );
        sh(&repo, &format!("git update-ref refs/remotes/origin/main {head31}"));
        let boundary_tip = commit(
            START_AT + (HISTORY_MOVES as i64 + 1) * STEP_S - 30,
            &[&mains[2]],
            "boundary-pre-floor",
        );
        let mut f = std::fs::OpenOptions::new().append(true).open(&runs).unwrap();
        writeln!(
            f,
            "{}",
            make_row(
                START_AT + (HISTORY_MOVES as i64 + 1) * STEP_S + 15,
                "lane/m31",
                &new_tip,
                &mains[FORK_INDEX],
                &head31
            )
        )
        .unwrap();
        writeln!(
            f,
            "{}",
            make_row(
                START_AT + (HISTORY_MOVES as i64 + 1) * STEP_S + 20,
                "lane/boundary",
                &boundary_tip,
                &mains[2],
                &head31
            )
        )
        .unwrap();
        drop(f);

        let slid_oldest = (START_AT + ((SLIDE_DROP + 1) as i64) * STEP_S) as f64;
        let (warm2, unread2) = git::with_env(&env, || {
            commit_to_main(&repo, &runs, slid_oldest, Some(("origin", "main", &head31)), 4, Duration::from_secs(10))
        })
        .unwrap();
        let logs_after_2 = topo_logs();
        assert_eq!(logs_after_2.len(), logs_after_1 + 1, "exactly one incremental log on train push");
        let inc_log = logs_after_2.last().unwrap();
        assert!(
            inc_log.contains(&format!("^{head30}")),
            "sliding floor + older fork base must still take incremental ^prev_head log, not cold rescan: {inc_log}"
        );
        assert!(
            !inc_log.contains(&format!("{}..", mains[SLIDE_DROP])),
            "must not run cold floor..ref rescan when new floor is already on kept graph: {inc_log}"
        );

        // Compare incremental output byte-for-byte with a fresh cold TrunkGraph read of slid_floor..head31.
        let cold_graph = TrunkGraph::read(&repo, &mains[SLIDE_DROP], "refs/remotes/origin/main", &head31).unwrap();
        let (slid_rows, _) = driver_pushed_rows(&runs, slid_oldest).unwrap();
        let mut expected_samples = Vec::new();
        let mut expected_unread = 0usize;
        for row in &slid_rows {
            match cold_graph.first_at(row) {
                Some(t) => expected_samples.push((row.at, ((row.at - t) / 60.0).max(0.0))),
                None => expected_unread += 1,
            }
        }
        assert_eq!(warm2, expected_samples, "warm incremental result must match cold rescan exactly");
        assert_eq!(unread2, expected_unread, "warm unread count must match cold rescan exactly");

        // Prove in-memory `rebase_floor` drops pre-floor commits with 0 git calls and 100% exact parity.
        let mut compacted = TrunkGraph::read(&repo, &floor0, "refs/remotes/origin/main", &head31).unwrap();
        let before_nodes = compacted.nodes.len();
        assert!(compacted.rebase_floor(&mains[SLIDE_DROP]), "rebase_floor must succeed for on-main floor");
        assert_eq!(compacted.floor, mains[SLIDE_DROP]);
        assert!(compacted.nodes.len() < before_nodes, "compaction must prune pre-floor commits");
        for row in &slid_rows {
            assert_eq!(compacted.first_at(row), cold_graph.first_at(row), "compacted graph parity");
        }

        // Prove incremental log returned >5x fewer commits/bytes than a cold full-window log.
        let inc_out = git::run(
            &repo,
            &[
                "log",
                "--topo-order",
                "--format=%H %at %P",
                "refs/remotes/origin/main",
                &format!("^{head30}"),
                &format!("^{floor0}"),
            ],
            TRUNK_LOG_WAIT,
            &[],
        );
        let cold_out = git::run(
            &repo,
            &[
                "log",
                "--topo-order",
                "--format=%H %at %P",
                &format!("{}..refs/remotes/origin/main", mains[SLIDE_DROP]),
            ],
            TRUNK_LOG_WAIT,
            &[],
        );
        assert!(inc_out.ok() && cold_out.ok());
        assert!(
            cold_out.out.lines().count() > inc_out.out.lines().count() * 5,
            "incremental commit count ({}) must be >5x smaller than cold ({})",
            inc_out.out.lines().count(),
            cold_out.out.lines().count()
        );
        assert!(
            cold_out.out.len() > inc_out.out.len() * 5,
            "incremental log bytes ({}) must be >5x smaller than cold ({})",
            inc_out.out.len(),
            cold_out.out.len()
        );

        // Pass 3: force-push / rewind origin/main so prev_head (head31) is no longer an ancestor.
        let rewound_tip = commit(
            START_AT + (HISTORY_MOVES as i64 + 2) * STEP_S - 40,
            &[&mains[REWIND_PARENT]],
            "rewound-lane",
        );
        let rewound_head = commit(
            START_AT + (HISTORY_MOVES as i64 + 2) * STEP_S,
            &[&mains[REWIND_PARENT], &rewound_tip],
            "rewound-main",
        );
        sh(&repo, &format!("git update-ref refs/remotes/origin/main {rewound_head}"));
        let mut f = std::fs::OpenOptions::new().append(true).open(&runs).unwrap();
        writeln!(
            f,
            "{}",
            make_row(
                START_AT + (HISTORY_MOVES as i64 + 2) * STEP_S + 15,
                "lane/rewound",
                &rewound_tip,
                &mains[REWIND_PARENT],
                &rewound_head
            )
        )
        .unwrap();
        drop(f);
        let (after_rewind, _) = git::with_env(&env, || {
            commit_to_main(&repo, &runs, slid_oldest, Some(("origin", "main", &rewound_head)), 4, Duration::from_secs(10))
        })
        .unwrap();
        let rewound_cold = TrunkGraph::read(&repo, &mains[SLIDE_DROP], "refs/remotes/origin/main", &rewound_head).unwrap();
        let (rewind_rows, _) = driver_pushed_rows(&runs, slid_oldest).unwrap();
        let rewound_row = rewind_rows.last().unwrap();
        let expected_last = rewound_cold.first_at(rewound_row).map(|t| (rewound_row.at, ((rewound_row.at - t) / 60.0).max(0.0))).unwrap();
        assert_eq!(after_rewind.last().copied(), Some(expected_last), "rewind must fall back cleanly to cold read");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
