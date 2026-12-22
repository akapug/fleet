//! Resident friction autopilot pass (`timer:pass:friction`) mounted on duty 5's clock.
//!
//! Runs on `frictionpilot.pass_every_s` (default 900 s), with its first due counted from the
//! `last_pass` stamp in `<global>/.state/friction-autopilot.json` so frequent restarts neither
//! starve the loop nor re-fire immediately after a completed pass.
//!
//! Each tick rotates the friction ledger (even when `frictionpilot.enabled` is false so yesterday's
//! file still closes on day rollover) and, while `frictionpilot.enabled` is true, runs one autopilot
//! pass via `fleetd_hooks::friction::run_autopilot_tick` on a dedicated 1-in-flight worker thread
//! (`fleetd-friction-pass`) so multi-second ledger scans never stall sibling jobs on the clock thread.

use crate::residentpasses::Setting;
use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_hooks::friction::{
    autopilot_first_delay_s, run_autopilot_tick, FrictionSeams, DEFAULT_PASS_EVERY_S,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, UNIX_EPOCH};

/// Registry job id in `ledger/duty5.jsonl`.
pub const PASS: &str = "timer:pass:friction";

#[derive(Default)]
struct WorkerState {
    pending: Option<f64>,
    running: bool,
    stop: bool,
    last_failure: Option<String>,
}

struct FrictionWorker {
    shared: Arc<(Mutex<WorkerState>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Default for FrictionWorker {
    fn default() -> Self {
        Self {
            shared: Arc::new((Mutex::new(WorkerState::default()), Condvar::new())),
            handle: None,
        }
    }
}

impl Drop for FrictionWorker {
    fn drop(&mut self) {
        {
            let mut st = hold(&self.shared.0);
            st.stop = true;
        }
        self.shared.1.notify_all();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn hold<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn pass_every_s(setting: &Setting) -> f64 {
    setting
        .num("frictionpilot.pass_every_s")
        .filter(|n| n.is_finite() && *n > 0.0)
        .unwrap_or(DEFAULT_PASS_EVERY_S)
        .max(1.0)
}

fn keep_days(map: &BTreeMap<String, Value>) -> i64 {
    map.get("friction.retain_days")
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())))
        .filter(|&n| n > 0)
        .unwrap_or(fleetd_hooks::settle::friction::DEFAULT_RETAIN_DAYS)
}

fn run_rotation(global: &Path, now: f64, retain_days: i64) -> Vec<String> {
    let base = global.join(".state").join("friction.jsonl");
    fleetd_hooks::settle::friction::tick_rotate(&base, now, retain_days)
}

fn run_friction_pass_once(
    global: &Path,
    setting: &Setting,
    tasks: &fleetd_tasks::Tasks,
    seams: &FrictionSeams,
    now: f64,
) -> Result<(), String> {
    let map = setting.fleet_map();
    let rotated = run_rotation(global, now, keep_days(&map));
    let rot_err = rotated.iter().find(|line| line.contains("FAILED")).cloned();
    let answer = run_autopilot_tick(global, &map, now, Some(tasks), Some(seams));
    if answer.rc != 0 {
        let detail = answer
            .lines
            .iter()
            .chain(answer.notes.iter())
            .find(|line| !line.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| format!("friction autopilot exited {}", answer.rc));
        return Err(detail);
    }
    if let Some(err) = rot_err {
        return Err(err);
    }
    Ok(())
}

struct FrictionPass {
    global: PathBuf,
    setting: Setting,
    tasks: Arc<fleetd_tasks::Tasks>,
    seams: FrictionSeams,
    worker: FrictionWorker,
}

impl Body for FrictionPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let every = pass_every_s(&self.setting);
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(every));
        let now = ctx
            .now
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or_else(|_| fleetd_bones::clock::now_utc().as_unix_f64());
        let enabled = self
            .setting
            .found("frictionpilot.enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if !enabled {
            let retain = self
                .setting
                .num("friction.retain_days")
                .filter(|n| n.is_finite() && *n > 0.0)
                .map(|n| n as i64)
                .unwrap_or(fleetd_hooks::settle::friction::DEFAULT_RETAIN_DAYS);
            let rotated = run_rotation(&self.global, now, retain);
            if let Some(err) = rotated.iter().find(|line| line.contains("FAILED")) {
                return Outcome::Failed(err.clone());
            }
            return if rotated.is_empty() {
                Outcome::Unchanged
            } else {
                Outcome::Changed
            };
        }
        let prior_failure = {
            let mut st = hold(&self.worker.shared.0);
            let err = st.last_failure.take();
            if st.pending.is_some() {
                return err.map_or(Outcome::Unchanged, Outcome::Failed);
            }
            st.pending = Some(now);
            if st.running {
                return err.map_or(Outcome::Unchanged, Outcome::Failed);
            }
            err
        };
        if self.worker.handle.is_none() {
            let shared = Arc::clone(&self.worker.shared);
            let global = self.global.clone();
            let setting = self.setting.clone();
            let tasks = Arc::clone(&self.tasks);
            let seams = self.seams.clone();
            match std::thread::Builder::new()
                .name("fleetd-friction-pass".into())
                .spawn(move || loop {
                    let tick_now = {
                        let mut st = hold(&shared.0);
                        while st.pending.is_none() && !st.stop {
                            st = shared.1.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                        if st.stop {
                            return;
                        }
                        let Some(at) = st.pending.take() else {
                            continue;
                        };
                        st.running = true;
                        at
                    };
                    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run_friction_pass_once(&global, &setting, &tasks, &seams, tick_now)
                    }));
                    let mut st = hold(&shared.0);
                    st.running = false;
                    match res {
                        Ok(Ok(())) => {}
                        Ok(Err(why)) => st.last_failure = Some(why),
                        Err(payload) => {
                            let detail = payload
                                .downcast_ref::<&str>()
                                .copied()
                                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                                .unwrap_or("unknown panic payload");
                            st.last_failure = Some(format!("friction-pass worker panicked: {detail}"));
                        }
                    }
                }) {
                Ok(handle) => self.worker.handle = Some(handle),
                Err(e) => {
                    hold(&self.worker.shared.0).pending = None;
                    return Outcome::Failed(format!("friction-pass worker spawn: {e}"));
                }
            }
        }
        self.worker.shared.1.notify_one();
        prior_failure.map_or(Outcome::Changed, Outcome::Failed)
    }
}

