
use crate::land::lander::{over, override_doc};
use fleetd_infra::fs::read_regular;
use serde_json::{Map, Value};
use std::io::ErrorKind;
use std::path::Path;

/// The keeper's settings, as a pass reads them once and plans every part with them.
#[derive(Clone, Debug, PartialEq)]
pub struct Conf {
    /// `tasks.trunk_keeper.module_timeout_s` (900): one module's process bound in a keeper job.
    pub module_timeout_s: i64,
    /// `tasks.trunk_keeper.prebuild_timeout_s` (1800): each Rust prebuild's bound in the body; 0 lets them take the module's.
    pub prebuild_timeout_s: i64,
    /// `tasks.trunk_keeper.cores` (12): the flat share a job asks on a conf with no width.
    pub cores: i64,
    /// `tasks.trunk_keeper.confirm_cores` (2): the cores a job running one module alone asks.
    pub confirm_cores: i64,
    /// `tasks.trunk_keeper.cores_min` (4): the least cores a job running modules side by side may start on.
    pub cores_min: i64,
    /// `tasks.trunk_keeper.width` (24): the most cores one job asks and the most of its modules it runs at once.
    pub width: i64,
    /// `tasks.trunk_keeper.cores_headroom` (1.5): a part asks its modules' measured cores times this; 0 keeps the width ask.
    pub cores_headroom: f64,
    /// `tasks.trunk_keeper.heavy_alone_s` (300): a module measured past this at the slowest speed gets a part of its own.
    pub heavy_alone_s: f64,
    /// `tasks.trunk_keeper.walls_by_core_speed` (true): walls are kept in seconds at core speed 1.0.
    pub walls_by_core_speed: bool,
    /// `tasks.trunk_keeper.part_min_core_speed` (0.5): the speed at or above which a node is in the fast tier.
    pub part_min_core_speed: f64,
    /// `tasks.trunk_keeper.part_replace_x` (2): fabd's re-place multiple a part declares; 0 declares no expected wall.
    pub part_replace_x: f64,
    /// `tasks.trunk_keeper.module_wall_budget_s` (30): a module the walls saw take longer in one process runs as pieces.
    pub module_wall_budget_s: f64,
    /// `tasks.trunk_keeper.parts` (16): the most parts one need group splits into.
    pub parts: i64,
    /// `tasks.trunk_keeper.parts_by_work` (true): split a group into as many parts as its measured work needs.
    pub parts_by_work: bool,
    /// `tasks.trunk_keeper.quiet_part` (true): FLEET_TEST_QUIET modules pack into parts of their own.
    pub quiet_part: bool,
    /// `tasks.trunk_keeper.part_wall_s` (2400): a part's execution wall (`--wall-min`) while a queue allowance is set.
    pub part_wall_s: i64,
    /// `tasks.trunk_keeper.queue_allowance_s` (2400): the observer's placement allowance before the part wall.
    pub queue_allowance_s: i64,
    /// `tasks.trunk_keeper.priority` (p0): fabd's class for every keeper job; `default` sends none.
    pub priority: String,
    /// `push.tests_rust_lease` (true): a job holding a Rust-building module leases a warm target (`--compiler-use rust`).
    pub rust_lease: bool,
    pub module_runner: Vec<String>,
    /// `tasks.trunk_keeper.git_timeout_s` (60): each git read's bound; one past it is Unread, never green.
    pub git_timeout_s: i64,
    /// `tasks.trunk_keeper.revert_push_timeout_s` (1800): total seconds for an automatic revert's normal remote push.
    pub revert_push_timeout_s: i64,
    pub body_interpreter: String,
    /// `tasks.trunk_keeper.modules` (["suite"]): selected test modules, or ["suite"] for every tests/**/test*.py.
    pub modules: Vec<String>,
    /// `tasks.trunk_keeper.min_gap_s` (0): minimum seconds between judging pass starts.
    pub min_gap_s: i64,
    /// `tasks.trunk_keeper.room` (""): room for keeper notices (empty -> project name).
    pub room: String,
    /// `tasks.trunk_keeper.escalation_seat` (""): escalation seat for unowned reds/blockers/backoff.
    pub escalation_seat: String,
    /// `tasks.trunk_keeper.logs_kept` (50): pass logs retained under .state/trunk-keeper/.
    pub logs_kept: i64,
    /// `tasks.trunk_keeper.auto_revert` (true): whether past-window episodes auto-revert.
    pub auto_revert: bool,
    /// `tasks.trunk_keeper.overdue_retries` (1): other-node retries for overdue jobs.
    pub overdue_retries: i64,
    /// `tasks.trunk_keeper.overdue_finish_s` (5400): seconds without a FINISHED keeper run (any verdict, or a quiet-main
    /// heartbeat) past which the resident `trunk-keeper-overdue` incident pages: the keeper stopped, not main busy.
    pub overdue_finish_s: i64,
    /// `tasks.trunk_keeper.cancelled_retries` (1): resubmits for cancelled jobs.
    pub cancelled_retries: i64,
    /// `tasks.trunk_keeper.reconcile_ambiguous` (true) and `reconcile_timeout_s` (30).
    pub reconcile_ambiguous: bool,
    pub reconcile_timeout_s: i64,
    /// `tasks.trunk_keeper.pass_bound_margin_s` (600): margin inside keeper_lag.timeout_s.
    pub pass_bound_margin_s: i64,
    /// `tasks.trunk_keeper.placement_patience_s` (300): wait before unplaced diagnostic line.
    pub placement_patience_s: i64,
    /// `tasks.trunk_keeper.attribute_backoff_after` (2), `_min` (10), `_max_min` (240).
    pub attribute_backoff_after: i64,
    pub attribute_backoff_min: i64,
    pub attribute_backoff_max_min: i64,
    /// `tasks.trunk_keeper.episodes_kept` (50): closed episodes kept past retention.
    pub episodes_kept: i64,
    /// `tasks.trunk_keeper.verdict_stale_s` (1800), `verdict_broken_s` (3600), `unjudged_lands_max` (3).
    pub verdict_stale_s: i64,
    pub verdict_broken_s: i64,
    pub unjudged_lands_max: i64,
    /// `land.red_fix_window_min` (15) and `land.red_curing_extension_min` (15).
    pub red_fix_window_min: i64,
    pub red_curing_extension_min: i64,
    /// `tasks.trunk_keeper.notification_timeout_s` (30).
    pub notification_timeout_s: i64,
    /// `tasks.trunk_keeper.host_disagreement` ("flake"): "flake" or "unknown".
    pub host_disagreement: String,
    /// `tasks.trunk_keeper.flake_thread_commits` (2): a test red alone at this many distinct commits or more is its own
    /// loose thread (flake:<test>@<sha12>); below it its sightings file under its module's contention thread.
    pub flake_thread_commits: i64,
    /// `tasks.trunk_keeper.base_probe_runs` (3).
    pub base_probe_runs: i64,
    /// `tasks.trunk_keeper.watchdog_confirms` (1).
    pub watchdog_confirms: i64,
    /// `tasks.trunk_keeper.watchdog_slow_x` (5): multiple of recorded wall past which a watchdog kill passing alone elsewhere is held unread; 0 disables.
    pub watchdog_slow_x: f64,
    /// `tasks.trunk_keeper.flake_base_patience_s` (1800): seconds a host-flake base read on the raw host may take before it is cancelled overdue; 0 disables.
    pub flake_base_patience_s: i64,
    pub code_signature_hosts: i64,
    pub flake_window_s: f64,
    /// `tasks.trunk_keeper.scratch_gb` (1): scratch GiB for keeper jobs whose modules build no Rust; 0 keeps the suite's ask.
    pub scratch_gb: f64,
    /// `tasks.trunk_keeper.throughput_parts` (20), `_min_parts` (5), `_max_age_s` (21600).
    pub throughput_parts: i64,
    pub throughput_min_parts: i64,
    pub throughput_max_age_s: i64,
    /// `tasks.trunk_keeper.revert_demote_overrides` (2), `_rate` (0.34), `_override_window_days` (7).
    pub revert_demote_overrides: i64,
    pub revert_demote_rate: f64,
    pub revert_override_window_days: i64,
    /// `tasks.trunk_keeper.capacity_timeout_s` (30): seconds one `fab capacity --json` probe may run while a verdict
    /// pass sizes its parts; past it the pass sizes without the load map.
    pub capacity_timeout_s: i64,
    /// `tasks.trunk_keeper.min_job_s` (1): the least wall left before a job request is sent; under it the request is
    /// skipped unread. 0 sends whatever wall remains.
    pub min_job_s: i64,
    /// `tasks.trunk_keeper.incremental_lock_s` (300): seconds an incremental rejudge may wait on the incremental
    /// lock before it reports one in flight; the lock's poll stays INCREMENTAL_LOCK_POLL.
    pub incremental_lock_s: i64,
    /// `tasks.trunk_keeper.clock_ahead_days` (0): how many days ahead the one background suite run a day lives (keeper/ahead.rs);
    /// 0 asks for none. It ships off until one whole run is proven by hand; 30 is the value meant.
    pub clock_ahead_days: i64,
    /// `tasks.trunk_keeper.clock_ahead_wall_min` (240): that job's wall, in minutes.
    pub clock_ahead_wall_min: i64,
    /// `tasks.trunk_keeper.wake_timeout_s` (1): seconds the `systemctl --user start` request that wakes attribution may
    /// run before it is abandoned (wake.rs still floors the bound at 1 s).
    pub wake_timeout_s: i64,
}

