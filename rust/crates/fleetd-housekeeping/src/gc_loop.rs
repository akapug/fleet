//! The resident gc loop's owner and its verb: `fleet gc` (gen3 fleetd/gcloop.py Owner, serve, _outcomes, _status). A verb
//! hands one pass to the owner's own thread and answers a receipt at once, or the pass's outcomes when it ends within
//! `gcloop.receipt_wait_s` (`--wait`: `gcloop.wait_s`). Each step is a gen3 body: retention (gc_retain.rs), retire-rooms
//! (gc_rooms.rs), trash-reap (gc_trash.rs), disk (gc_disk.rs), pack-index (gc_packs.rs), memory-gc (memory_gc.rs). One
//! step's failure never stops a pass.
//!
//! COST FOLLOWS WORK, NOT THE CLOCK (gen3 gcloop.py). Before a scheduled step runs, its witness is read (gc_witness.rs): a
//! digest of what its verdicts read. A step whose witness matches its last run's, whose only failures, if any, were its
//! items' (a stream, a room, a repository: the record's `failed` rows, said once) and whose own next-due time has not come
//! is skipped, for at most `gcloop.max_skip_s`. The work-gc walk keeps a repository-by-repository cursor in this state
//! file, so a pass a restart cut resumes after the last repository it finished. A verb's pass never skips.
//!
//! A pass that applies saves the per-step record to `<global>/.state/gcloop.json` and
//! posts one FYI row when a step acted or failed.

use crate::gc_retain::{Ctx, Live, LivenessFn, RosterFn, Trash};
use crate::settings::Settings;
use crate::{atomic_write_bytes, CommandOutput};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const KEPT_PASSES_MAX: usize = 8;
pub const GCLOOP_STATE_NAME: &str = "gcloop.json";
pub const GCLOOP_RS_STATE_NAME: &str = "gcloop-rs.json";
pub const GCLOOP_ALARM_STATE_NAME: &str = "gcloop-alarm.json";
pub const STALE_ALARM_KIND: &str = "storm";
pub const STALE_ALARM_SOURCE: &str = "gcloop";
pub const STALE_ALARM_TITLE: &str = "resident gc loop stale";
/// This owner's name in the pieces off document.
pub const PIECE: &str = "gc";

/// gen3 gcloop.ALL_STEPS, in its order.
pub const ALL_STEPS: [&str; 13] = ["retention", "work-gc", "work-reap", "worktree-gc", "retire-rooms", "disk", "pack-index",
                                   "trash-reap", "ledger-verify", "memory-gc", crate::seat_archive::STEP, crate::settings_lapse::STEP,
                                   ORCA_PROJECTS];
/// The step that removes the pane host's projects whose folder is gone (fleetd_seats::hostprojects).
pub const ORCA_PROJECTS: &str = "orca-projects";
/// The scheduled-pass gates of the two steps that move data into the trash: off, a scheduled pass only reports what it
/// would move; an explicit `fleet gc --step <step> --apply` (or `fleet chat retire-rooms --apply`) always applies.
pub const RETENTION_AUTO_APPLY: &str = "gcloop.retention_auto_apply";
pub const RETIRE_ROOMS_AUTO_APPLY: &str = "gcloop.retire_rooms_auto_apply";
/// Whether a scheduled pass's work-gc collects finished lane rooms (off: it reports what it would collect).
pub const WORKTREE_AUTO_APPLY: &str = "gcloop.worktree_auto_apply";
/// Cadence in seconds for rare full-tree trash size audit walks (0 disables periodic audit walks).
pub const TRASH_SIZE_AUDIT_EVERY_KEY: &str = "trash.size_audit_every_s";
/// Per-step CPU budget in seconds; exceeding it emits one `[ALARM]` row per pass (0 disables).
pub const STEP_CPU_BUDGET_KEY: &str = "gcloop.step_cpu_budget_s";
/// Seconds between cold from-byte-0 ledger-verify proofs while scheduled passes extend the proven seal in memory (0 = always cold).
pub const LEDGER_FULL_VERIFY_S_KEY: &str = "gcloop.ledger_full_verify_s";
/// The steps whose error makes the verb exit 1 (gen3 _outcomes).
pub const NONZERO_ERR_STEPS: [&str; 5] = ["work-gc", "work-reap", "retire-rooms", "worktree-gc", "ledger-verify"];

pub const GC_USAGE: &str = concat!(
    "usage: fleet gc [--dry | --apply] [--json] [--wait]\n",
    "       fleet gc --status [--json]\n",
    "       fleet gc --pass ID [--json]\n",
    "       fleet gc --step STEP [--apply | --dry] [--json] [--wait]      (STEP: retention, work-gc, work-reap, worktree-gc, retire-rooms, disk, pack-index, trash-reap, ledger-verify, memory-gc, seat-archive, settings-lapse, orca-projects)\n",
    "       fleet gc --step trash-reap [--apply | --dry] [--early] [--json] [--wait]\n",
    "       fleet chat retire-rooms [--apply] [--idle-days N]   (the retire-rooms step)\n",
    "  The resident runs every step each gcloop.pass_every_s, skipping one whose inputs did not move; bare and --dry\n",
    "  print the retention table's verdicts and touch nothing; --apply runs the retention step now. work-gc is\n",
    "  `fab work gc` in process (work-reap is the same pass); worktree-gc's rooms are work-gc's; trash-reap\n",
    "  permanently deletes trash entries past trash.retention_days, and --early runs its oldest-first alarm path now.\n",
    "  memory-gc is report-only and refuses --apply. seat-archive archives stopped seats idle past\n",
    "  seats.archive_sweep.idle_days (a scheduled pass only reports while seats.archive_sweep.report_only is on).\n",
    "  settings-lapse writes each --until dose whose deadline passed out of the fleet and fab overrides, back to the\n",
    "  value it replaced, one settings-changes ledger row a key.\n",
    "  orca-projects removes each Orca project whose folder is gone through Orca's own remove call (a scheduled pass\n",
    "  only reports unless seats.orca_prune_missing_projects is on; off reads nothing).\n",
    "  A step runs under the resident that owns gc: the verb answers a receipt at once (`started`, or `joined` the\n",
    "  pass already running) and never waits for work that outlasts the request. --wait follows the pass's events up\n",
    "  to gcloop.wait_s and prints its verdicts if it ends in time; --pass ID reads a pass's result after it ends."
);

pub const INSTALL_TIMER_MSG: &str = "fleet gc: no timer to install — the resident runs the pass every gcloop.pass_every_s; the standalone fleet-gc.timer is retired";
pub const IDLE_DAYS_ERR: &str = "fleet chat retire-rooms: --idle-days wants a number of days, at least 1";
pub const MEMORY_GC_APPLY_REFUSAL: &str = "fleet gc --step memory-gc: memory gc is report-only; archive and index writes are unavailable";
pub const NOT_MOUNTED: &str = "fleet gc: the resident gc loop is not mounted here (gcloop.enabled is off, or this fleetd has no task fold)";

// ---------------------------------------------------------------------------
// `--status` merger (`cli_gc_status.rs`)
// ---------------------------------------------------------------------------

fn read_saved_state(path: &Path) -> Option<Map<String, Value>> {
    let text = std::fs::read_to_string(path).ok()?;
    let Value::Object(doc) = serde_json::from_str::<Value>(&text).ok()? else { return None };
    doc.get("steps")?.as_object()?;
    Some(doc)
}

fn valid_stamp(v: &Value) -> Option<f64> { v.as_f64().filter(|t| t.is_finite() && *t >= 0.0) }
fn valid_post_stamp(post: &Value) -> Option<f64> { post.get("sent")?.as_bool()?; valid_stamp(post.get("at")?) }
fn valid_skip(rec: &Value) -> Option<(f64, &str)> {
    Some((valid_stamp(rec.get("skipped_at")?)?, rec.get("skip_why")?.as_str().filter(|s| !s.is_empty())?))
}

fn merge_latest(legacy: &mut Map<String, Value>, native: &mut Map<String, Value>, key: &str, time: fn(&Value) -> Option<f64>) {
    let old = legacy.get(key).and_then(time);
    if let Some(cand) = native.remove(key) {
        if time(&cand).is_some_and(|t| old.is_none_or(|o| t > o)) {
            legacy.insert(key.into(), cand);
            return;
        }
    }
    if old.is_none() && !(key == "last_post" && legacy.get(key) == Some(&Value::Null)) {
        legacy.remove(key);
    }
}

/// Merge `<fleet_global>/.state/gcloop.json` and `.state/gcloop-rs.json`.
pub fn merge_status(state_dir: &Path) -> Map<String, Value> {
    let mut legacy = read_saved_state(&state_dir.join(GCLOOP_STATE_NAME)).unwrap_or_else(|| {
        let mut m = Map::new();
        m.insert("v".into(), json!(1));
        m
    });
    let mut native = read_saved_state(&state_dir.join(GCLOOP_RS_STATE_NAME)).unwrap_or_default();
    merge_latest(&mut legacy, &mut native, "last_pass", valid_stamp);
    merge_latest(&mut legacy, &mut native, "last_ok_pass", valid_stamp);
    merge_latest(&mut legacy, &mut native, "last_post", valid_post_stamp);

    let mut steps = match legacy.remove("steps") { Some(Value::Object(m)) => m, _ => Map::new() };
    steps.retain(|_, rec| rec.get("ran_at").and_then(valid_stamp).is_some() || valid_skip(rec).is_some());
    if let Some(Value::Object(new_steps)) = native.remove("steps") {
        for (step, mut rec) in new_steps {
            let Some(ran) = rec.get("ran_at").and_then(valid_stamp) else { continue };
            let prev = steps.get(&step).and_then(|r| r.get("ran_at")).and_then(valid_stamp);
            if prev.is_none_or(|t| ran > t) {
                if let Some(row) = rec.as_object_mut() {
                    row.insert("by".into(), Value::String("fleetd-rs".into()));
                    steps.insert(step, rec);
                }
            }
        }
    }
    legacy.insert("steps".into(), Value::Object(steps));
    legacy
}

/// Liveness status of the resident GC loop against `gcloop.max_skip_s`.
#[derive(Debug, Clone, PartialEq)]
pub struct StaleStatus {
    pub stale: bool,
    pub age_s: Option<f64>,
    pub threshold_s: f64,
    pub last_ok_at: Option<f64>,
    pub reason: Option<String>,
}

/// Outcome of one latched stale-loop alarm evaluation.
#[derive(Debug, Clone, PartialEq)]
pub struct StaleAlarmResult {
    pub stale: StaleStatus,
    pub alarm_active: bool,
    pub tripped_now: bool,
    pub cleared_now: bool,
    pub paged: bool,
    pub posted: bool,
}

/// What one clock tick of `timer:pass:gc` did.
#[derive(Debug, Clone, PartialEq)]
pub enum TickAction {
    Disabled,
    Idle,
    Running,
    Started,
    Stale(String),
}

/// Scheduling and liveness outcome returned to the bones clock adapter.
#[derive(Debug, Clone, PartialEq)]
pub struct ResidentTick {
    pub next_wake_s: f64,
    pub action: TickAction,
}

/// Owner push callback: `(body, title, kind, source, reference) -> accepted`.
pub type AlarmPush = Arc<dyn Fn(&str, &str, &str, &str, &str) -> bool + Send + Sync>;

fn load_alarm_state(state_dir: &Path) -> Result<Option<Map<String, Value>>, String> {
    let path = state_dir.join(GCLOOP_ALARM_STATE_NAME);
    let bytes = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("alarm state unreadable: {e}")),
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(m)) => Ok(Some(m)),
        Ok(_) => Err("alarm state unreadable: not a JSON object".into()),
        Err(e) => Err(format!("alarm state unreadable: {e}")),
    }
}

/// Read `<state_dir>/gcloop-alarm.json` if present and valid.
pub fn read_alarm_state(state_dir: &Path) -> Option<Map<String, Value>> {
    load_alarm_state(state_dir).ok().flatten()
}

/// Judge whether the resident GC loop is stale past `gcloop.max_skip_s`.
/// When `max_skip_s <= 0`, falls back to `2 * max(pass_every_s, 60)` so `max_skip_s = 0`
/// ("never witness-skip") does not false-alarm on every tick.
pub fn stale_status(doc: &Map<String, Value>, now: f64, max_skip_s: f64, pass_every_s: f64, started_at: Option<f64>) -> StaleStatus {
    let threshold_s = if max_skip_s > 0.0 { max_skip_s } else { pass_every_s.max(60.0) * 2.0 };
    let last_ok_at = doc.get("last_ok_pass").and_then(valid_stamp).or_else(|| doc.get("last_pass").and_then(valid_stamp));
    let thresh_m = (threshold_s / 60.0).floor() as i64;
    if let Some(last) = last_ok_at {
        let age = (now - last).max(0.0);
        let stale = now - last > threshold_s;
        let reason = stale.then(|| format!("last successful pass {}m ago exceeds gcloop.max_skip_s ({thresh_m}m)", (age / 60.0).floor() as i64));
        return StaleStatus { stale, age_s: Some(age), threshold_s, last_ok_at: Some(last), reason };
    }
    if let Some(started) = started_at {
        let age = (now - started).max(0.0);
        let stale = now - started > threshold_s;
        let reason = stale.then(|| format!("no successful pass completed in {}m since start (exceeds gcloop.max_skip_s {thresh_m}m)", (age / 60.0).floor() as i64));
        return StaleStatus { stale, age_s: Some(age), threshold_s, last_ok_at: None, reason };
    }
    StaleStatus { stale: false, age_s: None, threshold_s, last_ok_at: None, reason: None }
}