/// Mount `timer:pass:friction` on `bones` with the front's native task and chat seams.
pub fn mount(
    bones: &fleetd_bones::Bones,
    global: &Path,
    state_root: &Path,
    chat_dir: &Path,
    tasks: Arc<fleetd_tasks::Tasks>,
    setting: Setting,
) -> Result<(), String> {
    let every = pass_every_s(&setting);
    let now = fleetd_bones::clock::now_utc().as_unix_f64();
    let due_in = Some(fleetd_infra::time::safe_duration_secs(
        autopilot_first_delay_s(global, every, now),
    ));
    let seams = FrictionSeams {
        task_op: Some(crate::landtasks::friction_task_op(
            global,
            state_root,
            Arc::clone(&tasks),
        )),
        room_post: Some(crate::landtell::friction_post(chat_dir, state_root)),
    };
    mount_with_seams(bones, global, tasks, setting, seams, due_in)
}

fn mount_with_seams(
    bones: &fleetd_bones::Bones,
    global: &Path,
    tasks: Arc<fleetd_tasks::Tasks>,
    setting: Setting,
    seams: FrictionSeams,
    due_in: Option<Duration>,
) -> Result<(), String> {
    bones
        .mount(
            PASS,
            Mount {
                inputs: Vec::new(),
                due_in,
                at_start: false,
                doc: "resident friction autopilot pass: rotates the ledger and files or tends repeating refusal causes".into(),
                body: Box::new(FrictionPass {
                    global: global.to_path_buf(),
                    setting,
                    tasks,
                    seams,
                    worker: FrictionWorker::default(),
                }),
            },
        )
        .map_err(|e| format!("duty 14 friction: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::time::epoch_ts_f64;
    use serde_json::json;

    fn scratch(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("frictionpass-{tag}-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        dir
    }

    fn setting_for(global: &Path, doc: Value) -> Setting {
        std::fs::write(global.join("settings.json"), doc.to_string()).unwrap();
        let duty = Arc::new(fleetd_store::SettingsDuty::with_homes(global, None));
        Setting::from_duty(duty)
    }

    #[test]
    fn first_delay_respects_stored_last_pass_and_boot_floor() {
        let root = scratch("delay");
        let state_path = root.join(".state/friction-autopilot.json");
        let now = 1_800_000_000.0;

        // No stored pass: wait the 30s boot floor (never block boot, never wait full 900s).
        assert_eq!(autopilot_first_delay_s(&root, 900.0, now), 30.0);
        // Short period clamps the floor to the period itself.
        assert_eq!(autopilot_first_delay_s(&root, 10.0, now), 10.0);

        // Recent pass (120s ago on a 900s cadence): wait the remaining 780s instead of re-running.
        std::fs::write(&state_path, json!({"v": 1, "last_pass": now - 120.0}).to_string()).unwrap();
        assert_eq!(autopilot_first_delay_s(&root, 900.0, now), 780.0);

        // Overdue pass (5000s ago): wait the 30s boot floor.
        std::fs::write(&state_path, json!({"v": 1, "last_pass": now - 5000.0}).to_string()).unwrap();
        assert_eq!(autopilot_first_delay_s(&root, 900.0, now), 30.0);

        // Clock skew in the future: capped at the configured period.
        std::fs::write(&state_path, json!({"v": 1, "last_pass": now + 400.0}).to_string()).unwrap();
        assert_eq!(autopilot_first_delay_s(&root, 900.0, now), 900.0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tick_obeys_off_switch_and_still_rotates_prior_day_ledger() {
        let root = scratch("off");
        let setting = setting_for(
            &root,
            json!({
                "frictionpilot.enabled": false,
                "frictionpilot.pass_every_s": 900
            }),
        );
        // Write a row dated yesterday so rotation has a day to close even with autopilot disabled.
        let yesterday = fleetd_bones::clock::now_utc().as_unix_f64() - 90_000.0;
        let y_iso = epoch_ts_f64(yesterday);
        let ledger = root.join(".state/friction.jsonl");
        let old_row = json!({
            "id": "old1",
            "ts": y_iso,
            "guard": "edit-checks",
            "seat": "seat-a",
            "reason": "pre-commit"
        });
        std::fs::write(&ledger, format!("{old_row}\n")).unwrap();

        let tasks = Arc::new(fleetd_tasks::Tasks::open(&root));
        let bones = fleetd_bones::Bones::start_in(&root, &|_: &str| None).expect("bones");
        let ops = Arc::new(Mutex::new(Vec::<String>::new()));
        let ops_cb = Arc::clone(&ops);
        let seams = FrictionSeams {
            task_op: Some(Arc::new(move |verb, _args| {
                hold(&ops_cb).push(verb.to_owned());
                Ok("task/999\n".into())
            })),
            room_post: Some(Arc::new(|_, _, _| Ok(()))),
        };
        mount_with_seams(&bones, &root, tasks, setting, seams, Some(Duration::from_secs(900))).unwrap();
        bones.ask(PASS).unwrap();
        while bones.job(PASS).map_or(0, |j| j.runs) == 0 {
            std::hint::spin_loop();
        }
        assert!(
            !root.join(".state/friction-autopilot.json").exists(),
            "disabled autopilot must not write friction-autopilot.json"
        );
        assert!(hold(&ops).is_empty(), "disabled autopilot must invoke no task op");
        assert!(!ledger.exists(), "prior-day ledger must still rotate when autopilot is off");
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tick_runs_quiet_and_crossing_passes_through_bound_seams_in_isolation() {
        let root = scratch("live");
        let setting = setting_for(
            &root,
            json!({
                "frictionpilot.enabled": true,
                "frictionpilot.pass_every_s": 900,
                "frictionpilot.hits_bar": 3,
                "frictionpilot.seats_bar": 2,
                "frictionpilot.observe_only_guards": ["argv-guard", "stop-guard"]
            }),
        );
        let tasks = Arc::new(fleetd_tasks::Tasks::open(&root));
        let bones = fleetd_bones::Bones::start_in(&root, &|_: &str| None).expect("bones");
        let filed = Arc::new(Mutex::new(Vec::<(String, Vec<String>)>::new()));
        let posted = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let filed_cb = Arc::clone(&filed);
        let posted_cb = Arc::clone(&posted);
        let seams = FrictionSeams {
            task_op: Some(Arc::new(move |verb, args| {
                hold(&filed_cb).push((verb.to_owned(), args));
                Ok("filed task/42001\n".into())
            })),
            room_post: Some(Arc::new(move |room, body, _key| {
                hold(&posted_cb).push((room.to_owned(), body.to_owned()));
                Ok(())
            })),
        };
        mount_with_seams(&bones, &root, tasks, setting, seams, Some(Duration::from_secs(900))).unwrap();
        assert!(
            fleetd_actuators::resident::unmounted_should_run(&bones, fleetd_infra::install_kind::InstallKind::Deployed)
                .iter()
                .all(|row| !row.starts_with("timer:pass:friction  ")),
            "mounted timer:pass:friction must not appear in unmounted_should_run"
        );

        // Pass 1: empty ledger -> honest quiet pass written to friction-autopilot.json.
        let state_path = root.join(".state/friction-autopilot.json");
        bones.ask(PASS).unwrap();
        while !state_path.exists() {
            std::hint::spin_loop();
        }
        let quiet: Value = fleetd_infra::json::decode(&std::fs::read(&state_path).unwrap()).unwrap();
        assert_eq!(quiet["v"], json!(1), "{quiet}");
        let pass1_ts = quiet["last_pass"].as_f64().expect("pass1 last_pass");
        assert!(pass1_ts > 0.0, "{quiet}");
        assert_eq!(quiet["last_lines"], json!([]), "empty ledger must record a quiet pass: {quiet}");
        assert!(hold(&filed).is_empty(), "quiet pass files nothing");
        assert!(hold(&posted).is_empty(), "quiet pass posts nothing");

        // Pass 2: add crossing refusals on a non-observe-only guard (`edit-checks`) plus noise on
        // an observe-only guard (`argv-guard`); only `edit-checks` may file and post.
        let now_s = fleetd_bones::clock::now_utc().as_unix_f64();
        let mut ledger_lines = String::new();
        for (idx, seat) in ["seat-a", "seat-b", "seat-c", "seat-a"].iter().enumerate() {
            let ts = epoch_ts_f64(now_s - (idx as f64) * 10.0);
            let ec = json!({
                "id": format!("ec-{idx}"),
                "ts": ts,
                "guard": "edit-checks",
                "seat": seat,
                "reason": "pre-commit"
            });
            let ag = json!({
                "id": format!("ag-{idx}"),
                "ts": ts,
                "guard": "argv-guard",
                "seat": seat,
                "reason": "PreToolUse:Bash:hub-cost"
            });
            ledger_lines.push_str(&format!("{ec}\n{ag}\n"));
        }
        std::fs::write(root.join(".state/friction.jsonl"), ledger_lines).unwrap();
        bones.ask(PASS).unwrap();
        let after: Value = loop {
            if let Ok(bytes) = std::fs::read(&state_path) {
                if let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) {
                    if doc["causes"].get("edit-checks|pre-commit").is_some() {
                        break doc;
                    }
                }
            }
            std::hint::spin_loop();
        };
        assert!(
            after["causes"].get("argv-guard|pretooluse:bash:hub-cost").is_none(),
            "observe-only guard must not file a cause row: {after}"
        );
        let ops = hold(&filed);
        assert_eq!(ops.len(), 1, "expected exactly one filed cause: {ops:?}");
        assert_eq!(ops[0].0, "report", "{ops:?}");
        assert!(
            ops[0].1.iter().any(|a| a.contains("friction-cause:edit-checks|pre-commit")),
            "task report must carry the cause ref: {:?}",
            ops[0].1
        );
        let notices = hold(&posted);
        assert_eq!(notices.len(), 1, "expected one room notice for filed cause: {notices:?}");
        assert_eq!(notices[0].0, "seats", "{notices:?}");

        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }
}