impl Default for Conf {
    fn default() -> Self {
        Conf {
            module_timeout_s: 900,
            prebuild_timeout_s: 1800,
            cores: 12,
            confirm_cores: 2,
            cores_min: 4,
            width: 24,
            cores_headroom: 1.5,
            heavy_alone_s: 300.0,
            walls_by_core_speed: true,
            part_min_core_speed: 0.5,
            part_replace_x: 2.0,
            module_wall_budget_s: 30.0,
            parts: 16,
            parts_by_work: true,
            quiet_part: true,
            part_wall_s: 2400,
            queue_allowance_s: 2400,
            priority: "p0".into(),
            rust_lease: true,
            module_runner: Vec::new(),
            git_timeout_s: 60,
            revert_push_timeout_s: 1800,
            body_interpreter: "python3.14".into(),
            modules: vec!["suite".into()],
            min_gap_s: 0,
            room: String::new(),
            escalation_seat: String::new(),
            logs_kept: 50,
            auto_revert: true,
            overdue_retries: 1,
            overdue_finish_s: 5400,
            cancelled_retries: 1,
            reconcile_ambiguous: true,
            reconcile_timeout_s: 30,
            pass_bound_margin_s: 600,
            placement_patience_s: 300,
            attribute_backoff_after: 2,
            attribute_backoff_min: 10,
            attribute_backoff_max_min: 240,
            episodes_kept: 50,
            verdict_stale_s: 1800,
            verdict_broken_s: 3600,
            unjudged_lands_max: 3,
            red_fix_window_min: 15,
            red_curing_extension_min: 15,
            notification_timeout_s: 30,
            host_disagreement: "flake".into(),
            flake_thread_commits: 2,
            base_probe_runs: 3,
            watchdog_confirms: 1,
            watchdog_slow_x: 5.0,
            flake_base_patience_s: 1800,
            code_signature_hosts: 2,
            flake_window_s: 86400.0,
            scratch_gb: 1.0,
            throughput_parts: 20,
            throughput_min_parts: 5,
            throughput_max_age_s: 21600,
            revert_demote_overrides: 2,
            revert_demote_rate: 0.34,
            revert_override_window_days: 7,
            capacity_timeout_s: 30,
            min_job_s: 1,
            incremental_lock_s: 300,
            clock_ahead_days: 0,
            clock_ahead_wall_min: 240,
            wake_timeout_s: 1,
        }
    }
}