pub fn render_status_text(doc: &Map<String, Value>, period: i64, scheduled: &str, now: f64) -> Vec<String> {
    let age = |t: f64| format!("{}m ago", ((now - t) / 60.0).floor() as i64);
    let last = doc.get("last_pass").and_then(valid_stamp).map(age).unwrap_or_else(|| "none yet".into());
    let liveness = doc.get("liveness").and_then(Value::as_object);
    let last_line = match liveness.filter(|l| l.get("stale").and_then(Value::as_bool) == Some(true)) {
        Some(l) => {
            let max_m = (l.get("max_skip_s").and_then(Value::as_f64).unwrap_or(0.0) / 60.0).floor() as i64;
            format!("  last pass: {last} — STALE (exceeds gcloop.max_skip_s {max_m}m; ALARM)")
        }
        None => format!("  last pass: {last}"),
    };
    let mut lines = vec![
        format!("fleet gc — the resident loop, every {period}s; steps: {scheduled}"),
        last_line,
    ];
    if let Some(l) = liveness.filter(|l| l.get("alarm_active").and_then(Value::as_bool) == Some(true)) {
        let tripped = l.get("alarm_tripped_at").and_then(valid_stamp).map(age).unwrap_or_else(|| "unknown".into());
        let paged = l.get("alarm_paged").and_then(Value::as_bool).unwrap_or(false);
        lines.push(format!("  stale alarm: active (tripped {tripped}; owner paged: {paged})"));
    }
    let steps = doc.get("steps").and_then(Value::as_object);
    let extras: Vec<String> = steps.map(|s| s.keys().filter(|k| !ALL_STEPS.contains(&k.as_str())).cloned().collect()).unwrap_or_default();
    for name in ALL_STEPS.iter().copied().chain(extras.iter().map(String::as_str)) {
        let rec = steps.and_then(|s| s.get(name));
        let ran = rec.and_then(|r| r.get("ran_at")).and_then(valid_stamp);
        let mut bits = vec![ran.map(|t| format!("ran {}", age(t))).unwrap_or_else(|| "never ran".into())];
        if let Some(rec) = rec {
            if ran.is_some() {
                if let Some(ok) = rec.get("ok").and_then(Value::as_bool) {
                    bits.push(if ok { "ok".into() } else { format!("FAILED: {}", rec.get("error").and_then(Value::as_str).unwrap_or("None")) });
                }
                let acts = rec.get("acts").and_then(Value::as_i64).unwrap_or(0);
                let cpu = rec.get("cpu_s").and_then(Value::as_f64).unwrap_or(0.0);
                let wall = rec.get("wall_s").and_then(Value::as_f64).unwrap_or(0.0);
                bits.push(format!("{acts} acted; {cpu:.2} CPU-s {wall:.1} s"));
                if let Some(alarm) = rec.get("cpu_budget_alarm").and_then(Value::as_object) {
                    let b = alarm.get("budget_s").and_then(Value::as_f64).unwrap_or(0.0);
                    bits.push(format!("ALARM cpu {cpu:.2} CPU-s > {STEP_CPU_BUDGET_KEY} ({}s)", crate::py_g(b)));
                }
                if let Some(rss) = rec.get("rss_kb").and_then(Value::as_i64).filter(|n| *n > 0) {
                    bits.push(format!("{} MB peak", rss / 1024));
                }
                if let Some(rows) = rec.get("skipped_rows").and_then(Value::as_array) {
                    let rows: Vec<_> = rows.iter().filter_map(Value::as_str).collect();
                    if !rows.is_empty() {
                        bits.push(format!("skipped {} unprovable registry row(s): {}", rows.len(), rows.join("; ")));
                    }
                }
            }
            if let Some((at, why)) = valid_skip(rec).filter(|(at, _)| ran.is_none_or(|t| *at > t)) {
                bits.push(format!("skipped {}: {why}", age(at)));
            }
            if let Some(by) = rec.get("by").and_then(Value::as_str) { bits.push(format!("by {by}")); }
        }
        lines.push(format!("  {name:<12} {}", bits.join("; ")));
        if let Some(counts) = rec.and_then(|r| r.get("counts")).and_then(Value::as_object) {
            lines.extend(count_lines(counts));
        }
    }
    if let Some(post) = doc.get("last_post").filter(|p| p.get("sent").and_then(Value::as_bool) == Some(false)) {
        lines.push(format!("  last summary post failed: {}", post.get("why").and_then(Value::as_str).unwrap_or("None")));
    }
    lines
}

/// Whether a rare full-tree trash size audit walk is due now against `trash.size_audit_every_s`.
/// `every_s <= 0` disables periodic audits; `None` (no prior audit stamp) seeds the stamp on the first pass without
/// triggering an immediate full walk on startup/deploy.
pub fn audit_due(last_audit_at: Option<f64>, now: f64, every_s: i64) -> bool {
    if every_s <= 0 {
        return false;
    }
    let Some(last) = last_audit_at else { return false };
    if !last.is_finite() || last > now {
        return false;
    }
    now - last >= every_s as f64
}

/// Record a per-step CPU budget breach on `out` when `budget_s > 0.0` and `out.cpu_s > budget_s`.
pub fn apply_cpu_budget_alarm(out: &mut StepOutcome, budget_s: f64) -> bool {
    if !budget_s.is_finite() || budget_s <= 0.0 || out.cpu_s <= budget_s {
        return false;
    }
    out.extra.insert(
        "cpu_budget_alarm".into(),
        json!({"cpu_s": out.cpu_s, "budget_s": budget_s, "wall_s": out.wall_s}),
    );
    out.lines.push(format!(
        "{}: ALARM cpu {:.2} CPU-s exceeded {STEP_CPU_BUDGET_KEY} ({}s)",
        out.step,
        out.cpu_s,
        crate::py_g(budget_s)
    ));
    true
}

fn step_alarms(counts: Option<&Map<String, Value>>) -> Vec<String> {
    let Some(counts) = counts else { return Vec::new() };
    let mut repos: Vec<(&String, &Value)> = counts.iter().collect();
    repos.sort_by_key(|(k, _)| k.as_str());
    repos.into_iter().filter_map(|(repo, c)| {
        let obj = c.as_object()?;
        let limit = obj.get("alarm").and_then(Value::as_u64).filter(|&n| n > 0)?;
        let (rooms, collected) = (obj.get("rooms").and_then(Value::as_u64).unwrap_or(0), obj.get("collected").and_then(Value::as_u64).unwrap_or(0));
        Some(format!("{repo} {} rooms > {limit}", rooms.saturating_sub(collected)))
    }).collect()
}

fn count_lines(counts: &Map<String, Value>) -> Vec<String> {
    let mut repos: Vec<(&String, &Value)> = counts.iter().collect();
    repos.sort_by_key(|(k, _)| k.as_str());
    let u = |o: &Map<String, Value>, k: &str| o.get(k).and_then(Value::as_u64).unwrap_or(0);
    repos.into_iter().filter_map(|(repo, c)| {
        let obj = c.as_object()?;
        let (rooms, collected, report, deferred, git_calls) = (u(obj, "rooms"), u(obj, "collected"), u(obj, "report"), u(obj, "deferred"), u(obj, "git_calls"));
        let wall_s = obj.get("wall_s").and_then(Value::as_f64).unwrap_or(0.0);
        let kept = obj.get("kept").and_then(Value::as_object).map(|m| {
            let mut pairs: Vec<String> = m.iter().map(|(k, v)| format!("{k} {}", v.as_u64().unwrap_or(0))).collect();
            pairs.sort();
            if pairs.is_empty() { "none".to_string() } else { pairs.join(", ") }
        }).unwrap_or_else(|| "none".to_string());
        let mut line = format!("    {repo}: {rooms} rooms; collected {collected}, would-reap {report}, deferred {deferred}; kept: {kept}; {git_calls} git call(s), {wall_s:.1} s");
        if let Some(limit) = obj.get("alarm").and_then(Value::as_u64).filter(|&n| n > 0) {
            line.push_str(&format!("; ALARM past work.reap.alarm_rooms ({limit})"));
        }
        Some(line)
    }).collect()
}


// ---------------------------------------------------------------------------
// the owner
// ---------------------------------------------------------------------------

/// One step's outcome (gen3 run_step's dict). `acts` and `would` are the step's own rows.
#[derive(Debug, Clone, Default)]
pub struct StepOutcome {
    pub step: String,
    pub ok: bool,
    pub acts: Vec<Value>,
    pub would: Vec<Value>,
    pub lines: Vec<String>,
    pub error: Option<String>,
    pub due: Option<f64>,
    pub skipped: Option<String>,
    /// trash-reap's manifest, mode and totals.
    pub extra: Map<String, Value>,
    pub cpu_s: f64,
    pub witness_cpu_s: Option<f64>,
    pub wall_s: f64,
    /// Its error makes the verb exit nonzero even for a step outside NONZERO_ERR_STEPS: a scoped trash-reap whose named
    /// roots were refused when it ran.
    pub fatal: bool,
    /// The items it could not do are the ones its last run could not do: they were said then.
    pub failed_again: bool,
}

impl StepOutcome {
    pub fn base(step: &str) -> Self {
        StepOutcome { step: step.to_string(), ok: true, ..StepOutcome::default() }
    }

    /// Every error of this run was an item's (a stream, a room, a repository), caught at that item while the rest went on:
    /// the step ran, and `rows` (item, why) are what it could not do. A step that could not run names no items.
    fn items_failed(&mut self, rows: Vec<(String, String)>) {
        if self.error.is_some() && !rows.is_empty() {
            self.extra.insert("partial".into(), json!(true));
            self.extra.insert("failed".into(), json!(rows));
        }
    }

    /// The outcome as gen3's `--json` prints it (every field but its lines).
    pub fn json(&self) -> Value {
        let mut m = Map::new();
        m.insert("step".into(), json!(self.step));
        m.insert("ok".into(), json!(self.ok));
        if let Some(sk) = &self.skipped {
            m.insert("skipped".into(), json!(sk));
        }
        m.insert("acts".into(), Value::Array(self.acts.clone()));
        m.insert("would".into(), Value::Array(self.would.clone()));
        m.insert("error".into(), self.error.clone().map(Value::String).unwrap_or(Value::Null));
        if self.skipped.is_none() {
            m.insert("due".into(), self.due.map(|v| json!(v)).unwrap_or(Value::Null));
        }
        for (k, v) in &self.extra {
            m.insert(k.clone(), v.clone());
        }
        m.insert("cpu_s".into(), json!(self.cpu_s));
        m.insert("wall_s".into(), json!(self.wall_s));
        if let Some(w) = self.witness_cpu_s {
            m.insert("witness_cpu_s".into(), json!(w));
        }
        Value::Object(m)
    }
}

