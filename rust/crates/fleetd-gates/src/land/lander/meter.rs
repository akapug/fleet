//! Duty 4's land meter: `fleet land meter [--json] [--days N] [--repo DIR]` and the pass the land service runs after
//! each applied land settles (gen3 fleetd/landmeter.py; DECISIONS 12-04, duty 4 records, design call A).
//!
//! What it reads, each its one writer's: the land record (`<fab home>/<project>/.state/landfast/land_runs.jsonl`, the
//! land service's alone) and the trunk's first-parent history read through the repository's long-lived git helpers. A
//! landed `land` row is one move of main landing one lane, a train's row names its lanes (`train.lanes`), each row's
//! `pushed` is its move and `rung_cpu_s` that move's gate cost; a first-parent commit no landed row names (and no landed
//! row's `base`..`pushed` range holds) is a move of its own and lands one lane. Every per-land figure divides by LANDED LANES,
//! never by moves of main (gen3 landed_lanes, task/13453: 12-03, 24 h held 150 moves and 205 landed lanes, so rung minutes
//! per move read a day of bigger trains as a 37% regression;
//! blackbox/04-gates-land-judge/gap-land-meter-per-landed-lane.json).
//!
//! What it keeps: `land-meter.json` beside the record, the band rows it filed per stage (the last
//! `land.meter.band_rows_kept`, gen3 BAND_ROWS_KEPT), its episode latches and the trunk cursor its close-from-trunk step
//! reads past (`trunk_cites`), nothing else; whether a row is open is read
//! through duty 8's task door each pass (`land::ports::TaskDoor`), never kept. A new episode of a stage whose filed row
//! is still open adds a line to that row and files nothing (gen3 456ff08bc642, task/13455;
//! blackbox/04-gates-land-judge/gap-land-meter-one-open-row-per-stage.json).
//!
//! THE BAND (gen3 Meter.band, owner directive 933341): each stage's last 24 h against the median of its own last
//! `land.meter.history_days` daily values. Each stage names the record it reads in its band's `reads`, and in its `why`
//! whenever it reads UNKNOWN (`STAGES`, `stage_reads`):
//! - push-tests rung minutes and rung CPU-seconds per landed lane read the land service's own record (gen3 reuse's rung_s
//!   and lane_shares of each move's rung_cpu_s);
//! - commit-to-main p50 reads the gen5 land driver's record (`release.gen5_follow.land_runs`, scripts/land, the setting the
//!   release follower reads): each pushed row is one landed lane, from its first authored commit to its `ts` (gen3 first_at);
//! - release lag reads the gen5 release follower's own reading (`<release.gen5_follow.estate_root>/follow-state.json`
//!   `lag`), one sample per reading kept in the meter's state (gen3 _band_record's lag ring), averaged per window;
//! - rung node wait reads the same record's pushed rows' gate jobs (scripts/land's ticket clock: preflight_job,
//!   pregate_job, train_job) against the clock pass's Fab job read (fabd's created and started per job);
//! - the trunk keeper's pass wall has no gen5 writer, and reads UNKNOWN naming the missing one, never a 0.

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
/// Explicit `fleet land meter` CLI calls still sweep on demand.
const DEAD_SEAT_SWEEP_CLOCK_INTERVAL_S: f64 = 1800.0;