pub const PRIORITY_KEEP: &str = "default";
/// The priority classes the catalog's law admits.
const PRIORITIES: [&str; 4] = ["p0", "normal", "background", "default"];

impl Conf {
    pub fn freshness_bounds(&self) -> Map<String, Value> {
        use super::mainstate::{BROKEN_S, STALE_S, UNJUDGED_MAX};
        [(STALE_S, self.verdict_stale_s), (BROKEN_S, self.verdict_broken_s), (UNJUDGED_MAX, self.unjudged_lands_max)]
            .into_iter()
            .map(|(k, v)| (k.to_string(), Value::from(v)))
            .collect()
    }

    /// The keeper's settings as the fab home's override gives them now.
    pub fn read(fab_home: &Path) -> Conf {
        Conf::from_doc(&override_doc(fab_home), super::now())
    }

    /// Read project override (`<fab_home>/<project>/settings.json`) merged over host override
    /// (`<fab_home>/_global/settings.json`), failing closed on unreadable or corrupt files.
    pub(crate) fn read_project(fab_home: &Path, project: &str, at: f64) -> Result<Conf, String> {
        let mut merged = read_settings_file(&fab_home.join("_global").join("settings.json"))?;
        if !project.is_empty() {
            let proj = read_settings_file(&fab_home.join(project).join("settings.json"))?;
            for (k, v) in proj {
                merged.insert(k, v);
            }
        }
        Ok(Conf::from_doc(&merged, at))
    }