/// This thread's CPU seconds (Python's time.thread_time), from /proc/thread-self/stat.
fn thread_time() -> f64 {
    let Ok(text) = std::fs::read_to_string("/proc/thread-self/stat") else { return 0.0 };
    let tail = text.rsplit_once(')').map(|(_, t)| t).unwrap_or("");
    let f: Vec<&str> = tail.split_whitespace().collect();
    let tick = |i: usize| f.get(i).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
    (tick(11) + tick(12)) / 100.0
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn pair(a: &str, b: &str) -> Value {
    json!([a, b])
}

/// Posts one row from the gc sender into a room (gen3 compose.py: `machine_row(text, "worktree-gc", room=room)`).
pub type Poster = Arc<dyn Fn(&str, &str) -> Result<(), String> + Send + Sync>;

/// One ledger's in-memory proven causal-chain seal and the time of its last full cold proof from byte 0.
#[derive(Clone, Debug)]
pub struct ProvenLedger {
    pub seal: fleetd_tasks::chain::Seal,
    pub full_verified_at: f64,
}

/// Process-local in-memory cache of proven ledger seals shared across scheduled `ledger-verify` passes.
pub type ProvenLedgers = Arc<Mutex<BTreeMap<PathBuf, ProvenLedger>>>;

/// What the owner reads and where it writes: the fleet's global dir, duty 9's chat store, fab's global dir and the fleet
/// home, with the session census and the roster the retention verdicts read.
#[derive(Clone)]
pub struct GcHome {
    pub global: PathBuf,
    pub chat_dir: PathBuf,
    /// duty 9's store root (the front's state root), where its locks, keys and settings live.
    pub chat_root: PathBuf,
    pub fab_global: PathBuf,
    pub fleet_home: PathBuf,
    pub liveness: Arc<LivenessFn>,
    pub roster: Arc<RosterFn>,
    pub post: Option<Poster>,
    pub proven: ProvenLedgers,
}

impl GcHome {
    /// The owner over the front's own homes, bound to duty 9's roster and the live `/proc` + waiter + seat-roster
    /// session liveness census (gen3 `gcloop.liveness_reader`).
    pub fn under(global: &Path, chat_dir: &Path, chat_root: &Path) -> GcHome {
        let (fleet_global, fleet_home, fab_global) = crate::estate_roots(global);
        let store = fleetd_chat::ChatStore::new(chat_dir, chat_root);
        let roster: Arc<RosterFn> = Arc::new(move || fleetd_chat::roster::roster_checked(&store));
        let liveness = liveness_reader(PathBuf::from("/proc"), fleet_global.clone(), chat_dir.to_path_buf(), chat_root.to_path_buf(), Arc::clone(&roster));
        GcHome {
            global: fleet_global,
            chat_dir: chat_dir.to_path_buf(),
            chat_root: chat_root.to_path_buf(),
            fab_global,
            fleet_home,
            liveness,
            roster,
            post: None,
            proven: Default::default(),
        }
    }

    pub fn settings(&self) -> Settings {
        Settings::load(&self.global)
    }

    /// The panes a removal pass keeps rooms for, on the host in effect: the resident's own environment may name it or turn it
    /// off, as gen3's resident read its own.
    fn panes(&self) -> Result<fleetd_seats::host::PaneCensus, String> {
        let word = std::env::var(fleetd_seats::host::METAHARNESS_ENV).unwrap_or_default();
        fleetd_seats::duty::pane_census(&self.global, &self.chat_root, &word)
    }

    /// Whether the resident GC owner is mounted here (gen3 compose.py mount_loops):
    /// `gcloop.enabled` is on and `<fab_global>/tasks.jsonl` is a file.
    pub fn is_mounted(&self, settings: &Settings) -> bool {
        settings.bool("gcloop.enabled")
            && !self.fab_global.as_os_str().is_empty()
            && self.fab_global.join("tasks.jsonl").is_file()
    }

    /// gen3 Owner.scheduled_steps: configured `gcloop.steps` plus `ledger-verify`.
    pub fn scheduled_steps(&self, settings: &Settings) -> Vec<String> {
        let mut steps: Vec<String> = settings
            .words("gcloop.steps")
            .into_iter()
            .filter(|s| ALL_STEPS.contains(&s.as_str()))
            .collect();
        if !steps.iter().any(|s| s == "ledger-verify") {
            steps.push("ledger-verify".into());
        }
        steps
    }

    /// Seconds until `step` is next due (gen3 Owner._step_delay).
    pub fn step_delay(state: &Map<String, Value>, step: &str, now: f64, period: f64) -> f64 {
        let kept = state.get("steps").and_then(Value::as_object).and_then(|m| m.get(step)).and_then(Value::as_object);
        let stamp = kept.and_then(|k| {
            k.get("last_pass").and_then(valid_stamp).or_else(|| {
                [k.get("ran_at").and_then(valid_stamp), k.get("skipped_at").and_then(valid_stamp)]
                    .into_iter()
                    .flatten()
                    .reduce(f64::max)
            })
        });
        let Some(stamp) = stamp else { return 0.0 };
        if stamp > now {
            return 0.0;
        }
        (period.max(1.0) - (now - stamp)).max(0.0)
    }

    /// Earliest scheduled step's due delay (gen3 Owner.next_delay).
    pub fn next_delay(&self, settings: &Settings, now: f64) -> f64 {
        let period = settings.int("gcloop.pass_every_s").max(1) as f64;
        let steps = self.scheduled_steps(settings);
        if steps.is_empty() {
            return period;
        }
        let state = merge_status(&self.global.join(".state"));
        steps.iter().map(|s| Self::step_delay(&state, s, now, period)).fold(f64::INFINITY, f64::min).min(period)
    }

    /// First scheduled pass delay after startup (gen3 Owner.first_delay): preserves persisted per-step
    /// cadence across restarts while flooring at `gcloop.first_pass_s`.
    pub fn first_delay(&self, settings: &Settings, now: f64) -> f64 {
        let floor = settings.int("gcloop.first_pass_s").max(1) as f64;
        floor.max(self.next_delay(settings, now)).max(1.0)
    }

    /// Scheduled steps currently due (`step_delay == 0.0`).
    pub fn due_steps(&self, settings: &Settings, now: f64) -> Vec<String> {
        let period = settings.int("gcloop.pass_every_s").max(1) as f64;
        let state = merge_status(&self.global.join(".state"));
        self.scheduled_steps(settings)
            .into_iter()
            .filter(|s| Self::step_delay(&state, s, now, period) == 0.0)
            .collect()
    }

    fn state_path(&self) -> PathBuf {
        self.global.join(".state").join(GCLOOP_STATE_NAME)
    }

    fn alarm_state_path(&self) -> PathBuf {
        self.global.join(".state").join(GCLOOP_ALARM_STATE_NAME)
    }

    fn write_alarm_state(&self, doc: &Map<String, Value>) {
        let text = fleetd_infra::pyjson::dumps_value(&Value::Object(doc.clone()), Some(1), true);
        let _ = std::fs::create_dir_all(self.global.join(".state"))
            .and_then(|_| atomic_write_bytes(&self.alarm_state_path(), text.as_bytes()));
    }

    /// Clear an active stale-loop alarm latch once a fresh pass succeeds.
    fn clear_stale_alarm(&self, now: f64) -> bool {
        let Ok(Some(mut doc)) = load_alarm_state(&self.global.join(".state")) else { return false };
        if doc.get("active").and_then(Value::as_bool) != Some(true) {
            return false;
        }
        doc.insert("active".into(), json!(false));
        doc.insert("cleared_at".into(), json!(now));
        self.write_alarm_state(&doc);
        true
    }

    /// Check whether the resident GC loop is stale past `gcloop.max_skip_s`, paging the owner once per
    /// stale episode (persisted in `.state/gcloop-alarm.json`) and clearing on recovery.
    pub fn check_stale_alarm(
        &self,
        settings: &Settings,
        now: f64,
        started_at: Option<f64>,
        push: Option<&AlarmPush>,
    ) -> StaleAlarmResult {
        let state_dir = self.global.join(".state");
        let doc = merge_status(&state_dir);
        let stale = stale_status(
            &doc,
            now,
            settings.int("gcloop.max_skip_s") as f64,
            settings.int("gcloop.pass_every_s") as f64,
            started_at,
        );
        if !stale.stale {
            let cleared_now = self.clear_stale_alarm(now);
            return StaleAlarmResult {
                stale,
                alarm_active: false,
                tripped_now: false,
                cleared_now,
                paged: false,
                posted: false,
            };
        }
        let episode = format!(
            "gcloop-stale:{}",
            stale.last_ok_at.map(|t| (t as i64).to_string()).unwrap_or_else(|| "none".into())
        );
        match load_alarm_state(&state_dir) {
            Ok(Some(prev)) => {
                if prev.get("active").and_then(Value::as_bool) == Some(true)
                    && prev.get("episode").and_then(Value::as_str) == Some(episode.as_str())
                {
                    return StaleAlarmResult {
                        stale,
                        alarm_active: true,
                        tripped_now: false,
                        cleared_now: false,
                        paged: false,
                        posted: false,
                    };
                }
            }
            Ok(None) => {}
            Err(_) => {
                return StaleAlarmResult {
                    stale,
                    alarm_active: true,
                    tripped_now: false,
                    cleared_now: false,
                    paged: false,
                    posted: false,
                };
            }
        }
        let detail = stale.reason.as_deref().unwrap_or("past gcloop.max_skip_s");
        let body = format!("resident gc loop stale: {detail} — check `fleet gc --status` and `fleet jobs`");
        let paged = push.is_some_and(|p| p(&body, STALE_ALARM_TITLE, STALE_ALARM_KIND, STALE_ALARM_SOURCE, &episode));
        let room = {
            let alerts = settings.text("chat.alerts_room");
            if alerts.trim().is_empty() { settings.text("gcloop.room") } else { alerts }
        };
        let posted = self.post.as_ref().is_some_and(|p| p(&room, &format!("[ALARM] {body}")).is_ok());
        let mut rec = Map::new();
        rec.insert("v".into(), json!(1));
        rec.insert("active".into(), json!(true));
        rec.insert("episode".into(), json!(episode));
        rec.insert("tripped_at".into(), json!(now));
        rec.insert("last_pass_at".into(), stale.last_ok_at.map(|t| json!(t)).unwrap_or(Value::Null));
        rec.insert("age_s".into(), stale.age_s.map(|t| json!(t)).unwrap_or(Value::Null));
        rec.insert("max_skip_s".into(), json!(stale.threshold_s));
        rec.insert("reason".into(), stale.reason.clone().map(Value::String).unwrap_or(Value::Null));
        rec.insert("paged".into(), json!(paged));
        rec.insert("posted".into(), json!(posted));
        self.write_alarm_state(&rec);
        StaleAlarmResult { stale, alarm_active: true, tripped_now: true, cleared_now: false, paged, posted }
    }

    fn fresh_state() -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("v".into(), json!(1));
        m.insert("steps".into(), json!({}));
        m
    }

    fn load_state(&self) -> Result<Map<String, Value>, String> {
        let bytes = match fleetd_infra::fs::read_regular(&self.state_path()) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::fresh_state()),
            Err(e) => return Err(format!("state not saved: existing state unreadable ({})", crate::py_os_error(&e, None))),
        };
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(m)) if m.get("steps").is_some_and(Value::is_object) => Ok(m),
            Ok(_) => Err("state not saved: existing state is corrupt or missing steps".into()),
            Err(e) => Err(format!("state not saved: existing state unreadable ({e})")),
        }
    }

    /// gen3 pieces.off_state for the gc piece: why it is off, else None.
    fn piece_off(&self) -> Option<String> {
        let path = self.global.join("pieces").join("off.json");
        let raw = match std::fs::read(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => return Some(format!("the pieces off document is unreadable ({}); nothing moves", crate::py_exc_name(&e))),
            Ok(b) => b,
        };
        match serde_json::from_slice::<Value>(&raw) {
            Err(_) => Some("the pieces off document is unreadable (JSONDecodeError); nothing moves".into()),
            Ok(Value::Object(m)) => m.contains_key(PIECE).then(|| format!("the {PIECE} piece is uninstalled; nothing moves")),
            Ok(_) => Some("the pieces off document is unreadable; nothing moves".into()),
        }
    }

    /// What one step reads: these settings at `now`, over this owner's estate.
    pub fn ctx<'a>(&self, settings: &'a Settings, now: f64, liveness: &'a LivenessFn, roster: &'a RosterFn) -> Ctx<'a> {
        Ctx::new(settings, &self.global, &self.chat_dir, &self.fab_global, liveness, roster, now, crate::gc_retain::expand_user("~"))
    }

    /// gen3 compose.py verify_ledgers: verify the task ledger and the Follow ledger through the one chain verifier,
    /// the Follow ledger under the lock its writers take; one owner's failure never hides the other's result.
    /// Scheduled passes (`!explicit`) extend the in-memory proven seal over newly appended bytes while inside
    /// `gcloop.ledger_full_verify_s`, and run a full cold proof from byte 0 when that clock elapses, when the setting
    /// is 0, when `explicit` is true, or whenever the seal cannot extend cleanly.
    fn ledger_verify(&self, settings: &Settings, now: f64, force_full: bool) -> (Vec<String>, Vec<String>) {
        let (mut lines, mut errors) = (Vec::new(), Vec::new());
        let full_verify_s = settings.int(LEDGER_FULL_VERIFY_S_KEY).max(0) as f64;
        match verify_ledger(&self.fab_global.join("tasks.jsonl"), None, &self.proven, now, full_verify_s, force_full) {
            Ok(VerifyMode::Cold) => lines.push("ledger-verify: tasks cold prefix verification passed".to_string()),
            Ok(VerifyMode::Incremental) => lines.push("ledger-verify: tasks incremental prefix verification passed".to_string()),
            Err(e) => errors.push(format!("tasks UNKNOWN: OSError: {e}")),
        }
        let name = settings.value("follow.ledger_file").as_str().unwrap_or("follow.jsonl").to_string();
        let follow = self.global.join(name);
        match verify_ledger(&follow, Some(Duration::from_secs(30)), &self.proven, now, full_verify_s, force_full) {
            Ok(VerifyMode::Cold) => lines.push("ledger-verify: follow cold prefix verification passed".to_string()),
            Ok(VerifyMode::Incremental) => lines.push("ledger-verify: follow incremental prefix verification passed".to_string()),
            Err(e) => errors.push(format!("follow UNKNOWN: OSError: {e}")),
        }
        (lines, errors)
    }

    /// One step's outcome (gen3 Owner.run_step) over `ctx`, the reads its witness took; never fails. `walk` is the room walk
    /// a cut left and where this one is kept.
    #[allow(clippy::too_many_arguments)]
    pub fn run_step(&self, ctx: &Ctx, step: &str, apply: bool, idle_days: Option<f64>, explicit: bool, reap: &crate::gc_trash::Opts,
                   walk: Option<crate::gc_work::Walk>) -> StepOutcome {
        let (settings, now) = (ctx.settings, ctx.now);
        let (began_wall, began_cpu) = (Instant::now(), thread_time());
        let mut out = StepOutcome::base(step);
        let plural = |n: usize, one: &str, many: &str| if n == 1 { one.to_string() } else { many.to_string() };
        // A settings.json that is present but unreadable or unparseable dropped every override —
        // gc.protected_paths among them — to catalog defaults. Every step that can move or delete
        // refuses, dry or applying, rather than act on fences the host did not set; ledger-verify
        // judges the ledgers, not the estate, so it still runs.
        if step != "ledger-verify" {
            if let Some(why) = settings.broken() {
                out.error = Some(format!("settings.json {why}; {step} refuses to run on catalog defaults"));
                out.fatal = true;
                out.ok = false;
                out.cpu_s = round3(thread_time() - began_cpu);
                out.wall_s = round3(began_wall.elapsed().as_secs_f64());
                apply_cpu_budget_alarm(&mut out, settings.number(STEP_CPU_BUDGET_KEY));
                return out;
            }
        }
        match step {
            "ledger-verify" => {
                let (lines, errors) = self.ledger_verify(settings, now, explicit);
                out.lines = lines;
                if !errors.is_empty() {
                    out.error = Some(errors.join("; "));
                }
            }
            "retention" => {
                let live = apply && (explicit || settings.bool(RETENTION_AUTO_APPLY));
                let mut trash = Trash::of(settings, now);
                let got = crate::gc_retain::run(ctx, &mut trash, live);
                out.acts = got.acts.iter().map(|(a, b)| pair(a, b)).collect();
                out.would = got.would.iter().map(|(a, b)| pair(a, b)).collect();
                out.lines = got.lines;
                if !live && apply {
                    out.lines.push(format!("retention: report only ({RETENTION_AUTO_APPLY} is off); `fleet gc --step retention --apply` applies"));
                }
                if got.errors > 0 {
                    out.error = Some(format!("{} stream error{}", got.errors, plural(got.errors, "", "s")));
                    out.items_failed(got.failed);
                }
            }
            "retire-rooms" => {
                let live = apply && (explicit || settings.bool(RETIRE_ROOMS_AUTO_APPLY));
                let mut trash = Trash::of(settings, now);
                let store = fleetd_chat::ChatStore::new(&self.chat_dir, &self.chat_root);
                let got = crate::gc_rooms::run(ctx, &mut trash, live, &crate::gc_rooms::Locks { store: &store }, idle_days);
                out.acts = got.acts.iter().map(|(a, b)| pair(a, b)).collect();
                out.would = got.would.iter().map(|(a, b)| pair(a, b)).collect();
                out.lines = got.lines;
                out.due = got.due;
                if !live && apply {
                    out.lines.push(format!("retire-rooms: report only ({RETIRE_ROOMS_AUTO_APPLY} is off); `fleet gc --step retire-rooms --apply` applies"));
                }
                if got.errors > 0 {
                    out.error = Some(format!("{} room{} refused", got.errors, plural(got.errors, "", "s")));
                    out.items_failed(got.failed);
                }
            }
            "trash-reap" => {
                // Only a reviewed dry manifest arms a deletion; a pass without one, scheduled or asked, only reports.
                let live = apply && reap.manifest.is_some();
                // The loop's own pass keeps the fill history its alarm bar is measured from (crate::disk_fill), beside
                // the pass manifests in the trash reap's record dir.
                let reap = crate::gc_trash::Opts {
                    fill_state: reap.fill_state.clone()
                        .or_else(|| Some(crate::gc_trash::manifest_dir(settings, &self.global).join(crate::disk_fill::STATE_NAME))),
                    ..reap.clone()
                };
                let got = crate::gc_trash::run(settings, live, now, &self.global, &reap, None);
                out.acts = got.acts.iter().map(|(a, b)| pair(a, b)).collect();
                out.would = got.would.iter().map(|(a, b)| pair(a, b)).collect();
                out.lines = got.lines;
                out.due = got.due;
                out.extra.insert("manifest".into(), got.manifest.map(Value::String).unwrap_or(Value::Null));
                out.extra.insert("mode".into(), got.mode.map(Value::String).unwrap_or(Value::Null));
                out.extra.insert("totals".into(), Value::Object(got.totals));
                out.extra.insert("roots".into(), Value::Array(got.roots));
                out.extra.insert("roots_totals".into(), Value::Object(got.roots_totals));
                out.extra.insert("approved".into(), got.approved.unwrap_or(Value::Null));
                if !live && apply {
                    out.lines.push("trash-reap: report only (no reviewed manifest; trash.reap_apply no longer arms a deletion); `fleet gc --step trash-reap --apply --manifest PATH --manifest-sha256 HEX` deletes that dry pass's entries".into());
                }
                if got.errors > 0 {
                    out.error = Some(format!("{} trash action{} failed", got.errors, plural(got.errors, "", "s")));
                }
                if let (true, Some(said)) = (!reap.roots.is_empty() || reap.manifest.is_some(), got.refused.as_ref()) {
                    out.error = Some(format!("trash-reap refused: {said}"));
                    out.fatal = true;
                }
            }
            "disk" => {
                let live = apply && (explicit || settings.bool("disk.auto_apply"));
                let got = crate::gc_disk::run(settings, live, now, &self.global);
                out.acts = got.acts;
                out.would = got.would;
                out.lines = got.lines;
                if !live && apply {
                    out.lines.push("disk: report only (disk.auto_apply is off); `fleet gc --step disk --apply` applies".into());
                }
                if got.errors > 0 {
                    out.error = Some(format!("{} disk action{} failed", got.errors, plural(got.errors, "", "s")));
                }
            }
            "settings-lapse" => {
                // A lapse writes back only what every store read already answers, one ledger row a key: no gate of its own;
                // a pass that does not apply reports. Off is gcloop.steps without it.
                let got = crate::settings_lapse::run(&self.global, &self.fab_global, now, apply);
                out.acts = got.acts.iter().map(|(a, b)| pair(a, b)).collect();
                out.would = got.would.iter().map(|(a, b)| pair(a, b)).collect();
                out.lines = got.lines;
                if got.errors > 0 {
                    out.error = Some(format!("{} override{} did not lapse", got.errors, plural(got.errors, "", "s")));
                }
            }
            "seat-archive" => {
                let live = apply && (explicit || !settings.bool(crate::seat_archive::REPORT_ONLY));
                let got = self.seat_archive(settings, now, live);
                out.acts = got.acts.iter().map(|(a, b)| pair(a, b)).collect();
                out.would = got.would.iter().map(|(a, b)| pair(a, b)).collect();
                out.lines = got.lines;
                if !live && apply {
                    out.lines.push(format!("seat-archive: report only ({} is on); `fleet gc --step seat-archive --apply` applies", crate::seat_archive::REPORT_ONLY));
                }
                if got.errors > 0 {
                    out.error = Some(format!("{} seat book{} unreadable", got.errors, plural(got.errors, "", "s")));
                }
            }
            ORCA_PROJECTS => {
                let duty = fleetd_seats::SeatsDuty::new(&self.global, &self.chat_root, Some(self.chat_dir.clone()));
                let (mode, bad) = duty.host_projects_mode();
                out.lines.extend(bad);
                if mode == fleetd_seats::hostprojects::Mode::Off && !explicit {
                    out.lines.push(format!("{ORCA_PROJECTS}: off ({} is off); nothing read", fleetd_seats::hostprojects::MODE_KEY));
                } else {
                    let live = apply && (explicit || mode == fleetd_seats::hostprojects::Mode::On);
                    let got = duty.host_projects(live);
                    let why = |p: &fleetd_seats::host::Project| format!("Orca project {} ({}): its folder is gone", p.name, p.id);
                    out.acts = got.removed.iter().map(|p| pair(&p.path, &why(p))).collect();
                    if !live {
                        out.would = got.missing.iter().map(|p| pair(&p.path, &why(p))).collect();
                    }
                    out.lines.extend(got.lines.iter().cloned());
                    out.extra.insert("projects".into(), json!(got.projects));
                    out.extra.insert("missing".into(), json!(got.missing.len()));
                    if apply && !live && !got.missing.is_empty() {
                        out.lines.push(format!("{ORCA_PROJECTS}: report only ({} is {}); `fleet gc --step {ORCA_PROJECTS} --apply` removes them", fleetd_seats::hostprojects::MODE_KEY, mode.word()));
                    }
                    if let Some(why) = &got.unread {
                        out.error = Some(format!("the project list did not read: {why}"));
                    } else if !got.failed.is_empty() {
                        out.error = Some(format!("{} project{} not removed", got.failed.len(), plural(got.failed.len(), "", "s")));
                    }
                }
            }
            "memory-gc" => {
                let mg = crate::memory_gc::MemoryGcSettings::from_settings(settings);
                let home = self.fleet_home.to_string_lossy().into_owned();
                let env_home = std::env::var("HOME").ok();
                let roots = crate::memory_gc::home_roots(&mg, Some(&home), None, env_home.as_deref());
                let dirs = crate::memory_gc::folders(&roots);
                let got = crate::memory_gc::run_dirs(&dirs, now, &mg, &roots, env_home.as_deref());
                out.would = got.would.iter().map(|w| json!(w)).collect();
                out.lines = crate::memory_gc::format_report(&got);
                out.due = Some(got.due);
                if got.errors > 0 {
                    out.error = Some(format!("{} memory folder{} refused", got.errors, plural(got.errors, "", "s")));
                }
            }
            "pack-index" => match crate::gc_work::repos(settings, &self.global, &self.fab_global) {
                Err(e) => out.error = Some(e),
                Ok(repos) => {
                let got = crate::gc_packs::run(&repos.roots, &run_git, apply);
                out.acts = got.acts.iter().map(|(a, b)| pair(a, b)).collect();
                out.would = got.would.iter().map(|(a, b)| pair(a, b)).collect();
                out.lines = got.lines;
                if got.errors > 0 {
                    out.error = Some(format!("{} repositor{} not indexed", got.errors, plural(got.errors, "y", "ies")));
                    out.items_failed(got.failed);
                }
                }
            },
            "worktree-gc" | "work-gc" | "work-reap" => match crate::gc_work::repos(settings, &self.global, &self.fab_global) {
                Err(e) => out.error = Some(e),
                Ok(repos) => {
                    // A scheduled pass collects only when gcloop.worktree_auto_apply is on (gen3's key for scheduled
                    // landed-worktree collection, whose rooms are work-gc's); an explicit --apply always collects.
                    let live = apply && (explicit || settings.bool(WORKTREE_AUTO_APPLY));
                    let mut got = match step {
                        "worktree-gc" => crate::gc_work::worktree_gc(&repos),
                        "work-gc" => crate::gc_work::work_gc_walk(&repos, &self.global, &self.fab_global, live, now as i64, reap.audit, &|| self.panes(), walk),
                        _ => crate::gc_work::work_reap(),
                    };
                    if step == "work-gc" && apply && !live {
                        got.lines.push(format!("work-gc: report only ({WORKTREE_AUTO_APPLY} is off); `fleet gc --step work-gc --apply` collects"));
                    }
                    out.acts = got.acts;
                    out.would = got.would;
                    out.lines = got.lines;
                    if step == "work-gc" {
                        out.extra.insert("judged_rooms".into(), json!(got.judged_rooms));
                        if let Some(bound) = got.trash_bound {
                            out.extra.insert("trash_bound".into(), bound);
                        }
                        if !got.counts.is_empty() {
                            out.extra.insert("counts".into(), Value::Object(got.counts));
                        }
                        if let Some(max_def) = got.status_deferred_max_passes {
                            out.extra.insert("status_deferred_max_passes".into(), json!(max_def));
                        }
                    }
                    if step == "worktree-gc" {
                        out.extra.insert("plans".into(), json!([]));
                    } else if got.errors > 0 {
                        let count = format!("{} native {step} operations refused", got.errors);
                        let details: Vec<String> = got.refusals.iter().filter_map(|r| {
                            Some(format!("{}: {}", r.get("path")?.as_str()?, r.get("reason")?.as_str()?))
                        }).collect();
                        out.error = Some(if details.is_empty() {
                            out.lines.iter().find(|l| l.contains("not a regular file") || l.contains("rotation cursor")).cloned().unwrap_or(count)
                        } else {
                            format!("{count}: {}", details.join("; "))
                        });
                        if got.refusals.len() == got.errors {
                            let word = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
                            out.items_failed(got.refusals.iter().map(|r| (word(r, "path"), word(r, "reason"))).collect());
                        }
                        if !got.refusals.is_empty() {
                            out.extra.insert("refusals".into(), Value::Array(got.refusals));
                        }
                    }
                    if step != "work-reap" {
                        // The registry rows this step could not prove and so skipped: named in the status and the summary row.
                        let rows: Vec<Value> = repos.unprovable.iter().map(|(n, p, w)| json!(format!("{n} {p} ({w})"))).collect();
                        out.extra.insert("skipped_rows".into(), Value::Array(rows));
                    }
                }
            },
            other => out.error = Some(format!("ValueError: no gc step named '{other}'")),
        }
        out.ok = out.error.is_none();
        out.cpu_s = round3(thread_time() - began_cpu);
        out.wall_s = round3(began_wall.elapsed().as_secs_f64());
        apply_cpu_budget_alarm(&mut out, settings.number(STEP_CPU_BUDGET_KEY));
        out
    }

    /// The seat-archive step over the front's own register, each seat's verdict read against one process census walk;
    /// an incomplete census reads every seat Unknown, so nothing is archived on it.
    fn seat_archive(&self, settings: &Settings, now: f64, live: bool) -> crate::seat_archive::Got {
        let duty = fleetd_seats::SeatsDuty::new(&self.global, &self.chat_root, Some(self.chat_dir.clone()));
        let register = fleetd_seats::record::Register::new(self.chat_root.join("seats"), self.global.join("seats"))
            .with_global_dir(self.global.clone())
            .with_chat(Some(self.chat_dir.clone()));
        let census = duty.walk_census();
        let proc_root = Path::new("/proc");
        let verdict = |seat: &str| -> Result<String, String> {
            if !census.complete() {
                return Err("the process census is incomplete".into());
            }
            duty.verdict_with(seat, &census, proc_root).map(|(v, _)| v.state.to_owned())
        };
        crate::seat_archive::run(&self.global, &register, settings, now, live, &verdict)
    }

    /// Whether `step` moves anything in this pass: an applying one, past the gate a scheduled pass reads.
    fn step_live(settings: &Settings, step: &str, apply: bool, explicit: bool) -> bool {
        let gate = match step {
            "retention" => RETENTION_AUTO_APPLY,
            "retire-rooms" => RETIRE_ROOMS_AUTO_APPLY,
            _ => return apply,
        };
        apply && (explicit || settings.bool(gate))
    }

    /// Why a scheduled pass skips a step (gen3 Owner._skip): its inputs read as they did at its last run, that run failed
    /// at nothing but items, its own next-due time has not come, and it ran less than `gcloop.max_skip_s` ago. An unknown
    /// witness, or a walk a cut left, runs it.
    fn skip(settings: &Settings, kept: &Map<String, Value>, seen: Option<&str>, now: f64) -> Option<String> {
        let is = |key: &str| kept.get(key).and_then(Value::as_bool) == Some(true);
        let at = |key: &str| kept.get(key).and_then(valid_stamp);
        let same = seen.is_some() && kept.get("witness").and_then(Value::as_str) == seen;
        if !same || kept.contains_key("cursor") || !(is("ok") || is("partial")) || at("due").is_some_and(|due| now >= due) {
            return None;
        }
        let ran = at("ran_at").filter(|ran| now - ran < settings.number("gcloop.max_skip_s"))?;
        let said = fleetd_infra::time::UtcTimestamp::from_unix_parts(ran as i64, 0).map(|t| t.format_utc_seconds()).unwrap_or_default();
        Some(format!("inputs unchanged since {said}"))
    }

    /// gen3 Owner._pass with `force`: every step runs (a verb's pass never skips on its witness).
    pub fn run_pass(&self, steps: &[String], apply: bool, post: bool, idle_days: Option<f64>, reap: &crate::gc_trash::Opts) -> Vec<StepOutcome> {
        self.run_pass_with(steps, apply, post, true, idle_days, reap)
    }

    /// Run one pass; `explicit = false` honors scheduled-pass auto-apply guards (`gcloop.retention_auto_apply`,
    /// `gcloop.retire_rooms_auto_apply`, `disk.auto_apply`, `gcloop.worktree_auto_apply`; trash-reap moves only on a
    /// reviewed manifest), while `explicit = true` is a manual verb run.
    pub fn run_pass_with(
        &self,
        steps: &[String],
        apply: bool,
        post: bool,
        explicit: bool,
        idle_days: Option<f64>,
        reap: &crate::gc_trash::Opts,
    ) -> Vec<StepOutcome> {
        self.run_pass_with_cpu_clock(steps, apply, post, explicit, idle_days, reap, &thread_time)
    }

    /// Like [`Self::run_pass_with`], reading per-step thread CPU seconds from `cpu_now` (production passes `thread_time`).
    #[allow(clippy::too_many_arguments)]
    pub fn run_pass_with_cpu_clock(
        &self,
        steps: &[String],
        apply: bool,
        post: bool,
        explicit: bool,
        idle_days: Option<f64>,
        reap: &crate::gc_trash::Opts,
        cpu_now: &dyn Fn() -> f64,
    ) -> Vec<StepOutcome> {
        let settings = self.settings();
        let steps: Vec<&String> = steps.iter().filter(|s| ALL_STEPS.contains(&s.as_str())).collect();
        if steps.is_empty() {
            return Vec::new();
        }
        let (mut state, state_err) = match self.load_state() {
            Ok(s) => (s, None),
            Err(why) => (Self::fresh_state(), Some(why)),
        };
        if let Some(off) = self.piece_off() {
            state.insert("piece_off".into(), json!(off));
            return steps.iter().map(|s| StepOutcome { skipped: Some(off.clone()), ..StepOutcome::base(s) }).collect();
        }
        state.remove("piece_off");
        let audit_every = settings.int(TRASH_SIZE_AUDIT_EVERY_KEY);
        let mut outcomes = Vec::new();
        for step in steps {
            let step_now = crate::unix_now_f64();
            let prev_audit_at = state
                .get("steps")
                .and_then(Value::as_object)
                .and_then(|sm| sm.get(step.as_str()))
                .and_then(|rec| rec.get("trash_audit_at"))
                .and_then(valid_stamp);
            let is_trash_step = matches!(step.as_str(), "work-gc" | "trash-reap");
            let do_audit = is_trash_step && (reap.audit || audit_due(prev_audit_at, step_now, audit_every));
            let kept = state.get("steps").and_then(|s| s.get(step.as_str())).and_then(Value::as_object).cloned().unwrap_or_default();
            let (liveness, roster) = (self.liveness.clone(), self.roster.clone());
            let ctx = self.ctx(&settings, step_now, &*liveness, &*roster);
            let began = cpu_now();
            let seen = if apply {
                crate::gc_witness::of(step, &ctx, Self::step_live(&settings, step, apply, explicit), idle_days)
            } else {
                None
            };
            let witness_cpu = round3(cpu_now() - began);
            // An unchanged witness never skips a step while settings.json is broken: the pass must
            // run far enough to refuse and say why, not skip silently on catalog-default fences.
            let skippable = step.as_str() == "ledger-verify" || settings.broken().is_none();
            if let Some(why) = Self::skip(&settings, &kept, seen.as_deref(), step_now).filter(|_| apply && !explicit && skippable) {
                // The witness read completes the step's scheduled pass though its unchanged work did not run.
                if let Some(Value::Object(rec)) = state.get_mut("steps").and_then(|s| s.get_mut(step.as_str())) {
                    rec.extend([("last_pass", json!(step_now)), ("skipped_at", json!(step_now)), ("skip_why", json!(why))].map(|(k, v)| (k.to_owned(), v)));
                }
                outcomes.push(StepOutcome { skipped: Some(why), cpu_s: witness_cpu, ..StepOutcome::base(step) });
                if state_err.is_none() {
                    self.save_state(&state, &mut outcomes);
                }
                continue;
            }
            let mut step_reap = reap.clone();
            step_reap.audit = do_audit;
            let step_began_cpu = cpu_now();
            let mut got = {
                // The walk goes to disk as it moves, beside the step's last finished record; a write that fails leaves the
                // walk running. The finished step's new record carries no cursor.
                let mut save = |walk: &Value| {
                    if let Some(Value::Object(steps)) = state.get_mut("steps") {
                        if let Value::Object(rec) = steps.entry(step.clone()).or_insert_with(|| json!({})) {
                            rec.insert("cursor".into(), walk.clone());
                        }
                    }
                    if state_err.is_none() {
                        self.save_state(&state, &mut Vec::new());
                    }
                };
                let walk = apply.then(|| crate::gc_work::Walk { cursor: kept.get("cursor"), save: &mut save });
                self.run_step(&ctx, step, apply, idle_days, explicit, &step_reap, walk)
            };
            if got.extra.remove("cpu_budget_alarm").is_some() {
                got.lines.pop();
            }
            got.cpu_s = round3(cpu_now() - step_began_cpu);
            apply_cpu_budget_alarm(&mut got, settings.number(STEP_CPU_BUDGET_KEY));
            got.witness_cpu_s = Some(witness_cpu);
            let partial = got.extra.contains_key("partial");
            got.failed_again = partial && got.extra.get("failed") == kept.get("failed");
            if apply {
                let acts: Vec<Value> = got.acts.iter().take(20).cloned().collect();
                if let Some(Value::Object(sm)) = state.get_mut("steps") {
                    sm.insert(step.clone(), json!({"last_pass": step_now, "ran_at": step_now, "ok": got.ok, "error": got.error,
                        "acts": got.acts.len(), "witness": seen.filter(|_| got.ok || partial), "due": got.due, "cpu_s": got.cpu_s, "wall_s": got.wall_s,
                        "rss_kb": null, "last_acts": acts}));
                    if let Some(Value::Object(rec)) = sm.get_mut(step.as_str()) {
                        for key in ["skipped_rows", "counts", "refusals", "cpu_budget_alarm", "partial", "failed"] {
                            if let Some(value) = got.extra.get(key) {
                                rec.insert(key.into(), value.clone());
                            }
                        }
                        if is_trash_step {
                            if do_audit || (prev_audit_at.is_none() && audit_every > 0) {
                                rec.insert("trash_audit_at".into(), json!(step_now));
                            } else if let Some(prev) = prev_audit_at {
                                rec.insert("trash_audit_at".into(), json!(prev));
                            }
                        }
                    }
                }
            }
            outcomes.push(got);
            if apply && state_err.is_none() {
                // gen3 hotfix (gcloop _checkpoint): a finished step's record is on disk before the next step starts.
                self.save_state(&state, &mut outcomes);
            }
        }
        if apply {
            let done_at = crate::unix_now_f64();
            let any_ok = outcomes.iter().any(|o| o.ok);
            state.insert("last_pass".into(), json!(done_at));
            if any_ok {
                state.insert("last_ok_pass".into(), json!(done_at));
            }
            if post {
                if let Some(post_rec) = self.announce(&settings, &outcomes) {
                    state.insert("last_post".into(), post_rec);
                }
                if let Some(cpu_rec) = self.announce_cpu_budget(&settings, &outcomes) {
                    state.insert("last_cpu_alarm".into(), cpu_rec);
                }
            }
            if let Some(why) = state_err {
                let mut o = StepOutcome::base("state");
                o.ok = false;
                o.error = Some(why);
                outcomes.push(o);
            } else {
                let before_save = outcomes.len();
                self.save_state(&state, &mut outcomes);
                if any_ok && outcomes.len() == before_save {
                    self.clear_stale_alarm(done_at);
                }
            }
        }
        outcomes
    }

    /// Write the pass's state through the one atomic write. It runs after each applying step and at the pass's end, so a
    /// resident stopped mid-pass keeps every step that finished (gen3 12-05: a 78-min pass under 30-46-min front lives never
    /// finished, and each start ran it again from its first step). A failed write is an outcome row, never a raise.
    fn save_state(&self, state: &Map<String, Value>, outcomes: &mut Vec<StepOutcome>) {
        let text = fleetd_infra::pyjson::dumps_value(&Value::Object(state.clone()), Some(1), true);
        let saved = std::fs::create_dir_all(self.global.join(".state")).and_then(|_| atomic_write_bytes(&self.state_path(), text.as_bytes()));
        if let Err(e) = saved {
            let mut o = StepOutcome::base("state");
            o.ok = false;
            o.error = Some(format!("state not saved: {}", crate::py_os_error(&e, None)));
            outcomes.push(o);
        }
    }

    /// One FYI row when a step acted, failed, or raised a room-count ALARM; a failed post is noted, never raised. An item's
    /// failure is said once: a step that could not do the same items as its last run says nothing new about them.
    fn announce(&self, settings: &Settings, outcomes: &[StepOutcome]) -> Option<Value> {
        let moved: Vec<&StepOutcome> = outcomes.iter().filter(|o| {
            !o.acts.is_empty() || (o.error.is_some() && !o.failed_again) || !step_alarms(o.extra.get("counts").and_then(Value::as_object)).is_empty()
        }).collect();
        let post = self.post.as_ref()?;
        if moved.is_empty() { return None; }
        let parts: Vec<String> = moved.iter().map(|o| {
            let mut bit = format!("{} {}", o.step, o.acts.len());
            if let Some(e) = &o.error { bit.push_str(&format!(" (failed: {})", e.chars().take(160).collect::<String>())); }
            let alarms = step_alarms(o.extra.get("counts").and_then(Value::as_object));
            if !alarms.is_empty() { bit.push_str(&format!(" (ALARM: {})", alarms.join("; "))); }
            bit
        }).collect();
        let text = format!("[FYI] gc pass: {} — `fleet gc --status` has each step", parts.join("; "));
        let now = crate::unix_now_f64();
        Some(match post(&settings.text("gcloop.room"), &text) {
            Ok(()) => json!({"at": now, "sent": true}),
            Err(e) => json!({"at": now, "sent": false, "why": e}),
        })
    }

    /// Emit ONE `[ALARM]` row per pass whenever one or more steps exceeded `gcloop.step_cpu_budget_s`.
    fn announce_cpu_budget(&self, settings: &Settings, outcomes: &[StepOutcome]) -> Option<Value> {
        let breached: Vec<(&StepOutcome, &Map<String, Value>)> = outcomes
            .iter()
            .filter_map(|o| Some((o, o.extra.get("cpu_budget_alarm")?.as_object()?)))
            .collect();
        if breached.is_empty() {
            return None;
        }
        let post = self.post.as_ref()?;
        let parts: Vec<String> = breached
            .iter()
            .map(|(o, alarm)| {
                let budget = alarm.get("budget_s").and_then(Value::as_f64).unwrap_or(0.0);
                format!(
                    "{} {:.2} CPU-s > {STEP_CPU_BUDGET_KEY} ({}s, wall {:.1}s)",
                    o.step,
                    o.cpu_s,
                    crate::py_g(budget),
                    o.wall_s
                )
            })
            .collect();
        let steps: Vec<&str> = breached.iter().map(|(o, _)| o.step.as_str()).collect();
        let room = {
            let alerts = settings.text("chat.alerts_room");
            if alerts.trim().is_empty() { settings.text("gcloop.room") } else { alerts }
        };
        let text = format!("[ALARM] gc step cpu budget exceeded: {} — check `fleet gc --status`", parts.join("; "));
        let now = crate::unix_now_f64();
        Some(match post(&room, &text) {
            Ok(()) => json!({"at": now, "sent": true, "steps": steps}),
            Err(e) => json!({"at": now, "sent": false, "why": e, "steps": steps}),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VerifyMode {
    Cold,
    Incremental,
}

const PROVEN_CACHE_MAX: usize = 64;

fn evict_proven(proven: &ProvenLedgers, path: &Path) {
    proven.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
}

fn store_proven(proven: &ProvenLedgers, path: &Path, entry: ProvenLedger) {
    let mut guard = proven.lock().unwrap_or_else(|e| e.into_inner());
    if !guard.contains_key(path) && guard.len() >= PROVEN_CACHE_MAX {
        if let Some(oldest) = guard.keys().next().cloned() {
            guard.remove(&oldest);
        }
    }
    guard.insert(path.to_path_buf(), entry);
}

/// Verify one chained ledger, resuming from its in-memory proven `(dev, ino, offset, seal)` when inside
/// `full_verify_s` and `!force_full`, or rehashing cold from byte 0 (`fleetd_tasks::chain::verify`) when due,
/// forced, or whenever `chain::extend` cannot extend the prefix cleanly. Under `<path>.lock` when `lock_wait` asks
/// for the writers' lock. A ledger not written yet verifies empty.
fn verify_ledger(
    path: &Path,
    lock_wait: Option<Duration>,
    proven: &ProvenLedgers,
    now: f64,
    full_verify_s: f64,
    force_full: bool,
) -> Result<VerifyMode, String> {
    let _held = match lock_wait {
        None => None,
        Some(wait) => {
            let lock = PathBuf::from(format!("{}.lock", path.display()));
            Some(fleetd_infra::fs::LockGuard::exclusive_until(&lock, Instant::now() + wait, Duration::from_millis(5))
                .map_err(|_| "native task ledger verification lock unavailable".to_string())?)
        }
    };
    let file = match fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_proven(proven, path);
            return Ok(VerifyMode::Cold);
        }
        Err(e) => {
            evict_proven(proven, path);
            return Err(crate::py_os_error(&e, Some(&path.to_string_lossy())));
        }
    };
    let chain = PathBuf::from(format!("{}.chain", path.display()));
    if !force_full && full_verify_s > 0.0 && now.is_finite() {
        let cached = proven.lock().unwrap_or_else(|e| e.into_inner()).get(path).cloned();
        if let Some(mut entry) = cached {
            if entry.full_verified_at.is_finite() && now >= entry.full_verified_at && (now - entry.full_verified_at) < full_verify_s {
                let size = file.metadata().map_err(|e| crate::py_os_error(&e, Some(&path.to_string_lossy())))?.len();
                match fleetd_tasks::chain::extend(&mut entry.seal, &file, &chain, size) {
                    Ok(true) => {
                        store_proven(proven, path, entry);
                        return Ok(VerifyMode::Incremental);
                    }
                    Ok(false) => {}
                    Err(e) => {
                        evict_proven(proven, path);
                        return Err(e);
                    }
                }
            }
        }
    }
    match fleetd_tasks::chain::verify(&file, path, &chain) {
        Ok(seal) => {
            if now.is_finite() {
                store_proven(proven, path, ProvenLedger { seal, full_verified_at: now });
            }
            Ok(VerifyMode::Cold)
        }
        Err(e) => {
            evict_proven(proven, path);
            Err(e)
        }
    }
}

/// gen3 gcloop._git: `git -C repo args`, bounded at 60 s; a non-zero exit raises with git's stderr.
pub fn run_git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(repo).args(args);
    let got = fleetd_infra::child::bounded(&mut cmd, None, Duration::from_secs(60)).map_err(|e| crate::py_os_error(&e, None))?;
    let Some(status) = got.status else {
        return Err(format!("Command '{}' timed out after 60 seconds", args.join(" ")));
    };
    if !status.success() {
        let err: String = got.err_text().trim().chars().take(200).collect();
        return Err(format!("git {} in {}: {err}", args.first().unwrap_or(&""), repo.display()));
    }
    Ok(got.out_text())
}