/// Every whole `task/N` token in a commit message, each once, in the order written. The token rule is duty 8's own commit
/// proof (fleetd-tasks commitproof.rs `message_cites`, gen3 `_commit_message_cites`): split on anything but an
/// alphanumeric, `/`, `_` or `-`, so task/135 is never read out of task/1355 and the proof that runs on the write agrees.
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
    /// CLOSE FROM TRUNK (owner 12-12 05:35Z, ledger proposal point 3): a commit that reaches the trunk with a message naming
    /// `task/N` records `observed` on row N through duty 8's door, citing the commit, so the row's own proof door checks the
    /// commit is on the trunk and names it. The row stays open: one commit naming a row is evidence, not the row's done
    /// (12-12, task/13507 was reopened after a citation close). This pass is the clock's `pass:landmeter` and every
    /// `fleet land meter`: no timer of its own. Its cursor is the trunk head it last read (`trunk_cites.cursor` in
    /// `land-meter.json`); the first pass only sets it, so no history is replayed, and a cursor the trunk no longer holds
    /// restarts at the head. A row the door reads closed, or cannot read, is passed by; a refusal is said in the report and
    /// never retried (one observation per commit, never a rescan).
    fn trunk_cites(
        &self,
        where_: &Path,
        state: &mut Map<String, Value>,
        resolved_head: Option<(&str, &str, &str)>,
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
                let r = git::run(where_, &["rev-parse", "--verify", "-q", &trunk], Duration::from_secs(10), &[]);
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
        if !git::run(where_, &["merge-base", "--is-ancestor", &cursor, &head], Duration::from_secs(10), &[]).ok() {
            said.insert("why".into(), json!(format!("the cursor {} is not under {trunk}; restarted at its head", &cursor[..12])));
            return said;
        }
        let range = format!("{cursor}..{head}");
        let max = format!("--max-count={}", CITES_MAX_COMMITS + 1);
        let log = git::run(where_, &["log", &max, "--format=%H%x1f%B%x1e", &range], Duration::from_secs(30), &[]);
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
    /// `fleetd_tasks::handoff::dead_seat_sweep`: every open task row whose owner seat reads Gone or Archived is handed
    /// to its project lead through the bulk handoff, one notice per lead naming the reason. No latch and no cursor:
    /// the sweep is idempotent (a row already with its lead is not a dead seat's row), so the clock's `pass:landmeter`
    /// runs it on every pass (at start, on each land record row, every `land.meter.every_s`); a production front's land
    /// record turns over daily, so this reads as the daily sweep. Activation: the pass is duty 5's clock with NO land
    /// binding, so the sweep runs on this front's clock whether or not any land is bound here; `fleet land meter`
    /// itself is refused until the registry-bindings fix lands, and the sweep does not wait on it.
    ///
    /// A pass with no task door, or a door serving no sweep, says so and reports nothing. A pass that moved rows says
    /// what it moved; a pass that moved none reads `{"swept": true}` and is silent (the meter's report is read every
    /// day). The key is `swept`, not the keeper `ran` span's name: gen3_hotfix_05c5688a945c's tooth bans any
    /// non-comment `"ran"` line in this crate until the span is ported for real, and this report is unrelated to it.
    /// A fault (the record did not read, a write refused) is `why`, which the pass reports as errors.dead_seat_sweep.
    fn dead_seat_sweep(&self, at: f64, clock_pass: bool) -> Map<String, Value> {
        let mut said = Map::new();
        let Some(door) = self.tasks() else {
            said.insert("why".into(), json!("no task door is bound to this land meter"));
            return said;
        };
        if clock_pass {
            let last = *self.last_dead_sweep.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(prev) = last {
                if at >= prev && (at - prev) < DEAD_SEAT_SWEEP_CLOCK_INTERVAL_S {
                    said.insert("swept".into(), json!(true));
                    return said;
                }
            }
        }
        match door.sweep_dead_seats() {
            Err(why) => {
                said.insert("why".into(), json!(why));
            }
            Ok((0, _)) => {
                if clock_pass {
                    *self.last_dead_sweep.lock().unwrap_or_else(|p| p.into_inner()) = Some(at);
                }
                said.insert("swept".into(), json!(true));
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

/// One land in flight judged for lateness when `land.ready_cost.show` is off (gen3 landmeter.py `late`).
#[derive(Clone, Debug, PartialEq)]
pub struct LateFlight {
    pub lane: String,
    pub age_s: f64,
    pub expected_s: f64,
}

/// gen3 landmeter.py STATE_NAME, STATE_VERSION.
pub(crate) const STATE_NAME: &str = "land-meter.json";
/// The last pass's published report, beside the state (gen3 Meter.published, held in the resident's memory; here a file,
/// because the passes and their readers are separate processes): `{"v": 1, "at": <the pass>, "report": <its report>}`.
pub const REPORT_NAME: &str = "land-meter-report.json";
const STATE_VERSION: i64 = 1;
const DAY: f64 = 86400.0;
/// gen3 landmeter.py USAGE, for the arguments this meter takes.
pub(crate) const USAGE: &str = "usage: fleet land meter [--json] [--days N] [--repo DIR]\n  The land outcomes from the records that already exist: moves of main and landed lanes, push-tests rung minutes and rung CPU-seconds per landed lane, over 24 h and --days (default land.meter.retain_days), and each stage against its own band (land.meter.history_*). An outcome its records cannot give reads UNKNOWN with why.";
/// The rung-minutes stage (gen3 BAND_STAGES rung_min_per_land) and the rung-CPU stage (rung_cpu_s).
const RUNG_MIN: &str = "rung_min_per_land";
const RUNG_CPU: &str = "rung_cpu_s";
/// The commit-to-main stage (gen3 land_p50_min) and the release-lag stage (gen3 release_lag_min).
const LAND_P50: &str = "land_p50_min";
const RELEASE_LAG: &str = "release_lag_min";
/// The meter's own state key for the release-lag samples ([at, minutes], gen3 state["band"]["lag"]).
const LAG_KEY: &str = "release_lag";
/// The follower's state file in its estate (fleetd-release gen5follow.rs `follow-state.json`).
const FOLLOW_STATE: &str = "follow-state.json";
/// The two stages no gen5 writer keeps a record for: what each needs and which writer does not keep it.
/// The node-wait stage: each pushed gen5 row's gate jobs (scripts/land's ticket clock names them), their wait for a node.
const NODE_WAIT: &str = "node_wait_s";
const KEEPER_WALL_UNREAD: &str = "the trunk keeper's pass wall (a pass's start to its \
     publication): fleetd-gates keeper appends its verdict rows (<fab home>/<project>/.state/\
     trunk-keeper.verdicts.jsonl) with no pass_wall and an `at` equal to `published_at`, so no pass start is kept to measure from";
/// gen3 landmeter.py BAND_STAGES (key, label, unit), and for each stage no gen5 record gives, why. What each read stage
/// reads is `stage_reads`.
const STAGES: [(&str, &str, &str, Option<&str>); 6] = [
    // The gen5 land driver's record (release.gen5_follow.land_runs): a pushed row's lane, first authored commit to `ts`.
    (LAND_P50, "commit-to-main p50", "min", None),
    // The land service's record (landfast/land_runs.jsonl): push and requalify seconds over landed lanes.
    (RUNG_MIN, "push-tests rung minutes per landed lane", "min", None),
    // The gen5 land driver's record (release.gen5_follow.land_runs): each pushed row's named gate jobs (preflight_job,
    // pregate_job, train_job), each job's created to started as fabd keeps it (the clock pass's Fab job read).
    (NODE_WAIT, "rung node wait p50", "s", None),
    // The land service's record (landfast/land_runs.jsonl): each landed row's rung_cpu_s, shared by its lanes.
    (RUNG_CPU, "rung CPU-seconds per landed lane", "s", None),
    // The release follower's reading (<estate>/follow-state.json lag.age_s), sampled into the meter's state.
    (RELEASE_LAG, "release lag behind main", "min", None),
    ("keeper_wall_min", "trunk keeper pass wall", "min", Some(KEEPER_WALL_UNREAD)),
];

/// The meter's settings (gen3 fleetd/defaults.d/landmeter.json keys and defaults; gen5's own keys are named here).
#[derive(Clone, Debug)]
pub(crate) struct MeterSettings {
    /// `land.meter.retain_days` (gen3, 7): the longest window and the oldest record day the band reads.
    pub retain_days: i64,
    /// `land.meter.history_days` (gen3, 7): the daily values a stage's band is the median of.
    pub history_days: i64,
    /// `land.meter.history_rise_pct` (gen3, 50): how far over its median a stage reads regressed.
    pub history_rise_pct: f64,
    /// `land.meter.history_min_days` (gen3, 3): days of history under which the band reads UNKNOWN.
    pub history_min_days: usize,
    /// `land.meter.history_min_samples` (gen3, 3): samples under which a window's value reads UNKNOWN.
    pub history_min_samples: usize,
    /// `land.meter.auto_revert_keys` (gen3, []): settings an episode may revert as a timed dose.
    pub auto_revert_keys: Vec<String>,
    /// `land.meter.fix_due_h` (gen3, 4), `land.meter.fix_priority` (gen3, P1), `land.meter.fix_project` (gen3, fleet): what
    /// an episode's row asks.
    pub fix_due_h: i64,
    pub fix_priority: String,
    pub fix_project: String,
    /// `land.meter.seat` (gen3, ""): the seat an episode's row is owned by (gen3 `_page_seat`); empty names no owner.
    pub seat: String,
    /// `land.late.heal_recheck_s` (gen3, 600): how long a refused filing or close is retried before the latch moves on.
    pub heal_recheck_s: f64,
    /// `land.meter.band_rows_kept` (gen5, 8: gen3 landmeter.py BAND_ROWS_KEPT): the rows remembered per stage.
    pub band_rows_kept: usize,
    /// `land.target.slack_x` (gen3, 1.5): multiple of expected time past which a land in flight posts late when ready_cost is off.
    pub slack_x: f64,
    /// `land.target.p50_min` (gen3, 5) and `land.red_minutes_cap_per_day` (gen3, 30): the report's targets (gen3 report
    /// `targets`, landmeter.py:1339), which its readers draw against.
    pub target_p50_min: i64,
    pub red_min_per_day: i64,
}

impl Default for MeterSettings {
    fn default() -> Self {
        MeterSettings {
            retain_days: 7,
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
            slack_x: 1.5,
            target_p50_min: 5,
            red_min_per_day: 30,
        }
    }
}

impl MeterSettings {
    /// The fab home's host override (`<fab home>/_global/settings.json`) at `at`, each key within its law, else its default
    /// (the land settings' own read, lander.rs Settings::load).
    pub(crate) fn read(fab_home: &Path, at: f64) -> MeterSettings {
        let mut s = MeterSettings::default();
        // fail-open-allow: gen3 land/pushhook/settings.py get, as lander.rs Settings::load reads it: an override that is absent or does not read is every default, and a default is a named setting value, never a missing one
        let doc = super::cached_override_doc(fab_home).unwrap_or_default();
        let int = |key: &str, min: i64, max: i64| over(&doc, key, at).and_then(Value::as_i64).filter(|n| (min..=max).contains(n));
        let text = |key: &str| over(&doc, key, at).and_then(Value::as_str).filter(|t| !t.trim().is_empty()).map(str::to_owned);
        if let Some(n) = int("land.meter.retain_days", 1, 90) {
            s.retain_days = n;
        }
        if let Some(n) = int("land.meter.history_days", 1, 90) {
            s.history_days = n;
        }
        if let Some(x) = over(&doc, "land.meter.history_rise_pct", at).and_then(Value::as_f64).filter(|x| (1.0..=10000.0).contains(x)) {
            s.history_rise_pct = x;
        }
        if let Some(n) = int("land.meter.history_min_days", 1, 90) {
            s.history_min_days = n as usize;
        }
        if let Some(n) = int("land.meter.history_min_samples", 1, 10000) {
            s.history_min_samples = n as usize;
        }
        if let Some(keys) = over(&doc, "land.meter.auto_revert_keys", at).and_then(Value::as_array) {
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
        if let Some(x) = over(&doc, "land.target.slack_x", at).and_then(Value::as_f64).filter(|x| (1.0..=100.0).contains(x)) {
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

/// One train row of the land record, as the width replay reads it (gen3 landmeter.py train_widths over the station
/// ledger's train records): the driver's name, the width its first (only) ride composed, and its outcome with a
/// budget-ended refusal read as `refused:budget` (gen3 pushtrain.BUDGET).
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
type Followed<T> = (Tail, Vec<T>, StatKey);

/// Each land record's applied land rows, read once and followed by offset (`fleetd_infra::tail::Tail`): a pass reads only
/// the rows appended since the one before; a record replaced, cut short, or rewritten in place at the same length is read
/// afresh (12-12 22:35Z on the hub: the clock's pass:landmeter read the 84 MB ~/.fab/fleet-rebuild record whole every
/// pass, 826 MB in 10 passes; 12-13 census: a same-length in-place rewrite left the tail's cursor on the stale rows).
static FOLLOWED: Mutex<BTreeMap<PathBuf, Followed<LandRow>>> = Mutex::new(BTreeMap::new());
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

static FOLLOWED_REUSE: Mutex<BTreeMap<PathBuf, Followed<ReuseRow>>> = Mutex::new(BTreeMap::new());

/// Parsed pushed rows of `release.gen5_follow.land_runs`, followed by offset and stat key.
static FOLLOWED_GEN5_RUNS: Mutex<BTreeMap<PathBuf, Followed<PushedRow>>> = Mutex::new(BTreeMap::new());

/// Memoized `commit_to_main` output keyed by `(repo_dir, trunk_head_oid, runs_path, runs_stat_key, oldest_sec)`
/// so passes where neither the trunk ref nor `land_runs.jsonl` moved run 0 `git log` subprocesses.
type CommitToMainKey = (PathBuf, String, PathBuf, (u64, u64, u64, i128, i128), i64);
type CommitToMainVal = (Vec<(f64, f64)>, usize);
static COMMIT_TO_MAIN_CACHE: Mutex<BTreeMap<CommitToMainKey, CommitToMainVal>> = Mutex::new(BTreeMap::new());
const COMMIT_TO_MAIN_CACHE_MAX: usize = 32;
/// Immutable per-land `first_at` epoch keyed by `(base, main, tip)` so advancing `origin/main` by 1 land only
/// walks the new commits (`prev_head..head_oid`) instead of running a 7-day 8,000+ commit `git log`.
type CommitToMainRowKey = (String, String, String);
static COMMIT_TO_MAIN_ROWS: Mutex<BTreeMap<CommitToMainRowKey, Option<f64>>> = Mutex::new(BTreeMap::new());
const COMMIT_TO_MAIN_ROWS_MAX: usize = 4_096;
static COMMIT_TO_MAIN_HEAD: Mutex<BTreeMap<PathBuf, String>> = Mutex::new(BTreeMap::new());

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
    let r = Reading::new("gates.meter.followed_gen5_runs", "land/lander/meter.rs:FOLLOWED_GEN5_RUNS", "FOLLOWED_MAX")
        .bound(FOLLOWED_MAX);
    out.push(match peek(&FOLLOWED_GEN5_RUNS) {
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
    let r = Reading::new("gates.meter.commit_to_main_head", "land/lander/meter.rs:COMMIT_TO_MAIN_HEAD", "COMMIT_TO_MAIN_CACHE_MAX")
        .bound(COMMIT_TO_MAIN_CACHE_MAX);
    out.push(match peek(&COMMIT_TO_MAIN_HEAD) {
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
fn land_rows<'a>(followed: &'a mut BTreeMap<PathBuf, Followed<LandRow>>, ledger: &Path) -> std::io::Result<&'a [LandRow]> {
    let Some(now) = fleetd_infra::tail::stat_key(ledger)? else {
        followed.remove(ledger);
        return Ok(&[]);
    };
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

/// What one pass read: the moves and pushes, why the trunk did not read and why the land record did not, if either; the
/// gen5 stages' samples and why each did not read; and what each stage reads (`stage_reads`).
#[derive(Default)]
struct Records {
    moves: Vec<Move>,
    pushes: Vec<Push>,
    rung_logs: Vec<(f64, String)>,
    trains: Vec<TrainSeen>,
    trunk_fault: Option<String>,
    record_fault: Option<String>,
    /// LAND_P50's samples: (landed at, minutes from the lane's first authored commit), from the gen5 land record.
    commit_to_main: Vec<(f64, f64)>,
    /// Why the gen5 land record gave LAND_P50 no sample, when it did not read.
    commit_fault: Option<String>,
    /// RELEASE_LAG's samples: (the follower's reading time, minutes), as the meter's state keeps them.
    lag: Vec<(f64, f64)>,
    /// Why this pass took no release-lag sample.
    lag_fault: Option<String>,
    /// NODE_WAIT's samples: (landed at, seconds its named gate jobs waited for a node), from the gen5 land record.
    node_wait: Vec<(f64, f64)>,
    /// Why the gen5 land record gave NODE_WAIT no sample, when it did not.
    node_wait_fault: Option<String>,
    /// What each read stage reads, said in its band.
    reads: BTreeMap<&'static str, String>,
}

/// gen3 landmeter.py median: the mean of the two middle values of an even count; None for none.
fn median(xs: &[f64]) -> Option<f64> {
    let mut xs: Vec<f64> = xs.iter().copied().filter(|x| x.is_finite()).collect();
    if xs.is_empty() {
        return None;
    }
    xs.sort_by(|a, b| a.total_cmp(b));
    let mid = xs.len() / 2;
    Some(if xs.len() % 2 == 1 { xs[mid] } else { (xs[mid - 1] + xs[mid]) / 2.0 })
}

/// gen3 landmeter.py _pct: the q-quantile by nearest rank; None for none.
fn pct(xs: &[f64], q: f64) -> Option<f64> {
    let mut xs: Vec<f64> = xs.iter().copied().filter(|x| x.is_finite()).collect();
    if xs.is_empty() {
        return None;
    }
    xs.sort_by(|a, b| a.total_cmp(b));
    let rank = q * (xs.len() - 1) as f64;
    // Gen3's p50 rounds ties to even (two jobs: the shorter one). Keep the existing CPU p90 ranking.
    let i = if q == 0.5 { rank.round_ties_even() } else { rank.round() };
    Some(xs[(i as usize).min(xs.len() - 1)])
}

/// gen3 landmeter.py day_of: the UTC day number of a moment.
fn day_of(at: f64) -> i64 {
    (at / DAY).floor() as i64
}

/// gen3 fleetd/pk.py clock_day_hm: `MM-DD HH:MMZ` of a UTC moment.
fn clock_day_hm(at: f64) -> String {
    let secs = at.floor() as i64;
    let (_, m, d) = fleetd_infra::time::civil_from_days(secs.div_euclid(86400));
    let rest = secs.rem_euclid(86400);
    format!("{m:02}-{d:02} {:02}:{:02}Z", rest / 3600, rest % 3600 / 60)
}

/// gen3 landmeter.py _v: a band value with its unit, `?` for none, one decimal under 10.
fn value_said(value: Option<f64>, unit: &str) -> String {
    match value {
        None => "?".into(),
        Some(v) if v.abs() < 10.0 => format!("{v:.1} {unit}"),
        Some(v) => format!("{v:.0} {unit}"),
    }
}

/// gen3 landmeter.py band_words: one phrase for a band reading.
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

/// The lanes a landed row landed: a train's named lanes, else its one lane (gen3 landed_lanes: at least 1).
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

    /// The meter's pass at `at` over the project of `where_` (gen3 Meter.refresh then heal's band half): read the records,
    /// step each band episode through duty 8's task door, keep the state, and return the report. Run by duty 5's clock
    /// (`pass:landmeter`, fleetd-gates watch.rs: at start, on each land the run record takes, every `land.meter.every_s`)
    /// and on each `fleet land meter`; idempotent per episode (a latch posted is never stepped again). A failure to read or keep is in the report, never the caller's failure.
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
        let conf = MeterSettings::read(&self.fab_home, at);
        let days = days.unwrap_or(conf.retain_days);
        let today = day_of(at);
        let oldest = (today - conf.history_days).min(day_of(at - days as f64 * DAY)) as f64 * DAY;
        let dir = self.state_dir(&root);
        let state_path = dir.join(STATE_NAME);
        let (mut state, state_fault) = load_state(&state_path);
        let before = state.clone();
        // Resolve trunk declaration and head OID ONCE via the persistent Repo helper (zero redundant .git/config or
        // `git rev-parse` subprocess spawns across unnamed_moves, gen5_records, commit_to_main, and trunk_cites).
        let trunk_resolved: Option<(String, String, String)> = trunk_of(where_).ok().and_then(|(remote, branch)| {
            let repo_dir = checkout_root(where_).unwrap_or_else(|| where_.to_owned());
            let reference = format!("refs/remotes/{remote}/{branch}");
            let head = self.repo(&repo_dir).resolve_commit(&reference).ok().flatten()?;
            is_oid(&head).then_some((remote, branch, head))
        });
        let resolved_ref = trunk_resolved.as_ref().map(|(r, b, h)| (r.as_str(), b.as_str(), h.as_str()));
        let mut records = self.meter_records(where_, &dir.join(LEDGER), oldest);
        let lag_keep = (today - conf.history_days).min(day_of(at - conf.retain_days as f64 * DAY)) as f64 * DAY;
        self.gen5_records(&mut records, &mut state, where_, &dir, (oldest, lag_keep), (resolved_ref, jobs));
        let band = band(&records, &conf, at);
        let mut steps = Vec::new();
        for (stage, got) in &band {
            if let Some(said) = self.band_step(&mut state, stage, got, &conf, at) {
                steps.push(said);
            }
        }
        let cites = self.trunk_cites(where_, &mut state, resolved_ref);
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
            if let Err(e) = kept {
                errors.insert("state".into(), json!(format!("{}: {e}", state_path.display())));
            }
        }
        let mut windows = Map::new();
        for (name, start) in [("24h".to_owned(), at - DAY), (format!("{days}d"), at - days as f64 * DAY)] {
            windows.insert(name, Value::Object(window(&records, start, at)));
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
                        let r = git::run(Path::new(p), a, Duration::from_secs(30), &[]);
                        if r.ok() { Ok(r.out) } else { Err(r.err) }
                    },
                    spec,
                ));
            }
            // Lazy trunk read: spends 0 git if land state didn't read or 0 ready tips exist (gen3 e222e0319175).
            let mut trunk_head: Option<Option<String>> = None;
            let mut on_main = |tip: &str| -> bool {
                let head = trunk_head.get_or_insert_with(|| {
                    let (remote, branch) = trunk_of(where_).unwrap_or_else(|_| ("origin".into(), "main".into()));
                    let r = git::run(where_, &["rev-parse", "--verify", "-q", &format!("refs/remotes/{remote}/{branch}")], Duration::from_secs(10), &[]);
                    let sha = git::py_strip(&r.out);
                    (r.ok() && !sha.is_empty()).then(|| sha.to_owned())
                });
                let Some(head) = head.as_deref() else { return false };
                git::run(where_, &["merge-base", "--is-ancestor", tip, head], Duration::from_secs(10), &[]).ok()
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
        // gen3 landmeter.py train_widths (d999f995edb7): the newest train rows replayed through the same cap rule the
        // driver holds (lander/width.rs budget_caps), the cap in force when each composed beside its outcome, BREACHED
        // when one composed wider — the growth 12-05's 27->39 showed no line.
        let s = self.settings();
        out.insert(
            "train_width".into(),
            Value::Object(train_widths(&records, s.train_budget_width_floor, s.train_budget_regrow)),
        );
        // gen3 Meter.publish (landmeter.py:845): the pass's own span is handed to every reader, who reads it and never
        // rebuilds it; another span is an explicit walk, never published (landmeter.py:4365).
        if days == conf.retain_days {
            if let Err(why) = publish(&dir, &out, at) {
                if let Some(errors) = out.get_mut("errors").and_then(Value::as_object_mut) {
                    errors.insert("published".into(), json!(why));
                }
            }
        }
        out
    }

    /// Late-land rows for flights exceeding `land.target.slack_x * expected_s` (gen3 landmeter.py `late`).
    /// When `land.ready_cost.show` is on (default), ready cost replaces the late-land row and 0 rows are emitted;
    /// off restores the late-land row.
    pub fn meter_late(&self, _where_: &Path, at: f64, flying: &[LateFlight]) -> Vec<String> {
        let (show_ready, _, _) = readycost::read_config(&self.fleet_home, &self.fab_home, at);
        if show_ready {
            return Vec::new();
        }
        let conf = MeterSettings::read(&self.fab_home, at);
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

    /// The gen5 stages' records into `records` (and what every read stage reads): the land driver's record for LAND_P50 and
    /// the release follower's reading for RELEASE_LAG, both where the fleet catalog's `release.gen5_follow.*` keys put them
    /// (the follower's own read, fleetd-front tick.rs release_follow_gen5), and only for the project the follower follows
    /// (`release.gen5_follow.repo`): those records name no repository, so another project's meter reads none of them.
    /// The release-lag reading is kept once per reading in `state` from `lag_keep` on (gen3 _band_record's ring).
    fn gen5_follow_paths(&self) -> (PathBuf, PathBuf, PathBuf) {
        let global = self.fleet_home.join("_global");
        let g_stat = super::stat_no_follow(&global.join("settings.json")).ok().flatten();
        let f_stat = super::stat_no_follow(&self.fab_home.join("_global").join("settings.json")).ok().flatten();
        {
            let guard = self.gen5_follow.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((gs, fs, runs, follow, followed)) = guard.as_ref() {
                if *gs == g_stat && *fs == f_stat {
                    return (runs.clone(), follow.clone(), followed.clone());
                }
            }
        }
        use fleetd_store::settings::{catalog::Catalog, products::Product};
        let fleet = Product::fleet(&global, Some(&self.fab_home), Catalog::shipped_fleet());
        let path = |key: &str| expand(&fleet.lookup(key, None).and_then(|(v, _)| v.as_str().map(str::to_owned)).unwrap_or_default(), &global);
        let runs = path("release.gen5_follow.land_runs");
        let follow = path("release.gen5_follow.estate_root").join(FOLLOW_STATE);
        let followed = path("release.gen5_follow.repo");
        *self.gen5_follow.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((g_stat, f_stat, runs.clone(), follow.clone(), followed.clone()));
        (runs, follow, followed)
    }

    // The record's own inputs, each one a distinct source the meter must name in `reads`; grouping them would hide
    // which source a reading came from. Same shape as the rest of this module's readers.
    #[allow(clippy::too_many_arguments)]
    fn gen5_records(
        &self,
        records: &mut Records,
        state: &mut Map<String, Value>,
        where_: &Path,
        dir: &Path,
        (oldest, lag_keep): (f64, f64),
        (resolved_head, jobs): (TrunkHead<'_>, Option<&[ProofJob]>),
    ) {
        let (runs, follow, followed) = self.gen5_follow_paths();
        let ledger = dir.join(LEDGER);
        let trunk = match resolved_head {
            Some((r, b, _)) => format!("refs/remotes/{r}/{b}"),
            None => trunk_of(where_).map_or_else(|_| "the trunk".to_owned(), |(r, b)| format!("refs/remotes/{r}/{b}")),
        };
        records.reads.insert(
            LAND_P50,
            format!("the land driver's record {} (release.gen5_follow.land_runs): each pushed row's lane, its first authored commit to its ts, over {trunk}", runs.display()),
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
                "the land and release records follow release.gen5_follow.repo {}, another project than this meter's {}",
                followed.display(),
                root.display()
            );
            records.commit_fault = Some(why.clone());
            records.node_wait_fault = Some(why.clone());
            records.lag_fault = Some(why);
            return;
        }
        match commit_to_main(where_, &runs, oldest, resolved_head) {
            Ok((samples, unread)) => {
                if samples.is_empty() && unread > 0 {
                    records.commit_fault = Some(format!("{trunk} holds the commits of none of {unread} pushed row(s) of {}", runs.display()));
                }
                records.commit_to_main = samples;
            }
            Err(why) => records.commit_fault = Some(why),
        }
        match (jobs, gen5_pushed_rows(&runs, oldest)) {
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
            // gen3 landmeter.py train_widths reads the newest TRAIN_LOOKBACK train records whatever the window: every
            // train row is kept (the replay bounds itself to the lookback), a member's own land row is no train.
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

    /// One pass of a stage's band episode (gen3 heal's band half, _band_step, _band_file, _band_close) -> what it did, if
    /// anything. A stage over its band opens an episode (its latch) and files, once: a stage whose filed row still reads open
    /// gets a line on that row instead. A stage back inside its band closes the episode's row; an UNKNOWN stage holds it.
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
                // gen3 _band_step's first sight: a lone allowlisted settings write is dosed back before a row is filed.
                // The land service has no settings door, so a configured allowlist doses nothing and says so.
                if !conf.auto_revert_keys.is_empty() {
                    latch.insert("dose_fault".into(), json!("no settings door is bound to the land service; nothing was reverted"));
                }
                let said = self.band_file(state, stage, got, &mut latch, conf, at);
                set_latch(state, stage, latch);
                Some(said)
            }
            (Some(true), Some(Value::Object(mut latch))) if !latch.contains_key("posted") => {
                // THE CURE THAT MISSED (gen3 eccac68243d2 / fleetd/framecard.py): if a timed revert dose did not
                // bring the stage back inside its band, attach CURE: + FRAME: before filing the episode's row.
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

    /// gen3 _band_file: the episode's row, once. ONE OPEN ROW PER STAGE (12-03, task/13455, 13457, 13458: three rows for one
    /// rung-CPU regression in 30 min): the newest row this meter filed for the stage that duty 8 reads open or active takes
    /// a line and no row is filed; else one row, its cause `land-meter-band/<stage>/<episode start>` (a retry files nothing
    /// new), kept among the stage's band rows. A filing the door refuses is retried until `land.late.heal_recheck_s` has
    /// passed; with no door bound the episode says so and files nothing.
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
        // gen3 _band_file's request, built once and kept on the latch, so a retry sends the same words under the same event id.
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

/// The meter's own state, or a fresh one and why the kept one did not read (gen3 Meter._load: a state that does not read
/// is started over, never the pass's failure). A latch of a version this meter does not know is dropped with it.
fn load_state(path: &Path) -> (Map<String, Value>, Option<String>) {
    let fresh = || {
        let mut m = Map::new();
        m.insert("v".into(), json!(STATE_VERSION));
        m.insert("band_rows".into(), json!({}));
        m.insert("latches".into(), json!({}));
        m
    };
    match fleetd_infra::fs::read_regular(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (fresh(), None),
        Err(e) => (fresh(), Some(format!("{}: {e}", path.display()))),
        Ok(raw) => match serde_json::from_slice::<Value>(&raw) {
            Ok(Value::Object(mut m)) if fleetd_infra::json::py_eq_int(m.get("v"), STATE_VERSION) => {
                m.entry("band_rows").or_insert_with(|| json!({}));
                m.entry("latches").or_insert_with(|| json!({}));
                // Only what the meter owns is kept (DECISIONS 12-04 call A (2)).
                m.retain(|k, _| matches!(k.as_str(), "v" | "band_rows" | "latches" | CITES_KEY | LAG_KEY | "trunk_obs_daily"));
                (m, None)
            }
            _ => (fresh(), Some(format!("{} does not read as a version {STATE_VERSION} land meter state; started over", path.display()))),
        },
    }
}

/// Publish one pass's report beside the meter's state (gen3 Meter.publish): replaced whole, so a reader reads the last pass
/// or the one before it, never half of one.
fn publish(dir: &Path, report: &Map<String, Value>, at: f64) -> Result<(), String> {
    let path = dir.join(REPORT_NAME);
    let doc = json!({"v": STATE_VERSION, "at": at, "report": report});
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    fleetd_infra::fs::replace_atomic(&path, fleetd_infra::pyjson::dumps_value(&doc, None, true).as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The last published report in a project's land state dir (gen3 Meter.latest: a reader's read, no walk): None before the
/// first pass published one; Err names a file that is there and does not read as one.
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

/// gen3 landmeter.py lane_shares: one sample per landed lane, each move's rung CPU-seconds shared evenly by the lanes it
/// landed; a move whose CPU did not read gives none.
fn lane_shares(moves: &[&Move]) -> Vec<f64> {
    moves
        .iter()
        .filter_map(|m| m.rung_cpu_s.map(|c| (c, m.lanes.max(1))))
        .flat_map(|(c, n)| std::iter::repeat_n(c / n as f64, n))
        .collect()
}

/// gen3 `expand` (fleetd-front tick.rs's, the follower's read of these keys): `{global}` the global dir, `{fleet}` its
/// parent, `~` the home.
fn expand(raw: &str, global: &Path) -> PathBuf {
    let fleet = global.parent().unwrap_or(global);
    let text = raw.replace("{global}", &global.to_string_lossy()).replace("{fleet}", &fleet.to_string_lossy());
    match (text.strip_prefix('~'), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => PathBuf::from(format!("{}{rest}", home.to_string_lossy())),
        _ => PathBuf::from(text),
    }
}

/// One pushed row of the gen5 land record (scripts/land): when it landed, the lane's tip, main before it and main after it.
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

fn pushed_row(line: &str) -> Option<PushedRow> {
    let Value::Object(row) = serde_json::from_str::<Value>(line).ok()? else { return None };
    if row.get("outcome").and_then(Value::as_str) != Some("pushed") {
        return None;
    }
    let oid = |k: &str| row.get(k).and_then(Value::as_str).filter(|s| is_oid(s)).map(str::to_owned);
    let at = row
        .get("ts")
        .and_then(Value::as_str)
        .and_then(|ts| ts.get(..19))
        .and_then(|ts| fleetd_infra::time::UtcTimestamp::parse_iso_utc(&format!("{ts}Z")))
        .map(|u| u.as_unix_f64());
    let jobs = ["preflight_job", "pregate_job", "train_job"]
        .iter()
        .filter_map(|k| row.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned))
        .collect();
    let seat = row.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    match (at, oid("tip"), oid("base"), oid("detail")) {
        (Some(at), Some(tip), Some(base), Some(main)) => Some(PushedRow { at, tip, base, main, jobs, seat }),
        _ => None,
    }
}

fn gen5_pushed_rows(runs: &Path, oldest: f64) -> Result<(Vec<PushedRow>, StatKey), String> {
    let now = match fleetd_infra::tail::stat_key(runs) {
        Ok(Some(k)) => k,
        Ok(None) => {
            FOLLOWED_GEN5_RUNS.lock().unwrap_or_else(|p| p.into_inner()).remove(runs);
            return Err(format!("{} does not exist: no land driver run has written it", runs.display()));
        }
        Err(e) => return Err(format!("{}: {e}", runs.display())),
    };
    let mut followed = FOLLOWED_GEN5_RUNS.lock().unwrap_or_else(|p| p.into_inner());
    if !followed.contains_key(runs) {
        while followed.len() >= FOLLOWED_MAX {
            let Some(first) = followed.keys().next().cloned() else { break };
            followed.remove(&first);
        }
    }
    reset_if_rewritten_in_place(&mut followed, runs, now);
    let (tail, all, key) = followed
        .entry(runs.to_path_buf())
        .or_insert_with(|| (Tail::new(runs), Vec::new(), now));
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
            all.clear();
        }
        if delta.bytes.is_empty() {
            break;
        }
        for line in String::from_utf8_lossy(&delta.bytes).lines() {
            if let Some(row) = pushed_row(line) {
                all.push(row);
            }
        }
    }
    let rows: Vec<PushedRow> = all.iter().filter(|r| r.at >= oldest).cloned().collect();
    Ok((rows, now))
}

/// The pushes that reached `repo`'s trunk since `since`, newest first, as gen3 land/landrow.py wrote one `lands.jsonl` row
/// for each: `{sha, ts, by}`, the trunk it left, when, and the seat that queued it (null when no record names one). gen5
/// writes no `lands.jsonl`: both its land records hold the pushes, the land service's `landed` rows and, when
/// `release.gen5_follow.repo` names this project, the land driver's `pushed` rows; a push both hold, or a train's tickets
/// share, is one. Err, naming the file, when a record this project's lands go to does not answer: never no lands.
pub fn trunk_lands(repo: &Path, fleet_home: &Path, fab_home: &Path, since: f64) -> Result<Vec<Value>, String> {
    let root = project_root(repo);
    let ledger = super::state_dir_path(fab_home, fleet_home, &root).join(LEDGER);
    let mut lands: HashMap<String, (f64, Option<String>)> = HashMap::new();
    let driver = crate::watch::lands::gen5_runs_path(&ledger, &root, fleet_home, fab_home);
    if let Some(runs) = &driver {
        for row in gen5_pushed_rows(runs, since)?.0 {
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

/// LAND_P50's samples (gen3 stage_reading land_p50_min over each land's `first_at`, landmeter.py:742): each `pushed` row of
/// the gen5 land record at `runs` (scripts/land: `ts`, the lane's `tip`, main before it `base`, main after it `detail`)
/// since `oldest` is one landed lane, its minutes from the oldest author time among the commits its tip brought to main
/// to its `ts`. One `git log` of the trunk from the oldest row's base reads every commit those lands brought; a commit
/// arrived with the first first-parent move of main that reaches it, so a lane's own commits are those its tip reaches that
/// arrived after its `base` and by its `detail` (main merged into the lane arrived earlier and is not its own).
/// -> (samples, pushed rows whose commits the trunk does not hold), or why the record or the trunk did not read.
fn commit_to_main(
    where_: &Path,
    runs: &Path,
    oldest: f64,
    resolved_head: Option<(&str, &str, &str)>,
) -> Result<(Vec<(f64, f64)>, usize), String> {
    let (rows, runs_key) = gen5_pushed_rows(runs, oldest)?;
    let Some(first) = rows.iter().min_by(|a, b| a.at.total_cmp(&b.at)) else { return Ok((Vec::new(), 0)) };
    let dir = checkout_root(where_).unwrap_or_else(|| where_.to_owned());
    let (reference, head_oid, head_ok) = match resolved_head {
        Some((r, b, h)) if is_oid(h) => (format!("refs/remotes/{r}/{b}"), h.to_owned(), true),
        _ => {
            let (remote, branch) = trunk_of(where_)?;
            let reference = format!("refs/remotes/{remote}/{branch}");
            let head_ran = git::run(&dir, &["rev-parse", "--verify", "-q", &reference], Duration::from_secs(10), &[]);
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
            oldest.floor() as i64,
        )
    });
    if let Some(ref ck) = cache_key {
        if let Some(hit) = COMMIT_TO_MAIN_CACHE.lock().unwrap_or_else(|p| p.into_inner()).get(ck).cloned() {
            return Ok(hit);
        }
    }

    // Incremental fast path when `origin/main` advanced cleanly from `prev_head` and all older rows already have
    // cached immutable `(base, main, tip) -> first_at` entries: walk ONLY `prev_head..{reference}` (~2-10 commits)
    // instead of the full 7-day `first.base..{reference}` (~8,000+ commits, ~1 MiB).
    let prev_head = head_ok
        .then(|| COMMIT_TO_MAIN_HEAD.lock().unwrap_or_else(|p| p.into_inner()).get(&dir).cloned())
        .flatten();
    let mut cached_hits = Vec::new();
    let mut uncached_rows = Vec::new();
    if prev_head.is_some() {
        let row_cache = COMMIT_TO_MAIN_ROWS.lock().unwrap_or_else(|p| p.into_inner());
        for (idx, row) in rows.iter().enumerate() {
            let rk = (row.base.clone(), row.main.clone(), row.tip.clone());
            if let Some(&hit) = row_cache.get(&rk) {
                cached_hits.push((idx, hit));
            } else {
                uncached_rows.push((idx, row));
            }
        }
    }
    let incremental_base = prev_head.as_deref().filter(|prev| {
        !cached_hits.is_empty()
            && !uncached_rows.is_empty()
            && uncached_rows
                .iter()
                .min_by(|a, b| a.1.at.total_cmp(&b.1.at))
                .is_some_and(|(_, r)| r.base == *prev)
    });

    let compute_log = |floor_base: &str, targets: &[&PushedRow]| -> Result<Vec<Option<f64>>, String> {
        let range = format!("{floor_base}..{reference}");
        let ran = git::run(&dir, &["log", "--topo-order", "--format=%H %at %P", &range], Duration::from_secs(60), &[]);
        if !ran.ok() {
            return Err(format!("git log {range}: {}", ran.said(300)));
        }
        // Each commit: its author time and parents, by index; the first line of a one-tip topo-order log is the tip.
        let mut index: HashMap<&str, usize> = HashMap::new();
        let mut nodes: Vec<(i64, Vec<&str>)> = Vec::new();
        for line in ran.out.lines() {
            let mut words = line.split(' ');
            let (Some(oid), Some(Ok(t))) = (words.next(), words.next().map(str::parse::<i64>)) else { continue };
            if is_oid(oid) {
                index.insert(oid, nodes.len());
                nodes.push((t, words.filter(|p| is_oid(p)).collect()));
            }
        }
        let mut chain = Vec::new();
        let mut step = (!nodes.is_empty()).then_some(0usize);
        while let Some(i) = step {
            chain.push(i);
            step = nodes[i].1.first().and_then(|p| index.get(p)).copied();
        }
        chain.reverse();
        const UNSEEN: usize = usize::MAX;
        let mut arrival = vec![UNSEEN; nodes.len()];
        let mut position: HashMap<usize, usize> = HashMap::new();
        for (k, &m) in chain.iter().enumerate() {
            position.insert(m, k);
            let mut stack = vec![m];
            while let Some(n) = stack.pop() {
                if arrival[n] != UNSEEN {
                    continue;
                }
                arrival[n] = k;
                stack.extend(nodes[n].1.iter().filter_map(|p| index.get(p).copied()).filter(|&j| arrival[j] == UNSEEN));
            }
        }
        let on_main = |oid: &str| index.get(oid).and_then(|i| position.get(i)).copied();
        let mut out = Vec::with_capacity(targets.len());
        for row in targets {
            // The floor base sits before the first move in `range`.
            let base = if row.base == floor_base { Some(-1) } else { on_main(&row.base).map(|k| k as i64) };
            let (Some(base), Some(main), Some(&tip)) = (base, on_main(&row.main), index.get(row.tip.as_str())) else {
                out.push(None);
                continue;
            };
            let (mut first_at, mut seen, mut stack) = (None::<i64>, HashSet::new(), vec![tip]);
            while let Some(n) = stack.pop() {
                let k = arrival[n];
                if !seen.insert(n) || k == UNSEEN || k as i64 <= base || k > main {
                    continue;
                }
                first_at = Some(first_at.map_or(nodes[n].0, |f| f.min(nodes[n].0)));
                stack.extend(nodes[n].1.iter().filter_map(|p| index.get(p).copied()));
            }
            out.push(first_at.map(|t| t as f64));
        }
        Ok(out)
    };

    let (samples, unread) = if let Some(inc_base) = incremental_base {
        let targets: Vec<&PushedRow> = uncached_rows.iter().map(|(_, r)| *r).collect();
        match compute_log(inc_base, &targets) {
            Ok(fresh) if fresh.iter().any(Option::is_some) => {
                let mut by_idx: Vec<Option<f64>> = vec![None; rows.len()];
                for (idx, hit) in cached_hits {
                    by_idx[idx] = hit;
                }
                {
                    let mut row_cache = COMMIT_TO_MAIN_ROWS.lock().unwrap_or_else(|p| p.into_inner());
                    for ((idx, row), val) in uncached_rows.into_iter().zip(fresh) {
                        by_idx[idx] = val;
                        if val.is_some() {
                            if row_cache.len() >= COMMIT_TO_MAIN_ROWS_MAX {
                                row_cache.clear();
                            }
                            row_cache.insert((row.base.clone(), row.main.clone(), row.tip.clone()), val);
                        }
                    }
                }
                let (mut samples, mut unread) = (Vec::new(), 0usize);
                for (row, first_at) in rows.iter().zip(by_idx) {
                    match first_at {
                        Some(t) => samples.push((row.at, ((row.at - t) / 60.0).max(0.0))),
                        None => unread += 1,
                    }
                }
                (samples, unread)
            }
            _ => {
                let all_refs: Vec<&PushedRow> = rows.iter().collect();
                let res = compute_log(&first.base, &all_refs)?;
                let mut row_cache = COMMIT_TO_MAIN_ROWS.lock().unwrap_or_else(|p| p.into_inner());
                let (mut samples, mut unread) = (Vec::new(), 0usize);
                for (row, first_at) in rows.iter().zip(res) {
                    if first_at.is_some() {
                        if row_cache.len() >= COMMIT_TO_MAIN_ROWS_MAX {
                            row_cache.clear();
                        }
                        row_cache.insert((row.base.clone(), row.main.clone(), row.tip.clone()), first_at);
                    }
                    match first_at {
                        Some(t) => samples.push((row.at, ((row.at - t) / 60.0).max(0.0))),
                        None => unread += 1,
                    }
                }
                (samples, unread)
            }
        }
    } else {
        let all_refs: Vec<&PushedRow> = rows.iter().collect();
        let res = compute_log(&first.base, &all_refs)?;
        let mut row_cache = COMMIT_TO_MAIN_ROWS.lock().unwrap_or_else(|p| p.into_inner());
        let (mut samples, mut unread) = (Vec::new(), 0usize);
        for (row, first_at) in rows.iter().zip(res) {
            if first_at.is_some() {
                if row_cache.len() >= COMMIT_TO_MAIN_ROWS_MAX {
                    row_cache.clear();
                }
                row_cache.insert((row.base.clone(), row.main.clone(), row.tip.clone()), first_at);
            }
            match first_at {
                Some(t) => samples.push((row.at, ((row.at - t) / 60.0).max(0.0))),
                None => unread += 1,
            }
        }
        (samples, unread)
    };
    if head_ok {
        let mut heads = COMMIT_TO_MAIN_HEAD.lock().unwrap_or_else(|p| p.into_inner());
        if heads.len() >= COMMIT_TO_MAIN_CACHE_MAX && !heads.contains_key(&dir) {
            heads.clear();
        }
        heads.insert(dir, head_oid);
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

/// RELEASE_LAG's sample this pass (gen3 _band_record's lag ring): the release follower's last reading (`follow`'s `lag`,
/// fleetd-release gen5follow.rs release_lag: `age_s`, how long the oldest main commit the live release does not hold has
/// waited, at its `at`), kept in `state` once per reading, the ring cut to `keep`. -> why no sample was taken.
fn sample_release_lag(state: &mut Map<String, Value>, follow: &Path, keep: f64) -> Option<String> {
    let mut ring: Vec<Value> = state.get(LAG_KEY).and_then(Value::as_array).cloned().unwrap_or_default();
    ring.retain(|s| s.get(0).and_then(Value::as_f64).is_some_and(|at| at >= keep) && s.get(1).and_then(Value::as_f64).is_some());
    let fault = match fleetd_infra::fs::read_regular(follow) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(format!("{} does not exist: the release follower has kept no reading", follow.display())),
        Err(e) => Some(format!("{}: {e}", follow.display())),
        Ok(raw) => match serde_json::from_slice::<Value>(&raw).ok().and_then(|d| d.get("lag").cloned()) {
            None => Some(format!("{} holds no release-lag reading (lag)", follow.display())),
            Some(lag) if lag.get("state").and_then(Value::as_str) == Some("UNKNOWN") => Some(format!(
                "the release follower's last reading ({}) is UNKNOWN: {}",
                follow.display(),
                lag.get("why").and_then(Value::as_str).unwrap_or("")
            )),
            Some(lag) => match (lag.get("at").and_then(Value::as_f64), lag.get("age_s").and_then(Value::as_f64)) {
                (Some(at), Some(age)) if at.is_finite() && age.is_finite() && age >= 0.0 => {
                    if at >= keep && !ring.iter().any(|s| s.get(0).and_then(Value::as_f64) == Some(at)) {
                        ring.push(json!([at, age / 60.0]));
                    }
                    None
                }
                _ => Some(format!("the release follower's last reading ({}) carries no at and age_s", follow.display())),
            },
        },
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

/// gen3 stage_reading for the stages the records give: (value, samples) over [start, end); value None under `min` samples.
/// LAND_P50 is the median of its samples, RELEASE_LAG their mean (gen3: the mean of the lag the passes sampled).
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

/// gen3 Meter.band: each stage's current 24 h reading against its own band, the median of its daily values over the last
/// `land.meter.history_days` whole UTC days the retained records cover, times (1 + rise/100). `regressed` is None (UNKNOWN,
/// with `why`) under the history or sample floors, or over a band of 0.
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

/// gen3 landmeter.py train_widths (d999f995edb7): the newest `last` (6) land trains of the record, each driver's width,
/// its outcome and the width cap in force when it composed (replayed from the record's own train rows through
/// lander/width.rs `budget_caps`, gen3 pushtrain.width_caps over the station ledger), with `breach` when it composed
/// wider than that cap; and the cap in force now. {"unknown": true, "why"} when the land record did not read.
fn train_widths(records: &Records, floor: u64, regrow: u64) -> Map<String, Value> {
    if let Some(fault) = &records.record_fault {
        let mut out = Map::new();
        out.insert("unknown".into(), json!(true));
        out.insert("why".into(), json!(fault));
        return out;
    }
    // gen3 station.trains(TRAIN_LOOKBACK): the newest lookback train rows, oldest first for the replay.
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

/// gen3 landmeter.py train_width_line: `train width:` each recent driver's width, its outcome and the cap in force when
/// it composed; BREACHED when one composed wider than its cap.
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

/// The report as lines (gen3 landmeter.py lines, for what this meter reads).
/// A kept report's lines, for a reader outside this module (`fleet q landmeter`): the same lines `fleet land meter` prints.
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

/// gen3 landmeter.py + fleetd-landmeter render.rs (a290fa67cc8d): format one top-module entry.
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

/// gen3 landmeter.py `build_seconds` (a290fa67cc8d): `{module: cargo_s}` of `rustbuild:` lines strictly BEFORE the first
/// `PUSH-LOOP ` line. Returns None when no `PUSH-LOOP ` line exists (a tail cut past the prelude). Reused builds do not match.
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

/// gen3 landmeter.py `module_seconds`: `(seconds, runs)` per module from `PUSH-END <rc> <secs> <module>` lines.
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

/// Top modules by summed wall + prelude cargo builds over `[start, end)` (gen3 a290fa67cc8d).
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
pub(crate) fn record_rung(common: &Path, row: &Value) -> Result<(), String> {
    let path = common.join(REUSE_COUNTER);
    let _guard = super::conflict::latch_lock(&path, Duration::from_secs(1))?;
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

fn reuse_rows<'a>(followed: &'a mut BTreeMap<PathBuf, Followed<ReuseRow>>, path: &Path) -> std::io::Result<&'a [ReuseRow]> {
    let Some(now) = fleetd_infra::tail::stat_key(path)? else {
        followed.remove(path);
        return Ok(&[]);
    };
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

/// gen3 landmeter.py `reuse` + `rerun_faults`: read `<common_gitdir(train_root)>/fleet-push-reuse.jsonl`
/// (one push counter per project, whichever clone ran), incrementally by offset (`FOLLOWED_REUSE`), measure cone reuse
/// per landed lane (d588608ef45b), and forgive up to `main_debt` of `untested` reruns on clean merges (28a982626d39,
/// 39ab07292fee).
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
    fn median_and_clock_read_as_gen3_reads_them() {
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
}