    /// The settings an override document gives at `at` (seconds since the epoch), each key within its catalog law.
    pub fn from_doc(doc: &Map<String, Value>, at: f64) -> Conf {
        let mut c = Conf::default();
        let k = |key: &str| format!("tasks.trunk_keeper.{key}");
        let int = |key: &str, min: i64, max: i64| over(doc, key, at).and_then(Value::as_i64).filter(|n| (min..=max).contains(n));
        let num = |key: &str, min: f64, max: f64| {
            over(doc, key, at).and_then(Value::as_f64).filter(|n| n.is_finite() && (min..=max).contains(n))
        };
        let flag = |key: &str| over(doc, key, at).and_then(Value::as_bool);
        for (key, min, max, slot) in [
            ("module_timeout_s", 30, 7200, &mut c.module_timeout_s),
            ("prebuild_timeout_s", 60, 7200, &mut c.prebuild_timeout_s),
            ("cores", 1, 256, &mut c.cores),
            ("confirm_cores", 1, 256, &mut c.confirm_cores),
            ("cores_min", 1, 256, &mut c.cores_min),
            ("width", 1, 256, &mut c.width),
            ("parts", 1, 64, &mut c.parts),
            ("part_wall_s", 300, 14400, &mut c.part_wall_s),
            ("queue_allowance_s", 0, 14400, &mut c.queue_allowance_s),
            ("git_timeout_s", 5, 600, &mut c.git_timeout_s),
            ("revert_push_timeout_s", 1, 14400, &mut c.revert_push_timeout_s),
            ("min_gap_s", 0, 86400, &mut c.min_gap_s),
            ("logs_kept", 1, 10000, &mut c.logs_kept),
            ("overdue_retries", 0, 5, &mut c.overdue_retries),
            ("overdue_finish_s", 600, 86400, &mut c.overdue_finish_s),
            ("cancelled_retries", 0, 5, &mut c.cancelled_retries),
            ("reconcile_timeout_s", 1, 300, &mut c.reconcile_timeout_s),
            ("pass_bound_margin_s", 0, 86400, &mut c.pass_bound_margin_s),
            ("placement_patience_s", 0, 86400, &mut c.placement_patience_s),
            ("attribute_backoff_after", 1, 1000, &mut c.attribute_backoff_after),
            ("attribute_backoff_min", 1, 1440, &mut c.attribute_backoff_min),
            ("attribute_backoff_max_min", 1, 10080, &mut c.attribute_backoff_max_min),
            ("episodes_kept", 1, 10000, &mut c.episodes_kept),
            ("verdict_stale_s", 0, 86400, &mut c.verdict_stale_s),
            ("verdict_broken_s", 0, 86400, &mut c.verdict_broken_s),
            ("unjudged_lands_max", 0, 1000, &mut c.unjudged_lands_max),
            ("notification_timeout_s", 1, 300, &mut c.notification_timeout_s),
            ("base_probe_runs", 0, 10, &mut c.base_probe_runs),
            ("watchdog_confirms", 1, 3, &mut c.watchdog_confirms),
            ("flake_base_patience_s", 0, 86400, &mut c.flake_base_patience_s),
            ("code_signature_hosts", 0, 64, &mut c.code_signature_hosts),
            ("flake_thread_commits", 1, 10000, &mut c.flake_thread_commits),
            ("throughput_parts", 0, 1000, &mut c.throughput_parts),
            ("throughput_min_parts", 1, 1000, &mut c.throughput_min_parts),
            ("throughput_max_age_s", 0, 2592000, &mut c.throughput_max_age_s),
            ("revert_demote_overrides", 1, 1000, &mut c.revert_demote_overrides),
            ("revert_override_window_days", 1, 365, &mut c.revert_override_window_days),
            ("capacity_timeout_s", 1, 300, &mut c.capacity_timeout_s),
            ("min_job_s", 0, 300, &mut c.min_job_s),
            ("incremental_lock_s", 1, 3600, &mut c.incremental_lock_s),
            ("clock_ahead_days", 0, 365, &mut c.clock_ahead_days),
            ("clock_ahead_wall_min", 10, 1440, &mut c.clock_ahead_wall_min),
            ("wake_timeout_s", 1, 60, &mut c.wake_timeout_s),
        ] {
            if let Some(n) = int(&k(key), min, max) {
                *slot = n;
            }
        }
        for (key, min, max, slot) in [
            ("cores_headroom", 0.0, 16.0, &mut c.cores_headroom),
            ("heavy_alone_s", 0.0, 14400.0, &mut c.heavy_alone_s),
            ("part_min_core_speed", 0.0, 64.0, &mut c.part_min_core_speed),
            ("part_replace_x", 0.0, 100.0, &mut c.part_replace_x),
            ("module_wall_budget_s", 0.0, 7200.0, &mut c.module_wall_budget_s),
            ("revert_demote_rate", 0.0, 1.0, &mut c.revert_demote_rate),
            ("watchdog_slow_x", 0.0, 1000.0, &mut c.watchdog_slow_x),
            ("flake_window_s", 1.0, 2_592_000.0, &mut c.flake_window_s),
            ("scratch_gb", 0.0, 100.0, &mut c.scratch_gb),
        ] {
            if let Some(n) = num(&k(key), min, max) {
                *slot = n;
            }
        }
        for (key, slot) in [
            (k("walls_by_core_speed"), &mut c.walls_by_core_speed),
            (k("parts_by_work"), &mut c.parts_by_work),
            (k("quiet_part"), &mut c.quiet_part),
            (k("auto_revert"), &mut c.auto_revert),
            (k("reconcile_ambiguous"), &mut c.reconcile_ambiguous),
            ("push.tests_rust_lease".to_owned(), &mut c.rust_lease),
        ] {
            if let Some(on) = flag(&key) {
                *slot = on;
            }
        }
        if let Some(p) = over(doc, &k("priority"), at).and_then(Value::as_str).filter(|p| PRIORITIES.contains(p)) {
            c.priority = p.to_owned();
        }
        if let Some(words) = over(doc, "fabd.module_runner", at).and_then(Value::as_array) {
            if words.iter().all(Value::is_string) {
                c.module_runner = words.iter().filter_map(Value::as_str).map(str::to_owned).collect();
            }
        }
        if let Some(word) = over(doc, &k("body_interpreter"), at).and_then(Value::as_str).filter(|w| !w.trim().is_empty()) {
            c.body_interpreter = word.to_owned();
        }
        if let Some(n) = int("land.red_fix_window_min", 0, 10080) {
            c.red_fix_window_min = n;
        }
        if let Some(n) = int("land.red_curing_extension_min", 0, 15) {
            c.red_curing_extension_min = n;
        }
        if let Some(words) = over(doc, &k("modules"), at).and_then(Value::as_array) {
            if !words.is_empty() && words.iter().all(Value::is_string) {
                c.modules = words.iter().filter_map(Value::as_str).map(str::to_owned).collect();
            }
        }
        if let Some(s) = over(doc, &k("room"), at).and_then(Value::as_str) {
            c.room = s.to_owned();
        }
        if let Some(s) = over(doc, &k("escalation_seat"), at).and_then(Value::as_str) {
            c.escalation_seat = s.to_owned();
        }
        if let Some(s) = over(doc, &k("host_disagreement"), at).and_then(Value::as_str).filter(|v| matches!(*v, "flake" | "unknown")) {
            c.host_disagreement = s.to_owned();
        }
        c
    }
}

fn read_settings_file(path: &Path) -> Result<Map<String, Value>, String> {
    let bytes = match read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("reading settings {}: {e}", path.display())),
    };
    let val: Value = fleetd_infra::json::decode(&bytes).map_err(|e| format!("parsing settings {}: {e}", path.display()))?;
    val.as_object().cloned().ok_or_else(|| format!("settings {} is not a JSON object", path.display()))
}