// ---------------------------------------------------------------------------
// passes and the verb
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct PassResult {
    pub outcomes: Option<Vec<StepOutcome>>,
    pub error: Option<String>,
}

/// What one pass was asked to do. A request joins a running pass only when it asks for exactly this; any other is
/// refused busy, so a scoped dry request never answers with another request's report (task/13612, codex 2ec56321).
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub steps: Vec<String>,
    pub apply: bool,
    pub explicit: bool,
    pub reap: crate::gc_trash::Opts,
    pub idle_days: Option<f64>,
}

impl Request {
    pub fn new(steps: Vec<String>, apply: bool, explicit: bool, mut reap: crate::gc_trash::Opts, idle_days: Option<f64>) -> Request {
        reap.roots.sort();
        reap.roots.dedup();
        Request { steps, apply, explicit, reap, idle_days }
    }

    pub fn json(&self) -> Value {
        json!({ "steps": self.steps, "apply": self.apply, "explicit": self.explicit, "early": self.reap.early,
                "roots": self.reap.roots.iter().map(|r| r.to_string_lossy().into_owned()).collect::<Vec<_>>(), "idle_days": self.idle_days,
                "manifest": self.reap.manifest.as_ref().map(crate::gc_trash::Approved::json) })
    }

    fn said(&self) -> String {
        let mut bits = vec![if self.steps.is_empty() { "no step".into() } else { self.steps.join(", ") },
                            (if self.apply { "apply" } else { "dry" }).to_string(),
                            (if self.explicit { "asked" } else { "scheduled" }).to_string()];
        if self.reap.early {
            bits.push("early".into());
        }
        if !self.reap.roots.is_empty() {
            bits.push(format!("roots {}", self.reap.roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(" ")));
        }
        if let Some(a) = &self.reap.manifest {
            bits.push(format!("manifest {} sha256 {}", a.path.display(), a.sha256));
        }
        if let Some(d) = self.idle_days {
            bits.push(format!("idle days {}", crate::py_g(d)));
        }
        bits.join(", ")
    }
}

