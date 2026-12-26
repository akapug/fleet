//! The land pass: `pass:landmeter`, every `land.meter.every_s`, and `fleet land meter [--json] [--repo DIR]`. It
//! counts no landing: `fleet q lands` reads those from the landing engine's log. Its jobs: a commit that names a
//! task is said on the task's row (`trunk_cites`), rows of gone seats go to their lead (`dead_seat_sweep`), the
//! release lag against its own band files its row (`band_step`), and the published report's time is what `fleet
//! landproj --status` reads.

use super::git::{self, is_oid, Repo};
use super::ports::{Filing, TaskDoor};
use super::shared::{
    announce_exit, cached_override_doc, checkout_root, now, over, project_identity, project_root, shell_quote,
    stat_no_follow, state_dir_path, trunk_of, Answer, RC_USAGE,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use fleetd_infra::tail::StatKey;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type ReleaseFollowCache = (Option<StatKey>, Option<StatKey>, PathBuf, PathBuf);

/// The resident land meter: folds trunk task citations, dead-seat sweeps, and the release-lag band,
/// keeping its state (`land-meter.json`) and published report (`land-meter-report.json`) under the project's state dir.
pub struct Meter {
    fleet_home: PathBuf,
    fab_home: PathBuf,
    tasks: Option<Arc<dyn TaskDoor>>,
    repos: Mutex<HashMap<PathBuf, Arc<Repo>>>,
    /// One land meter pass at a time: its state file has one writer, this service.
    meter_turn: Mutex<()>,
    /// Last successful dead-seat sweep epoch on the resident clock pass (`meter_pass_clock`), so the 2-minute meter tick
    /// does not walk `/proc` + full seat verdicts every 120 s while CLI `fleet land meter` still sweeps on demand.
    last_dead_sweep: Mutex<Option<f64>>,
    /// Stat-keyed memo of the two `release.follow.*` paths (`follow`, `followed`) so `release_records`
    /// avoids cloning `Catalog::shipped_fleet()` and re-reading both `settings.json` files every pass.
    release_follow: Mutex<Option<ReleaseFollowCache>>,
}

impl Meter {
    pub fn new(fleet_home: &Path, fab_home: &Path) -> Meter {
        Meter {
            fleet_home: fleet_home.to_owned(),
            fab_home: fab_home.to_owned(),
            tasks: None,
            repos: Mutex::new(HashMap::new()),
            meter_turn: Mutex::new(()),
            last_dead_sweep: Mutex::new(None),
            release_follow: Mutex::new(None),
        }
    }

    pub fn with_tasks(mut self, tasks: Arc<dyn TaskDoor>) -> Meter {
        self.tasks = Some(tasks);
        self
    }

    pub(crate) fn set_tasks(&mut self, tasks: Arc<dyn TaskDoor>) {
        self.tasks = Some(tasks);
    }

    fn tasks(&self) -> Option<&Arc<dyn TaskDoor>> {
        self.tasks.as_ref()
    }

    fn state_dir(&self, root: &Path) -> PathBuf {
        state_dir_path(&self.fab_home, &self.fleet_home, root)
    }

    fn repo(&self, dir: &Path) -> Arc<Repo> {
        let mut held = self.repos.lock().unwrap_or_else(|p| p.into_inner());
        Arc::clone(held.entry(dir.to_owned()).or_insert_with(|| Arc::new(Repo::new(dir))))
    }
}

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

/// Whether a commit message is a real revert (git's own `Revert "..."` or the landing door's `take out`),
/// never a bring-back (`Reapply "..."`, `Revert "Revert ..."`, or a squashed/landed change that carries
/// `This reverts commit` only to undo an earlier take-out).
fn is_revert(message: &str) -> bool {
    let subject = message.lines().next().unwrap_or_default();
    if subject.starts_with("Reapply ") || subject.starts_with("Revert \"Revert ") {
        return false;
    }
    if let Some(row) = message.lines().rev().find_map(|l| l.strip_prefix("Land-Record: ")) {
        if let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(row) {
            return rec.get("undoes").is_some_and(|v| !v.is_null());
        }
    }
    let revert_subject = subject.starts_with("Revert ")
        || subject.starts_with("take out ")
        || subject.starts_with("take out:");
    revert_subject && message.lines().any(|l| l.starts_with("This reverts commit "))
}

impl Meter {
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
        let mut named: Vec<(String, &str, bool)> = Vec::new();
        for (sha, message) in &commits {
            let revert = is_revert(message);
            for id in task_tokens(message) {
                match named.iter_mut().find(|(seen, ..)| *seen == id) {
                    None => named.push((id, sha, revert)),
                    Some(kept) if revert && !kept.2 => *kept = (id, sha, true),
                    Some(_) => {}
                }
            }
        }
        let (mut observed, mut passed, mut refused) = (Vec::new(), Vec::new(), Vec::new());
        for (id, sha, revert) in named.into_iter().rev() {
            match door.state(&id).as_deref() {
                Some("open" | "active" | "late" | "met" | "orphaned") => {}
                other => {
                    passed.push(json!({"task": id, "sha": sha, "state": other}));
                    continue;
                }
            }
            let words = if revert { fleetd_tasks::REVERT_WORDS } else { " and its message names " };
            let evidence = format!("trunk: commit {sha} reached {remote}/{branch}{words}{id}");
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

impl Meter {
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

pub(crate) const STATE_NAME: &str = "land-meter.json";
pub const REPORT_NAME: &str = "land-meter-report.json";
const STATE_VERSION: i64 = 1;
const DAY: f64 = 86400.0;
pub(crate) const USAGE: &str = "usage: fleet land meter [--json] [--repo DIR]\n  Landings are counted by `fleet q lands`. This runs the land pass: task rows named by new commits on main, rows of gone seats, and the release lag against its own band (land.meter.history_*). What its records cannot give reads UNKNOWN with why.";
const RELEASE_LAG: &str = "release_lag_min";
const LAG_KEY: &str = "release_lag";
/// The follower's state file in its estate (fleetd-release release_follower.rs `follow-state.json`).
const FOLLOW_STATE: &str = "follow-state.json";
const FOLLOW_ROOT_KEY: &str = "release.follow.estate_root";
const FOLLOW_REPO_KEY: &str = "release.follow.repo";
const STAGES: [(&str, &str, &str); 1] = [
    // The release follower's reading (<estate>/follow-state.json lag.age_s), sampled into the meter's state.
    (RELEASE_LAG, "release lag behind main", "min"),
];

#[derive(Clone, Debug)]
pub(crate) struct MeterSettings {
    pub retain_days: i64,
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
    pub git_probe_s: u64,
    pub git_read_s: u64,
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
            git_probe_s: 10,
            git_read_s: 30,
        }
    }
}

impl MeterSettings {
    /// The host overrides at `at`, each key within its law, else its default (the land settings' own read,
    /// lander.rs Settings::load). Every `land.meter.*`/`land.late.*`/`land.target.*`/`land.red_minutes_cap_per_day`
    /// key is fleet-cataloged, so its override lives in the fleet home's settings.json and is read first; the fab
    /// home's doc answers what the fleet doc does not name. Only
    /// `land.read.deadline_s` is fab-cataloged and reads the fab doc alone.
    pub(crate) fn read(fleet_home: &Path, fab_home: &Path, at: f64) -> MeterSettings {
        let mut s = MeterSettings::default();
        let fleet_doc = cached_override_doc(fleet_home).unwrap_or_default();
        let fab_doc = cached_override_doc(fab_home).unwrap_or_default();
        let pick = |key: &str| over(&fleet_doc, key, at).or_else(|| over(&fab_doc, key, at));
        let int = |key: &str, min: i64, max: i64| pick(key).and_then(Value::as_i64).filter(|n| (min..=max).contains(n));
        let text = |key: &str| pick(key).and_then(Value::as_str).filter(|t| !t.trim().is_empty()).map(str::to_owned);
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
        if let Some(n) = int("land.meter.git_probe_s", 1, 600) {
            s.git_probe_s = n as u64;
        }
        if let Some(n) = int("land.meter.git_read_s", 1, 3600) {
            s.git_read_s = n as u64;
        }
        s
    }
}

/// Records followed at once; past it the oldest-named is dropped and read afresh when next asked.
const FOLLOWED_MAX: usize = 64;

/// Parsed meter state (`land-meter.json`) cached by `(path, StatKey)` so unchanged passes read 0 bytes from disk.
type StateCacheEntry = (StatKey, Map<String, Value>);
static STATE_CACHE: Mutex<BTreeMap<PathBuf, StateCacheEntry>> = Mutex::new(BTreeMap::new());
/// Parsed release-lag reading from `follow-state.json` cached by `(path, StatKey)` so unchanged passes read 0 bytes.
type FollowLagCacheEntry = (StatKey, Result<(f64, f64), String>);
static FOLLOW_STATE_CACHE: Mutex<BTreeMap<PathBuf, FollowLagCacheEntry>> = Mutex::new(BTreeMap::new());

pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{peek, Reading};
    let mut out = Vec::new();
    let r = Reading::new("gates.meter.state_cache", "land/meter.rs:STATE_CACHE", "FOLLOWED_MAX")
        .bound(FOLLOWED_MAX);
    out.push(match peek(&STATE_CACHE) {
        Ok(m) => r.entries(m.len()),
        Err(why) => r.skipped(why),
    });
    let r = Reading::new("gates.meter.follow_state_cache", "land/meter.rs:FOLLOW_STATE_CACHE", "FOLLOWED_MAX")
        .bound(FOLLOWED_MAX);
    out.push(match peek(&FOLLOW_STATE_CACHE) {
        Ok(m) => r.entries(m.len()),
        Err(why) => r.skipped(why),
    });
    out
}

#[derive(Default)]
struct Records {
    /// RELEASE_LAG's samples: (the follower's reading time, minutes), as the meter's state keeps them.
    lag: Vec<(f64, f64)>,
    /// Why this pass took no release-lag sample.
    lag_fault: Option<String>,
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

/// Parsed `fleet land meter` arguments before any repository or filesystem effects.
pub(crate) enum MeterArgs {
    Help,
    Run { where_: PathBuf, json_out: bool },
}

pub(crate) fn parse_args(args: &[String], cwd: &Path, spelling: &str) -> Result<MeterArgs, Answer> {
    let (mut json_out, mut repo) = (false, None::<String>);
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match (a, args.get(i + 1)) {
            ("--json", _) => json_out = true,
            ("--repo", Some(r)) => {
                repo = Some(r.clone());
                i += 1;
            }
            ("-h" | "--help", _) => return Ok(MeterArgs::Help),
            _ => {
                let mut out = Answer::default();
                out.notes.push(format!("{spelling} meter: unknown or incomplete argument {}\n{USAGE}", shell_quote(a)));
                out.notes.push(announce_exit(RC_USAGE, spelling));
                out.rc = RC_USAGE;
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
    Ok(MeterArgs::Run { where_, json_out })
}

impl Meter {
    /// One `fleet land meter` call's words after `meter`, answered: the pass (`meter_pass`), then its report.
    pub fn meter(&self, args: &[String], cwd: &Path, spelling: &str) -> Answer {
        match parse_args(args, cwd, spelling) {
            Err(out) => out,
            Ok(MeterArgs::Help) => Answer { lines: vec![USAGE.into()], ..Answer::default() },
            Ok(MeterArgs::Run { where_, json_out }) => {
                let mut out = Answer::default();
                let at = now();
                let report = self.meter_pass(&where_, at);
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
    pub fn meter_kept(&self, measured: &Path, json_out: bool) -> Answer {
        let dir = self.state_dir(&project_root(measured));
        let path = dir.join(REPORT_NAME);
        let mut out = Answer::default();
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

    pub(crate) fn meter_pass(&self, where_: &Path, at: f64) -> Map<String, Value> {
        self.meter_pass_inner(where_, at, false)
    }

    /// Resident clock pass (`timer:pass:landmeter`): identical to `meter_pass`, except the daily dead-seat sweep runs
    /// on its bounded `DEAD_SEAT_SWEEP_CLOCK_INTERVAL_S` cadence instead of walking `/proc` every 2 minutes.
    pub(crate) fn meter_pass_clock(&self, where_: &Path, at: f64) -> Map<String, Value> {
        self.meter_pass_inner(where_, at, true)
    }

    fn meter_pass_inner(&self, where_: &Path, at: f64, clock_pass: bool) -> Map<String, Value> {
        let _one = self.meter_turn.lock().unwrap_or_else(|p| p.into_inner());
        let root = project_root(where_);
        let conf = MeterSettings::read(&self.fleet_home, &self.fab_home, at);
        let today = day_of(at);
        let dir = self.state_dir(&root);
        let state_path = dir.join(STATE_NAME);
        let (mut state, state_fault) = load_state(&state_path);
        let before = state.clone();
        // Resolve trunk declaration and head OID ONCE via the persistent Repo helper (zero redundant .git/config or
        // `git rev-parse` subprocess spawns across a pass).
        let trunk_resolved: Option<(String, String, String)> = trunk_of(where_).ok().and_then(|(remote, branch)| {
            let repo_dir = checkout_root(where_).unwrap_or_else(|| where_.to_owned());
            let reference = format!("refs/remotes/{remote}/{branch}");
            let head = self.repo(&repo_dir).resolve_commit(&reference).ok().flatten()?;
            is_oid(&head).then_some((remote, branch, head))
        });
        let resolved_ref = trunk_resolved.as_ref().map(|(r, b, h)| (r.as_str(), b.as_str(), h.as_str()));
        let mut records = Records::default();
        let lag_keep = (today - conf.history_days).min(day_of(at - conf.retain_days as f64 * DAY)) as f64 * DAY;
        self.release_records(&mut records, &mut state, where_, &dir, lag_keep);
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
                Ok(()) => match stat_no_follow(&state_path) {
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
        let mut out = Map::new();
        out.insert("now".into(), json!(at));
        out.insert("repo".into(), json!(root.to_string_lossy()));
        out.insert("errors".into(), Value::Object(errors));
        out.insert("band".into(), Value::Object(band.into_iter().map(|(k, v)| (k, Value::Object(v))).collect()));
        out.insert("band_steps".into(), json!(steps));
        out.insert("trunk_cites".into(), Value::Object(cites));
        out.insert("dead_seat_sweep".into(), Value::Object(sweep));
        out.insert("trunk_obs_daily".into(), Value::Object(obs_daily));
        if let Err(why) = publish(&dir, &out, at) {
            if let Some(errors) = out.get_mut("errors").and_then(Value::as_object_mut) {
                errors.insert("published".into(), json!(why));
            }
        }
        out
    }

    /// The follower's state file and the repository it follows, as the fleet catalog's `release.follow.*` keys name them.
    fn release_follow_paths(&self) -> (PathBuf, PathBuf) {
        let global = self.fleet_home.join("_global");
        let g_stat = stat_no_follow(&global.join("settings.json")).ok().flatten();
        let f_stat = stat_no_follow(&self.fab_home.join("_global").join("settings.json")).ok().flatten();
        {
            let guard = self.release_follow.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((gs, fs, follow, followed)) = guard.as_ref() {
                if *gs == g_stat && *fs == f_stat {
                    return (follow.clone(), followed.clone());
                }
            }
        }
        use fleetd_store::settings::{catalog::Catalog, products::Product};
        let fleet = Product::fleet(&global, Some(&self.fab_home), Catalog::shipped_fleet_arc());
        let path = |key: &str| expand(&fleet.lookup(key, None).and_then(|(v, _)| v.as_str().map(str::to_owned)).unwrap_or_default(), &global);
        let follow = path(FOLLOW_ROOT_KEY).join(FOLLOW_STATE);
        let followed = path(FOLLOW_REPO_KEY);
        *self.release_follow.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((g_stat, f_stat, follow.clone(), followed.clone()));
        (follow, followed)
    }

    /// What each read stage reads, and the release follower's reading for RELEASE_LAG, where the fleet catalog's `release.follow.*` keys put it and only for the project the follower follows: it names no repository, so another project's meter reads none of it.
    fn release_records(&self, records: &mut Records, state: &mut Map<String, Value>, where_: &Path, dir: &Path, lag_keep: f64) {
        let (follow, followed) = self.release_follow_paths();
        records.reads.insert(
            RELEASE_LAG,
            format!("the release follower's reading {} (lag.age_s at lag.at), one sample per reading kept in {}", follow.display(), dir.join(STATE_NAME).display()),
        );
        let root = project_root(where_);
        if project_identity(&project_root(&followed)) != project_identity(&root) {
            records.lag_fault = Some(format!("the release record follows {}, another project than this meter's {}", followed.display(), root.display()));
            return;
        }
        records.lag_fault = sample_release_lag(state, &follow, lag_keep);
        records.lag = lag_ring(state);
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
                "priority": conf.fix_priority, "project": conf.fix_project,
                "owner": fleetd_tasks::keeper_of(&self.fleet_home.join("_global"), None, &["rust/crates/fleetd-release"]).unwrap_or_else(|| conf.seat.clone()),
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
    let key = match stat_no_follow(path) {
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
                match stat_no_follow(path) {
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

fn expand(raw: &str, global: &Path) -> PathBuf {
    let fleet = global.parent().unwrap_or(global);
    let text = raw.replace("{global}", &global.to_string_lossy()).replace("{fleet}", &fleet.to_string_lossy());
    match (text.strip_prefix('~'), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => PathBuf::from(format!("{}{rest}", home.to_string_lossy())),
        _ => PathBuf::from(text),
    }
}

fn read_follow_lag(follow: &Path) -> Result<(f64, f64), String> {
    let key = match stat_no_follow(follow) {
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
    match stat_no_follow(follow) {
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
    if stage == RELEASE_LAG {
        let xs = within(&records.lag);
        return (if !xs.is_empty() && xs.len() >= min { Some(xs.iter().sum::<f64>() / xs.len() as f64) } else { None }, xs.len());
    }
    (None, 0)
}

fn band(records: &Records, conf: &MeterSettings, at: f64) -> BTreeMap<String, Map<String, Value>> {
    let today = day_of(at);
    let first = (day_of(at - conf.retain_days as f64 * DAY) + 1).max(today - conf.history_days);
    let mut out = BTreeMap::new();
    for (stage, label, unit) in STAGES {
        let mut got = Map::new();
        got.insert("label".into(), json!(label));
        got.insert("unit".into(), json!(unit));
        for k in ["base", "limit", "current", "regressed", "why"] {
            got.insert(k.into(), Value::Null);
        }
        got.insert("days".into(), json!(0));
        got.insert("samples".into(), json!(0));
        got.insert("reads".into(), json!(records.reads.get(stage)));
        let past: Vec<f64> = (first..today)
            .filter_map(|d| stage_reading(records, stage, d as f64 * DAY, (d + 1) as f64 * DAY, conf.history_min_samples).0)
            .collect();
        let (current, samples) = stage_reading(records, stage, at - DAY, at, conf.history_min_samples);
        got.insert("days".into(), json!(past.len()));
        got.insert("current".into(), json!(current));
        got.insert("samples".into(), json!(samples));
        // Why the stage has no current reading, when its record did not read (each stage's own record).
        let fault = match stage {
            RELEASE_LAG => records.lag_fault.as_ref().map(|f| format!("this pass took no release-lag sample: {f}")),
            _ => None,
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

pub fn lines(report: &Value) -> Vec<String> {
    report.as_object().map(report_lines).unwrap_or_default()
}

fn report_lines(rep: &Map<String, Value>) -> Vec<String> {
    let mut out = vec!["landings: `fleet q lands` counts them, from the landing engine's log".to_owned()];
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
    if let Some(errors) = rep.get("errors").and_then(Value::as_object).filter(|e| !e.is_empty()) {
        for (k, v) in errors {
            out.push(format!("UNKNOWN {k}: {}", v.as_str().unwrap_or("")));
        }
    }
    out
}

const REUSE_COUNTER: &str = "fleet-push-reuse.jsonl";
/// Poll interval for the append lock: well under the shortest wait bound any caller passes.
const LATCH_POLL: Duration = Duration::from_millis(10);

/// Exclusive flock on `<path>.lock` with a bounded wait.
fn latch_lock(path: &Path, bound: Duration) -> Result<fleetd_infra::fs::LockGuard, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let lock = PathBuf::from(format!("{}.lock", path.display()));
    fleetd_infra::fs::LockGuard::exclusive_until(&lock, std::time::Instant::now() + bound, LATCH_POLL)
        .map_err(|e| format!("{}: {e}", lock.display()))
}

/// One complete JSON line onto `path`, its lock already held. A torn tail is truncated before appending.
fn append_locked(path: &Path, row: &Value) -> Result<(), String> {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::unix::fs::OpenOptionsExt;
    let line = fleetd_infra::pyjson::dumps_value(row, None, true);
    fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().create(true).read(true).append(true).mode(0o600), true)
        .and_then(|mut f| {
            let meta = f.metadata()?;
            if !meta.is_file() {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
            }
            if meta.len() != 0 {
                let mut last = [0];
                f.seek(SeekFrom::End(-1))?;
                f.read_exact(&mut last)?;
                if last != *b"\n" {
                    let mut raw = Vec::new();
                    f.rewind()?;
                    f.read_to_end(&mut raw)?;
                    let complete = raw.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
                    f.set_len(complete as u64)?;
                }
            }
            f.write_all(format!("{line}\n").as_bytes())?;
            f.sync_data()
        })
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Append one rung's measurements, not a custody claim (`prior` belongs to lost pushes).
pub(crate) fn record_rung(common: &Path, row: &Value, wait: Duration) -> Result<(), String> {
    let path = common.join(REUSE_COUNTER);
    let _guard = latch_lock(&path, wait)?;
    append_locked(&path, row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_bounds_use_the_fleet_catalog_home_with_fab_fallback() {
        let root = std::env::temp_dir().join(format!("meter-git-bounds-{}", std::process::id()));
        let fleet = root.join("fleet");
        let fab = root.join("fab");
        for home in [&fleet, &fab] { std::fs::create_dir_all(home.join("_global")).unwrap(); }
        std::fs::write(fab.join("_global/settings.json"), r#"{"land.meter.git_probe_s":11,"land.meter.git_read_s":41}"#).unwrap();
        std::fs::write(fleet.join("_global/settings.json"), r#"{"land.meter.git_probe_s":17}"#).unwrap();
        let conf = MeterSettings::read(&fleet, &fab, 100.0);
        assert_eq!((conf.git_probe_s, conf.git_read_s), (17, 41));
        let _ = std::fs::remove_dir_all(root);
    }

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
    fn median_and_clock_say_their_known_values() {
        assert_eq!(median(&[100.0, 100.0, 100.0, 60.0]), Some(100.0));
        assert_eq!(median(&[300.0, 60.0]), Some(180.0));
        assert_eq!(median(&[]), None);
        assert_eq!(clock_day_hm(0.0), "01-01 00:00Z");
        assert_eq!(value_said(Some(2.44), "min"), "2.4 min");
        assert_eq!(value_said(Some(300.0), "s"), "300 s");
    }

    #[test]
    fn timed_revert_that_missed_carries_cure_and_frame_while_revert_that_held_carries_none() {
        use super::super::ports::TaskDoor;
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
        let meter = Meter::new(&dir, &dir).with_tasks(door.clone());
        let conf = MeterSettings::default();

        // 1. Timed revert that did NOT bring the stage back inside its band -> files row carrying CURE: + FRAME:.
        let mut state = Map::new();
        let mut latches = Map::new();
        latches.insert(
            RELEASE_LAG.into(),
            json!({
                "since": 1_765_000_000.0,
                "band": {"base": 2.0, "limit": 3.0, "current": 5.0, "days": 7},
                "dose": {"store": "fleet", "key": "release.follow.quiet_s", "to": 2}
            }),
        );
        state.insert("latches".into(), Value::Object(latches));
        let mut got_missed = Map::new();
        got_missed.insert("label".into(), json!("release lag behind main"));
        got_missed.insert("unit".into(), json!("min"));
        got_missed.insert("base".into(), json!(2.0));
        got_missed.insert("limit".into(), json!(3.0));
        got_missed.insert("current".into(), json!(4.6));
        got_missed.insert("days".into(), json!(7));
        got_missed.insert("regressed".into(), json!(true));

        let step_missed = meter.band_step(&mut state, RELEASE_LAG, &got_missed, &conf, 1_765_000_900.0);
        assert!(step_missed.is_some());
        let filings = door.filings.lock().unwrap();
        assert_eq!(filings.len(), 1);
        assert!(
            filings[0].note.contains("CURE: the timed revert of fleet release.follow.quiet_s -> 2 moved the release lag behind main from 5.0 min to 4.6 min (band limit 3.0 min): this cure moved the number less than its band: before a second cure, question the frame"),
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
            RELEASE_LAG.into(),
            json!({
                "since": 1_765_000_000.0,
                "band": {"base": 2.0, "limit": 3.0, "current": 5.0, "days": 7},
                "dose": {"store": "fleet", "key": "release.follow.quiet_s", "to": 2}
            }),
        );
        state_ok.insert("latches".into(), Value::Object(latches_ok));
        let mut got_held = got_missed.clone();
        got_held.insert("current".into(), json!(2.2));
        got_held.insert("regressed".into(), json!(false));
        let step_held = meter.band_step(&mut state_ok, RELEASE_LAG, &got_held, &conf, 1_765_000_900.0);
        assert!(step_held.as_deref().is_some_and(|s| s.contains("back inside its band")));
        assert_eq!(door.filings.lock().unwrap().len(), 1, "revert that held must file no framecard row");
        assert!(
            state_ok["latches"].get(RELEASE_LAG).is_none(),
            "revert that held must clear latch without frame"
        );
        let _ = std::fs::remove_dir_all(&dir);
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
}