/// How a request met the owner: it started a pass, joined the identical one running, or found another request running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    Started,
    Joined,
    Busy,
}

pub struct Pass {
    pub id: u64,
    pub request: Request,
    pub started_at: f64,
    done: Arc<(Mutex<Option<PassResult>>, Condvar)>,
    /// Active `GcCli::wait` followers on this pass, notified on waiter entry.
    pub waiters: Arc<(Mutex<usize>, Condvar)>,
}

impl Pass {
    /// Publish the pass's result and wake every request waiting on it.
    pub fn complete(&self, result: PassResult) {
        let (lock, cvar) = &*self.done;
        let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(result);
        cvar.notify_all();
    }
}

/// RAII drop-guard for `fleetd-gcloop`'s worker thread: guarantees `pass.complete(...)` runs even on unwind so
/// `GcCli::active` can never stay permanently wedged with `done == None`.
struct CompleteOnDrop {
    pass: Option<Arc<Pass>>,
}

impl CompleteOnDrop {
    fn new(pass: Arc<Pass>) -> Self {
        Self { pass: Some(pass) }
    }

    fn finish(mut self, result: PassResult) {
        if let Some(pass) = self.pass.take() {
            pass.complete(result);
        }
    }
}

impl Drop for CompleteOnDrop {
    fn drop(&mut self) {
        if let Some(pass) = self.pass.take() {
            pass.complete(PassResult { outcomes: None, error: Some("gc pass thread panicked".into()) });
        }
    }
}

pub fn receipt_json(state: &str, pass: &Pass) -> Value {
    json!({ "state": state, "pass": pass.id, "started_at": pass.started_at, "steps": pass.request.steps, "apply": pass.request.apply })
}

/// A finished pass's verdicts; `joined` marks a request that joined the pass (each outcome names `joined_pass`, and stderr
/// says so), so a reader never takes a joined result for one its own request started.
fn format_outcomes(pass: &Pass, result: &PassResult, as_json: bool, joined: bool) -> CommandOutput {
    if let Some(error) = &result.error {
        return CommandOutput::err(1, format!("fleet gc: pass {} failed: {error}", pass.id), json!({ "pass": pass.id, "error": error }));
    }
    let outcomes = result.outcomes.as_deref().unwrap_or(&[]);
    let rc = i32::from(outcomes.iter().any(|o| o.error.is_some() && (o.fatal || NONZERO_ERR_STEPS.contains(&o.step.as_str()))));
    let payload = Value::Array(outcomes.iter().map(|o| {
        let mut row = o.json();
        if joined {
            row["joined_pass"] = json!(pass.id);
        }
        row
    }).collect());
    let stderr = if joined { format!("fleet gc: joined pass {} already running ({}); this is its result", pass.id, pass.request.said()) } else { String::new() };
    let text = if as_json {
        serde_json::to_string(&payload).unwrap_or_default()
    } else {
        let mut lines = Vec::new();
        for out in outcomes {
            lines.extend(out.lines.clone());
            if let Some(err) = &out.error {
                lines.push(format!("{}: {err}", out.step));
            }
        }
        lines.join("\n")
    };
    CommandOutput { rc, stdout: text, stderr, payload }
}

/// The resident's gc owner: the passes it keeps and the home it runs them over.
pub struct GcCli {
    pub home: GcHome,
    active: Mutex<Option<Arc<Pass>>>,
    kept: Mutex<BTreeMap<u64, Arc<Pass>>>,
    seq: Mutex<u64>,
}

impl GcCli {
    pub fn new(home: GcHome) -> Self {
        Self { home, active: Mutex::new(None), kept: Mutex::new(BTreeMap::new()), seq: Mutex::new(0) }
    }

    pub fn pass_record(&self, ident: u64) -> Option<Arc<Pass>> {
        self.kept.lock().ok()?.get(&ident).cloned()
    }

    pub fn kept_passes(&self) -> usize {
        self.kept.lock().map(|k| k.len()).unwrap_or(0)
    }

    pub fn current_result(pass: &Pass) -> Option<PassResult> {
        pass.done.0.lock().ok()?.clone()
    }

    pub fn is_running(&self) -> bool {
        self.active
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|p| Self::current_result(p).is_none()))
            .unwrap_or(false)
    }

    /// Admit one request under the one `active` lock: the identical request running is Joined, any other running is
    /// Busy, else a new pass is published as active (Started) before the lock is let go. Nothing runs here.
    pub fn admit(&self, request: Request) -> (Admit, Arc<Pass>) {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(running) = active.as_ref().filter(|p| Self::current_result(p).is_none()) {
            let met = if running.request == request { Admit::Joined } else { Admit::Busy };
            return (met, Arc::clone(running));
        }
        let id = {
            let mut s = self.seq.lock().unwrap_or_else(|e| e.into_inner());
            *s += 1;
            *s
        };
        let pass = Arc::new(Pass {
            id,
            request,
            started_at: crate::unix_now_f64(),
            done: Arc::new((Mutex::new(None), Condvar::new())),
            waiters: Arc::new((Mutex::new(0), Condvar::new())),
        });
        *active = Some(Arc::clone(&pass));
        drop(active);
        if let Ok(mut kept) = self.kept.lock() {
            kept.insert(id, Arc::clone(&pass));
            while kept.len() > KEPT_PASSES_MAX {
                if let Some(oldest) = kept.keys().next().copied() {
                    kept.remove(&oldest);
                }
            }
        }
        (Admit::Started, pass)
    }

    /// Admit one request and, when it started a pass, hand that pass to the owner's own thread; answer at once.
    pub fn start_steps(&self, request: Request) -> (Admit, Arc<Pass>) {
        let (met, pass) = self.admit(request);
        if met != Admit::Started {
            return (met, pass);
        }
        let home = self.home.clone();
        let running = Arc::clone(&pass);
        let spawned = std::thread::Builder::new().name("fleetd-gcloop".into()).spawn(move || {
            let guard = CompleteOnDrop::new(Arc::clone(&running));
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let r = &running.request;
                home.run_pass_with(&r.steps, r.apply, r.apply, r.explicit, r.idle_days, &r.reap)
            }));
            match outcome {
                Ok(outcomes) => guard.finish(PassResult { outcomes: Some(outcomes), error: None }),
                Err(payload) => {
                    let detail = payload
                        .downcast_ref::<&str>()
                        .copied()
                        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                        .unwrap_or("unknown panic payload");
                    guard.finish(PassResult {
                        outcomes: None,
                        error: Some(format!("gc pass thread panicked: {detail}")),
                    });
                }
            }
        });
        if let Err(err) = spawned {
            pass.complete(PassResult { outcomes: None, error: Some(format!("failed to spawn fleetd-gcloop thread: {err}")) });
        }
        (Admit::Started, pass)
    }

    /// One non-blocking resident clock tick (`timer:pass:gc`): evaluates stale-loop liveness against
    /// `gcloop.max_skip_s` (latching an owner alarm on breach), starts a background scheduled pass for any
    /// due steps without blocking the bones clock, and returns the next wake delay.
    pub fn tick_resident(&self, now: f64, started_at: f64, push: Option<&AlarmPush>) -> ResidentTick {
        let settings = self.home.settings();
        let period = settings.int("gcloop.pass_every_s").max(60) as f64;
        let max_skip = settings.int("gcloop.max_skip_s").max(0) as f64;
        let watchdog_cap = if max_skip > 0.0 { (max_skip / 2.0).max(1.0) } else { period };
        let poll_s = 300.0_f64.min(period).min(watchdog_cap).max(1.0);
        if !self.home.is_mounted(&settings) || self.home.piece_off().is_some() {
            return ResidentTick { next_wake_s: period, action: TickAction::Disabled };
        }
        let alarm = self.home.check_stale_alarm(&settings, now, Some(started_at), push);
        if self.is_running() {
            let action = if alarm.stale.stale {
                TickAction::Stale(alarm.stale.reason.unwrap_or_else(|| "resident gc loop stale".into()))
            } else {
                TickAction::Running
            };
            return ResidentTick { next_wake_s: poll_s, action };
        }
        let due = self.home.due_steps(&settings, now);
        if !due.is_empty() {
            self.start_steps(Request::new(due, true, false, crate::gc_trash::Opts::default(), None));
            return ResidentTick { next_wake_s: poll_s, action: TickAction::Started };
        }
        let next = self.home.next_delay(&settings, now).max(1.0).min(watchdog_cap);
        let action = if alarm.stale.stale {
            TickAction::Stale(alarm.stale.reason.unwrap_or_else(|| "resident gc loop stale".into()))
        } else {
            TickAction::Idle
        };
        ResidentTick { next_wake_s: next, action }
    }

    pub fn wait(&self, pass: &Pass, bound_s: f64) -> Option<PassResult> {
        let (lock, cvar) = &*pass.done;
        let dur = Duration::try_from_secs_f64(bound_s.clamp(0.0, 31_536_000.0)).unwrap_or(Duration::ZERO);
        let deadline = Instant::now() + dur;
        let mut guard = lock.lock().ok()?;
        let (wlock, wcvar) = &*pass.waiters;
        {
            let mut w = wlock.lock().unwrap_or_else(|e| e.into_inner());
            *w = w.saturating_add(1);
            wcvar.notify_all();
        }
        let out = loop {
            if let Some(res) = guard.clone() {
                break Some(res);
            }
            let now = Instant::now();
            if now >= deadline {
                break None;
            }
            match cvar.wait_timeout(guard, deadline - now) {
                Ok((g, _)) => guard = g,
                Err(_) => break None,
            }
        };
        {
            let mut w = wlock.lock().unwrap_or_else(|e| e.into_inner());
            *w = w.saturating_sub(1);
        }
        out
    }

    /// `fleet gc` (gen3 gcloop.py `serve`). The resident mount gates scheduled and applying work. An
    /// explicitly dry, registered-root trash preview uses the same pass owner without enabling the scheduler.
    pub fn serve(&self, raw_args: &[&str], mounted: bool) -> CommandOutput {
        if asks_help(raw_args) {
            return CommandOutput::ok(GC_USAGE, json!({ "usage": GC_USAGE }));
        }
        let not_mounted = || CommandOutput::err(1, NOT_MOUNTED, json!({ "error": "not_mounted" }));
        // Preserve the resident-owner refusal even when parsing fails. Only a well-formed scoped
        // preview or a matching pass lookup may proceed past it.
        let usage = || if mounted { CommandOutput::err(2, GC_USAGE, json!({ "usage": GC_USAGE })) } else { not_mounted() };
        let as_json = raw_args.contains(&"--json");
        let mut args: Vec<&str> = raw_args.iter().copied().filter(|a| *a != "--json").collect();
        if args.contains(&"--install-timer") {
            return if mounted { CommandOutput::err(2, INSTALL_TIMER_MSG, json!({ "error": "install_timer" })) } else { not_mounted() };
        }
        if args == ["--status"] {
            if !mounted { return not_mounted(); }
            let settings = self.home.settings();
            let state_dir = self.home.global.join(".state");
            let now = crate::unix_now_f64();
            let mut doc = merge_status(&state_dir);
            let period = settings.int("gcloop.pass_every_s");
            let stale = stale_status(&doc, now, settings.int("gcloop.max_skip_s") as f64, period as f64, None);
            let alarm = read_alarm_state(&state_dir);
            let alarm_active = alarm.as_ref().and_then(|a| a.get("active")).and_then(Value::as_bool).unwrap_or(false);
            let alarm_paged = alarm.as_ref().and_then(|a| a.get("paged")).and_then(Value::as_bool).unwrap_or(false);
            let alarm_tripped_at = alarm.as_ref().and_then(|a| a.get("tripped_at")).cloned().unwrap_or(Value::Null);
            if stale.stale || alarm_active {
                doc.insert("liveness".into(), json!({
                    "stale": stale.stale, "age_s": stale.age_s, "max_skip_s": stale.threshold_s,
                    "last_ok_at": stale.last_ok_at, "reason": stale.reason,
                    "alarm_active": alarm_active, "alarm_paged": alarm_paged, "alarm_tripped_at": alarm_tripped_at,
                }));
            }
            if as_json {
                let val = Value::Object(doc);
                return CommandOutput::ok(serde_json::to_string(&val).unwrap_or_default(), val);
            }
            let lines = render_status_text(&doc, period, &settings.words("gcloop.steps").join(", "), now);
            return CommandOutput::ok(lines.join("\n"), Value::Object(doc));
        }
        if let Some(i) = args.iter().position(|a| *a == "--pass") {
            let Some(raw) = args.get(i + 1) else { return usage() };
            let Ok(ident) = raw.parse::<i64>() else { return usage() };
            if i != 0 || args.len() != 2 {
                return usage();
            }
            return self.serve_pass_result(ident, as_json, mounted);
        }
        let mut step: Option<&str> = None;
        if let Some(i) = args.iter().position(|a| *a == "--step") {
            let Some(&chosen) = args.get(i + 1).filter(|s| ALL_STEPS.contains(*s)) else {
                return usage();
            };
            step = Some(chosen);
            args.drain(i..i + 2);
        }
        let mut idle_days: Option<f64> = None;
        if step == Some("retire-rooms") {
            if !mounted { return not_mounted(); }
            if let Some(i) = args.iter().position(|a| *a == "--idle-days") {
                let days = args.get(i + 1).and_then(|s| fleetd_infra::json::py_float_text(s)).unwrap_or(-1.0);
                if days.is_nan() || days < 1.0 {
                    return CommandOutput::err(2, IDLE_DAYS_ERR, json!({ "error": "idle_days" }));
                }
                idle_days = Some(days);
                args.drain(i..(i + 2).min(args.len()));
            }
        }
        let mut roots: Vec<PathBuf> = Vec::new();
        while let Some(i) = args.iter().position(|a| *a == "--root") {
            let Some(path) = args.get(i + 1).filter(|p| !p.is_empty() && !p.starts_with("--")) else {
                return usage();
            };
            roots.push(PathBuf::from(path));
            args.drain(i..i + 2);
        }
        let mut manifest: Option<PathBuf> = None;
        if let Some(i) = args.iter().position(|a| *a == "--manifest") {
            let Some(path) = args.get(i + 1).filter(|p| !p.is_empty() && !p.starts_with("--")) else {
                return usage();
            };
            manifest = Some(PathBuf::from(path));
            args.drain(i..i + 2);
        }
        let mut digest: Option<String> = None;
        if let Some(i) = args.iter().position(|a| *a == "--manifest-sha256") {
            let Some(hex) = args.get(i + 1).filter(|p| !p.is_empty() && !p.starts_with("--")) else {
                return usage();
            };
            digest = Some(hex.to_string());
            args.drain(i..i + 2);
        }
        let bad = args.iter().any(|a| !matches!(*a, "--dry" | "--apply" | "--early" | "--wait"));
        let (has_dry, has_apply, has_early, has_wait) = (args.contains(&"--dry"), args.contains(&"--apply"), args.contains(&"--early"), args.contains(&"--wait"));
        let reaps = step == Some("trash-reap");
        // Check before resolving roots, reading an approval file, or admitting work. Never treat an
        // omitted --apply as permission: the held loop accepts only an explicit, root-scoped preview.
        if !mounted && !(reaps && has_dry && !has_apply && !roots.is_empty() && manifest.is_none() && digest.is_none()) {
            return not_mounted();
        }
        if bad || (has_dry && has_apply) || (has_early && !reaps) || (!roots.is_empty() && !reaps) || (manifest.is_some() && !reaps) || (digest.is_some() && manifest.is_none()) {
            return usage();
        }
        if reaps && has_apply && manifest.is_none() {
            let said = format!("fleet gc --step trash-reap --apply: REFUSED {}; nothing ran", crate::gc_trash::APPLY_NEEDS_MANIFEST);
            return CommandOutput::err(2, said.clone(), json!({ "error": "manifest_required", "said": said }));
        }
        if manifest.is_some() && digest.is_none() {
            let said = "fleet gc --step trash-reap: --manifest needs --manifest-sha256 HEX, the digest of the dry manifest that was reviewed; nothing ran".to_string();
            return CommandOutput::err(2, said.clone(), json!({ "error": "manifest_sha256_required", "said": said }));
        }
        if manifest.is_some() && !roots.is_empty() {
            let said = "fleet gc --step trash-reap: --manifest binds the one root its dry pass ran; --root is not taken with it; nothing ran".to_string();
            return CommandOutput::err(2, said.clone(), json!({ "error": "manifest_with_root", "said": said }));
        }
        // A reviewed dry manifest is read once, here: its bytes must hash to the reviewed digest before anything else, and
        // the pass runs on those parsed bytes.
        let approved = match manifest.as_deref().map(|p| crate::gc_trash::load_manifest(p, digest.as_deref().unwrap_or_default())) {
            None => None,
            Some(Ok(a)) => Some(a),
            Some(Err(e)) => {
                let said = format!("fleet gc --step trash-reap: REFUSED {}; nothing ran", e.said);
                return CommandOutput::err(2, said.clone(), json!({ "error": e.code, "said": said }));
            }
        };
        let settings = self.home.settings();
        let mut reap = crate::gc_trash::Opts { early: has_early, roots, mounts: None, manifest: approved, fill_state: None, audit: false };
        if !reap.roots.is_empty() {
            match crate::gc_trash::resolve(&settings, &reap) {
                Ok(names) => reap.roots = names,
                Err(e) => {
                    let said = format!("fleet gc --step trash-reap: {e}; nothing ran");
                    return CommandOutput::err(2, said.clone(), json!({ "error": "root_not_registered", "said": said }));
                }
            }
        }
        if has_apply && step == Some("memory-gc") {
            return CommandOutput::err(2, MEMORY_GC_APPLY_REFUSAL, json!({ "error": "memory_gc_apply_refused" }));
        }
        let chosen = step.unwrap_or("retention");
        let request = Request::new(vec![chosen.to_string()], has_apply, true, reap, idle_days);
        let (met, pass) = self.start_steps(request.clone());
        if met == Admit::Busy {
            let said = format!("fleet gc: busy: pass {} is running another request ({}); nothing ran for this one ({}). Ask again when it ends; `fleet gc --pass {}` reads its result",
                               pass.id, pass.request.said(), request.said(), pass.id);
            let mut doc = match receipt_json("busy", &pass) { Value::Object(m) => m, _ => Map::new() };
            doc.insert("error".into(), json!("busy"));
            doc.insert("running".into(), pass.request.json());
            doc.insert("asked".into(), request.json());
            let val = Value::Object(doc);
            let stdout = if as_json { serde_json::to_string(&val).unwrap_or_default() } else { String::new() };
            return CommandOutput { rc: 1, stdout, stderr: said, payload: val };
        }
        let started = met == Admit::Started;
        let bound = settings.number(if has_wait { "gcloop.wait_s" } else { "gcloop.receipt_wait_s" }).max(0.0);
        if let Some(result) = self.wait(&pass, bound) {
            return format_outcomes(&pass, &result, as_json, !started);
        }
        let state = if started { "started" } else { "joined" };
        let said = format!("  still running after {}s; `fleet gc --pass {}` reads its result when it ends", crate::py_g(bound), pass.id);
        if as_json {
            let mut doc = match receipt_json("running", &pass) { Value::Object(m) => m, _ => Map::new() };
            doc.insert("waited_s".into(), json!(bound));
            if !started {
                doc.insert("joined_pass".into(), json!(pass.id));
            }
            let val = Value::Object(doc);
            return CommandOutput { rc: 0, stdout: serde_json::to_string(&val).unwrap_or_default(), stderr: said.trim().to_string(), payload: val };
        }
        let what = format!("{}, {}", if pass.request.steps.is_empty() { "no step".into() } else { pass.request.steps.join(", ") }, if pass.request.apply { "apply" } else { "dry" });
        let head = if state == "joined" { format!("fleet gc: joined pass {} already running ({what})", pass.id) } else { format!("fleet gc: started pass {} ({what})", pass.id) };
        CommandOutput::ok(format!("{head}\n{said}"), receipt_json(state, &pass))
    }

    /// `fleet chat retire-rooms [--apply | --dry] [--idle-days N] [--json] [--wait]`
    /// (gen3 `cli_chat_write.rs::retirement`, which dispatches to `gc --step retire-rooms ARGS`).
    pub fn serve_retire_rooms(&self, raw_args: &[&str], mounted: bool) -> CommandOutput {
        if asks_help(raw_args) {
            return CommandOutput::ok(GC_USAGE, json!({ "usage": GC_USAGE }));
        }
        if !mounted {
            return CommandOutput::err(1, NOT_MOUNTED, json!({ "error": "not_mounted" }));
        }
        if raw_args.iter().any(|a| matches!(*a, "--install-timer" | "--step" | "--status" | "--pass")) {
            return CommandOutput::err(2, GC_USAGE, json!({ "usage": GC_USAGE }));
        }
        let mut forwarded = Vec::with_capacity(raw_args.len() + 2);
        forwarded.push("--step");
        forwarded.push("retire-rooms");
        forwarded.extend_from_slice(raw_args);
        self.serve(&forwarded, mounted)
    }

    fn serve_pass_result(&self, ident: i64, as_json: bool, mounted: bool) -> CommandOutput {
        let pass = u64::try_from(ident).ok().and_then(|i| self.pass_record(i));
        if !mounted && !pass.as_ref().is_some_and(|p| {
            let request = &p.request;
            request.explicit && !request.apply && request.steps == ["trash-reap"]
                && !request.reap.roots.is_empty() && request.reap.manifest.is_none()
        }) {
            return CommandOutput::err(1, NOT_MOUNTED, json!({ "error": "not_mounted" }));
        }
        let Some(pass) = pass else {
            let msg = format!("fleet gc: no pass {ident} is in the resident's kept window (the last {}); `fleet gc --status` has each step's last run", self.kept_passes());
            return CommandOutput::err(1, msg, json!({ "error": "no_pass" }));
        };
        let Some(result) = Self::current_result(&pass) else {
            let doc = receipt_json("running", &pass);
            let out = if as_json { serde_json::to_string(&doc).unwrap_or_default() } else { format!("fleet gc: pass {ident} is still running; ask again when it ends") };
            return CommandOutput::ok(out, doc);
        };
        format_outcomes(&pass, &result, as_json, false)
    }
}

use fleetd_infra::argv::asks_help;

/// gen3 gcloop.SESSION_VARS: session variables read from a live waiter's launch-time environ.
const SESSION_VARS: [&str; 3] = ["CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_CHILD_SESSION", "CLAUDE_CODE_BRIDGE_SESSION_ID"];

/// gen3 gcloop.liveness_reader + seat_sessions + programs_gone: live sessions from the `/proc` harness census,
/// live waiters' session vars, and every rostered seat not proven `NOT_RUNNING`. Fails closed on an incomplete
/// `/proc` census or an unreadable roster.
pub fn liveness_reader(proc_root: PathBuf, global: PathBuf, chat_dir: PathBuf, chat_root: PathBuf, roster: Arc<RosterFn>) -> Arc<LivenessFn> {
    Arc::new(move || read_liveness(&proc_root, &global, &chat_dir, &chat_root, &*roster))
}

fn read_liveness(proc_root: &Path, global: &Path, chat_dir: &Path, chat_root: &Path, roster: &RosterFn) -> Result<Live, String> {
    use fleetd_seats::census::{walk, Kind, ProcFs, RealProc, Source, WalkOptions};
    use fleetd_seats::sessions::{codex_session, gen3_session_action, harness_session, SessionConfig};
    let proc_fs = RealProc { root: proc_root.to_path_buf() };
    let opts = WalkOptions { state_dir: Some(chat_root.to_path_buf()), ..Default::default() };
    let mut census = walk(&proc_fs, &opts);
    if !census.complete() && census.skipped.is_empty() && census.sources.get(&Source::ProcListing).is_some_and(|s| s.answered())
        && !census.unclassified.is_empty() && census.unclassified.iter().all(|&pid| !proc_fs.exists(pid))
    {
        census = walk(&proc_fs, &opts);
    }
    if !census.complete() {
        return Err("the session census is incomplete, so no session can be proven dead".into());
    }
    let (mut full, mut pairs) = (BTreeSet::new(), BTreeSet::new());
    let sess_cfg = SessionConfig { proc_root: proc_root.to_path_buf(), ..Default::default() };
    for row in &census.rows {
        let sid = row.session.clone().or_else(|| match row.kind {
            Kind::Anthropic => row.home.as_deref()
                .and_then(|h| gen3_session_action(&harness_session(Path::new(h), row.pid as u32, &row.starttime.to_string(), &sess_cfg)).map(str::to_owned))
                .or_else(|| resume_sid_from_proc(&proc_fs, row.pid)),
            Kind::Codex => gen3_session_action(&codex_session(row.pid as u32, &sess_cfg)).map(str::to_owned),
            _ => None,
        });
        if let Some(s) = sid.filter(|s| !s.is_empty()) { full.insert(s); }
    }
    let mut waiting_seats = BTreeSet::new();
    // A waiter whose wake sink would not read still keeps its seat's sessions: UNKNOWN is never proof of death.
    let unproven = census.waiters_unproven.iter().map(|(seat, rows)| (seat, rows.iter().map(|(pid, _)| *pid).collect::<Vec<i32>>()));
    for (seat, pids) in census.waiters.iter().map(|(seat, pids)| (seat, pids.clone())).chain(unproven) {
        waiting_seats.insert(seat.clone());
        for pid in pids {
            for sid in proc_session_vars(&proc_fs, pid) {
                pairs.insert((crate::gc_retain::seat_key(seat), sid.chars().take(8).collect()));
                full.insert(sid);
            }
        }
    }
    let (rows, failed) = roster();
    if failed {
        return Err("the roster is unreadable, so no seat's session can be proven dead".into());
    }
    let names: Vec<String> = rows.iter().filter(|(_, v)| v.is_object()).map(|(k, _)| k.clone()).collect();
    let mut out_of = programs_gone(global, chat_dir, chat_root, &census, proc_root, &names);
    for seat in &waiting_seats { out_of.remove(seat); }
    for name in names.iter().filter(|n| !out_of.contains(*n)) {
        if let Some(obj) = rows.get(name).and_then(Value::as_object) {
            let key = crate::gc_retain::seat_key(name);
            for sid in crate::gc_retain::sessions_of(obj) {
                pairs.insert((key.clone(), sid.chars().take(8).collect()));
                full.insert(sid);
            }
        }
    }
    let sid8 = full.iter().map(|s| s.chars().take(8).collect()).collect();
    Ok(Live { full, sid8, pairs, anyseat: BTreeSet::new() })
}

fn proc_session_vars(proc_fs: &dyn fleetd_seats::census::ProcFs, pid: i32) -> Vec<String> {
    let Ok(raw) = proc_fs.file(pid, "environ") else { return Vec::new() };
    raw.split(|&b| b == 0).filter_map(|kv| {
        let eq = kv.iter().position(|&b| b == b'=')?;
        let key = std::str::from_utf8(&kv[..eq]).ok()?;
        let val = std::str::from_utf8(&kv[eq + 1..]).ok()?;
        (SESSION_VARS.contains(&key) && !val.is_empty()).then(|| val.to_string())
    }).collect()
}

fn resume_sid_from_proc(proc_fs: &dyn fleetd_seats::census::ProcFs, pid: i32) -> Option<String> {
    let raw = proc_fs.file(pid, "cmdline").ok()?;
    let args: Vec<&str> = raw.split(|&b| b == 0).filter_map(|s| std::str::from_utf8(s).ok()).collect();
    let (mut found, mut i) = (BTreeSet::new(), 1);
    while i < args.len() && args[i] != "--" {
        let val = if args[i] == "--resume" || args[i] == "-r" { i += 1; args.get(i).copied() }
                  else if let Some(v) = args[i].strip_prefix("--resume=") { Some(v) }
                  else { i += 1; continue };
        found.insert(val.filter(|s| fleetd_seats::sessions::is_valid_session_id(s))?.to_string());
        i += 1;
    }
    (found.len() == 1).then(|| found.into_iter().next().unwrap())
}

fn programs_gone(global: &Path, chat_dir: &Path, chat_root: &Path, census: &fleetd_seats::census::Census, proc_root: &Path, names: &[String]) -> BTreeSet<String> {
    if names.is_empty() { return BTreeSet::new(); }
    let register = fleetd_seats::record::Register::new(chat_root.join("seats"), global.join("seats"))
        .with_global_dir(global.to_path_buf()).with_chat(Some(chat_dir.to_path_buf()));
    let Ok(recorded) = register.names() else { return BTreeSet::new() };
    let recorded: BTreeSet<String> = recorded.into_iter().collect();
    let duty = fleetd_seats::SeatsDuty::new(global, chat_root, Some(chat_dir.to_path_buf()));
    names.iter().filter(|n| recorded.contains(*n))
        .filter(|n| duty.verdict_with(n, census, proc_root).ok().is_some_and(|(_, f)| f.program.as_word() == Some(fleetd_seats::state::NOT_RUNNING)))
        .cloned().collect()
}

/// A session census that always reads unprovable: no retention row that needs liveness ever acts on it.
pub fn no_census() -> Result<Live, String> {
    Err("the session census is incomplete, so no session can be proven dead".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TmpHome(PathBuf);

    impl TmpHome {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("gen5-gcloop-hardening-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(std::fs::canonicalize(&p).unwrap())
        }
    }

    impl Drop for TmpHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn red_green_panic_does_not_wedge_gcloop() {
        let tmp = TmpHome::new("panic-guard");
        let global = tmp.0.join(".fleet/_global");
        let state_root = global.join("fleetd-front");
        let chat_dir = state_root.join("chat");
        let fab_global = tmp.0.join(".fab/_global");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(&fab_global).unwrap();
        // Corrupt tasks.jsonl guarantees ledger-verify records an error so apply triggers `self.announce()` -> `post`.
        std::fs::write(fab_global.join("tasks.jsonl"), "not-json\n").unwrap();
        std::fs::write(global.join("settings.json"), "{}").unwrap();

        let mut home = GcHome::under(&global, &chat_dir, &state_root);
        home.fab_global = fab_global;
        home.post = Some(Arc::new(|_, _| panic!("synthetic gc pass panic")));
        let cli = GcCli::new(home);

        // Passing an unregistered --root guarantees trash-reap sets out.error, so apply calls `self.announce()` -> `post` -> panic.
        let reap = crate::gc_trash::Opts { roots: vec![tmp.0.join("not-a-registered-root")], ..Default::default() };
        let req = Request::new(vec!["trash-reap".into()], true, true, reap, None);
        let (met, pass) = cli.start_steps(req);
        assert_eq!(met, Admit::Started);

        let res = cli
            .wait(&pass, 2.0)
            .expect("panicking fleetd-gcloop thread must complete pass instead of wedging forever");
        assert!(res.outcomes.is_none(), "panicked pass must have no outcomes: {res:?}");
        assert!(
            res.error.as_deref().is_some_and(|e| e.contains("gc pass thread panicked")),
            "expected panic error message, got: {res:?}"
        );
        assert!(!cli.is_running(), "GcCli::is_running() must clear after worker thread panic");

        let (next_met, next_pass) = cli.admit(Request::new(vec!["ledger-verify".into()], false, true, crate::gc_trash::Opts::default(), None));
        assert_eq!(next_met, Admit::Started, "subsequent passes must not wedge Busy after a worker panic");
        next_pass.complete(PassResult { outcomes: Some(Vec::new()), error: None });
    }

    #[test]
    fn wait_with_huge_bound_does_not_panic() {
        let dir = std::env::temp_dir().join(format!("g5-gcloop-wait-huge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cli = GcCli::new(GcHome::under(&dir.join("global"), &dir.join("chat"), &dir.join("state")));
        let (_met, pass) = cli.admit(Request::new(vec!["ledger-verify".into()], false, true, crate::gc_trash::Opts::default(), None));
        pass.complete(PassResult { outcomes: Some(Vec::new()), error: None });
        let got = cli.wait(&pass, 1e30);
        assert!(got.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chat_retire_rooms_cli_parity() {
        let tmp = TmpHome::new("chat-retire-rooms");
        let global = tmp.0.join(".fleet/_global");
        let state_root = global.join("fleetd-front");
        let chat_dir = state_root.join("chat");
        let fab_global = tmp.0.join(".fab/_global");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(&fab_global).unwrap();
        std::fs::write(global.join("settings.json"), "{}").unwrap();

        let duty = crate::HousekeepingDuty::new(&global, &state_root, &chat_dir);

        // Help works even when not mounted (tasks.jsonl absent).
        let help = duty.serve_retire_rooms(&["--help"]);
        assert_eq!(help.rc, 0);
        assert!(help.stdout.contains("fleet chat retire-rooms"));

        // Unmounted refuses with NOT_MOUNTED rc 1.
        let unmounted = duty.serve_retire_rooms(&[]);
        assert_eq!(unmounted.rc, 1);
        assert!(unmounted.stderr.contains("not mounted"));

        // Mount the task fold so is_mounted() is true.
        std::fs::write(fab_global.join("tasks.jsonl"), "").unwrap();

        // Flag validation parity with gen3 cli_chat_write.rs.
        let bad_idle = duty.serve_retire_rooms(&["--idle-days", "0"]);
        assert_eq!(bad_idle.rc, 2);
        assert!(bad_idle.stderr.contains("at least 1"));

        for bad_args in [
            &["--early"][..],
            &["--dry", "--apply"][..],
            &["--status"][..],
            &["--step", "disk"][..],
            &["--install-timer"][..],
            &["--bogus"][..],
        ] {
            let res = duty.serve_retire_rooms(bad_args);
            assert_eq!(res.rc, 2, "expected rc 2 for {bad_args:?}, got {res:?}");
        }

        // Dry JSON run executes the retire-rooms step and returns a JSON array outcome.
        let dry_json = duty.serve_retire_rooms(&["--dry", "--idle-days", "3", "--json", "--wait"]);
        assert_eq!(dry_json.rc, 0, "expected rc 0, got {dry_json:?}");
        let parsed: Value = serde_json::from_str(dry_json.stdout.trim()).expect("valid json");
        let arr = parsed.as_array().expect("array of outcomes");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["step"], "retire-rooms");
        assert_eq!(arr[0]["ok"], true);
    }

    #[test]
    fn audit18_gcloop_corrupt_state_and_alarm_not_wiped() {
        let dir = std::env::temp_dir().join(format!("gen5-audit18-gcloop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let chat_dir = dir.join("chat");
        let state_root = dir.join("state");
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(&state_root).unwrap();

        let state_path = global.join(".state").join(GCLOOP_STATE_NAME);
        std::fs::write(&state_path, "{corrupt-gcloop").unwrap();
        let alarm_path = global.join(".state").join(GCLOOP_ALARM_STATE_NAME);
        std::fs::write(&alarm_path, "{corrupt-alarm").unwrap();

        let home = GcHome::under(&global, &chat_dir, &state_root);
        let outcomes = home.run_pass(&["work-reap".into()], true, false, None, &crate::gc_trash::Opts::default());

        let paged_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let paged_ref = std::sync::Arc::clone(&paged_calls);
        let push: AlarmPush = std::sync::Arc::new(move |_, _, _, _, _| {
            paged_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            true
        });
        let settings = Settings::load(&global);
        let alarm_res = home.check_stale_alarm(&settings, 100_000.0, Some(0.0), Some(&push));

        let state_after = std::fs::read_to_string(&state_path).unwrap();
        let alarm_after = std::fs::read_to_string(&alarm_path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(state_after, "{corrupt-gcloop", "run_pass must not overwrite corrupt gcloop.json");
        assert!(
            outcomes.iter().any(|o| o.step == "state" && !o.ok),
            "run_pass must report a failed state outcome on corrupt gcloop.json: {outcomes:?}"
        );
        assert_eq!(alarm_after, "{corrupt-alarm", "check_stale_alarm must not overwrite corrupt gcloop-alarm.json");
        assert_eq!(paged_calls.load(std::sync::atomic::Ordering::SeqCst), 0, "check_stale_alarm must not storm-page on corrupt alarm file");
        assert!(!alarm_res.paged);
    }
}
