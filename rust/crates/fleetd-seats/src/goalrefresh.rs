//! The `goal_loop` trait (`seats.role_traits`) decides WHICH seats get a goal loop; the program row
//! (`recipe::Family::own_loop`) decides WHO runs it. A program that keeps a loop of its own (Claude
//! Code's `/loop`) is told the arming line at its boot brief (`seatwords::boot_brief`) and needs
//! nothing here. Any other program is served the SAME prompt — `goals.refresh_prompt` with `<room>`
//! and `<seat>` filled — typed into its pane through the one gated typer (`duty::seat_type_as`) once
//! per `goal_period`, on the clock that already types goal lines to agents: this watch rides
//! `timer:pass:goal-rearm` (fleetd-front `residentpasses::GoalRearmPass`), so no new timer exists.
//!
//! A seat is typed only while duty 2's own verdict reads it `Listening` (between turns): the same
//! gate `idle-assigned` types its lines under. A due seat that is Working, resting or unreadable is
//! tried again next pass; its cycle does not advance, so one prompt lands once it can be typed, never
//! a storm. Cycles latch in `<global>/.state/goal-refresh.json` (`{"armed": {seat: epoch}}`), the
//! epoch the seat's current period began — its first eligible pass, or its last delivery — so a
//! restart neither repeats nor forgets one, and a seat that loses its arming starts fresh.

use fleetd_infra::role_traits;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The `[from ...]` word a typed refresh line carries.
pub const SENDER: &str = "goal-refresh";
/// The latch file beside `goal-rearm.json` in `<global>/.state/`.
pub const RECORD: &str = "goal-refresh.json";
const MAX_LATCH_BYTES: u64 = 1 << 20;
const MAX_CYCLES: usize = 4096;
/// The most goal lines one pass types; a bigger due set drains over the next passes.
const MAX_TYPED_PER_PASS: usize = 3;

/// What one run reads, both live settings the pass resolves at each tick.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// `seats.role_traits` rows as the settings fold resolved them (carried rows included).
    pub traits: Vec<String>,
    /// `goals.refresh_prompt`, `<room>`/`<seat>` still to fill.
    pub prompt: String,
}

#[derive(Debug, Clone, Default)]
pub struct RunReport {
    /// Seats typed this run.
    pub sent: Vec<String>,
    /// (seat, why) pairs that kept their line waiting.
    pub failed: Vec<String>,
}

/// The seams the pass adapts: the register snapshot, the rest read and the one gated typer.
pub trait Seams {
    /// Every seat's register record.
    fn seats(&self) -> Vec<(String, Map<String, Value>)>;
    /// A seat stood down or archived takes no line (goalrearm's `resting` read).
    fn resting(&self, seat: &str, record: &Map<String, Value>) -> bool;
    /// State verdicts for the named seats over one census walk; `Ok("Listening")` is between turns.
    fn verdicts(&self, seats: &[String]) -> BTreeMap<String, Result<String, String>>;
    /// Whether `project` is paused; Err is unread, and an unread read never types the seat's line.
    fn project_paused(&self, project: &str) -> Result<bool, String>;
    fn open_tasks(&self, names: &[String]) -> Result<BTreeMap<String, usize>, String>;
    /// The one gated pane typer (`seat_type_as`); the line is the prompt, unmarked — the door marks it.
    fn type_line(&self, seat: &str, record: &Map<String, Value>, line: &str) -> Result<(), String>;
}

/// `goal_period`'s grammar (role_traits `period`): `<digits><s|m|h|d>`, in seconds. None: unreadable.
fn period_secs(text: &str) -> Option<f64> {
    let (num, mult) = if let Some(n) = text.strip_suffix('s') {
        (n, 1.0)
    } else if let Some(n) = text.strip_suffix('m') {
        (n, 60.0)
    } else if let Some(n) = text.strip_suffix('h') {
        (n, 3600.0)
    } else {
        (text.strip_suffix('d')?, 86400.0)
    };
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: f64 = num.parse().ok()?;
    (n > 0.0).then_some(n * mult)
}

fn read_latch(state_dir: &Path) -> Result<BTreeMap<String, f64>, String> {
    let path = state_dir.join(RECORD);
    let (bytes, _) = match fleetd_infra::fs::read_no_follow(&path, MAX_LATCH_BYTES, false) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut out = BTreeMap::new();
    for (seat, at) in doc.get("armed").and_then(Value::as_object).cloned().unwrap_or_default() {
        if let Some(t) = at.as_f64().filter(|t| t.is_finite()) {
            out.insert(seat, t);
        }
    }
    Ok(out)
}

fn write_latch(state_dir: &Path, cycles: &BTreeMap<String, f64>) -> Result<(), String> {
    let _ = fleetd_infra::fs::create_private_dirs(state_dir);
    let armed: serde_json::Map<String, Value> = cycles.iter().map(|(s, t)| (s.clone(), json!(t))).collect();
    let bytes = serde_json::to_vec_pretty(&json!({"armed": Value::Object(armed)})).map_err(|e| e.to_string())?;
    fleetd_infra::fs::replace_atomic(&state_dir.join(RECORD), &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| e.to_string())
}

/// The watch `timer:pass:goal-rearm` drives: one eligibility sweep and one typing pass per run.
pub struct Watch {
    state_dir: PathBuf,
}

impl Watch {
    pub fn new(state_dir: PathBuf) -> Self {
        Self { state_dir }
    }

    /// One pass at `now`. Hard gates (test mark, `error`, the `goal_loop` trait, the program row's
    /// `own_loop`) decide who is armed; the soft gates (rested, not `Listening`) decide who is typed now.
    pub fn run(&mut self, cfg: &Config, now: f64, seams: &dyn Seams) -> RunReport {
        let mut report = RunReport::default();
        if !now.is_finite() || cfg.prompt.trim().is_empty() {
            return report;
        }
        let was = match read_latch(&self.state_dir) {
            Ok(latch) => latch,
            Err(why) => {
                report.failed.push(format!("latch: {why}"));
                return report;
            }
        };
        let mut latch = was.clone();
        // seat -> (period_s, the filled prompt line)
        let mut armed: BTreeMap<String, (f64, String)> = BTreeMap::new();
        let mut records: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
        for (seat, record) in seams.seats() {
            if record.get("error").is_some() || crate::record::is_test_seat(&record) {
                continue;
            }
            let traits = role_traits::Traits::new(&cfg.traits, &seat, record.get("role").and_then(Value::as_str));
            if !traits.on(role_traits::GOAL_LOOP) {
                continue;
            }
            // A program that keeps a loop of its own was armed at its boot brief; fleet types nothing.
            if crate::recipe::program_row(&record).is_some_and(|row| row.own_loop) {
                continue;
            }
            let Some(period) = period_secs(&traits.get(role_traits::GOAL_PERIOD).value) else { continue };
            let room = record.get("room").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("main");
            let line = cfg.prompt.replace("<room>", room).replace("<seat>", seat.as_str());
            records.insert(seat.clone(), record);
            armed.insert(seat, (period, line));
        }
        // A seat that lost its arming starts a fresh cycle when it earns it back.
        latch.retain(|seat, _| armed.contains_key(seat));
        for seat in armed.keys() {
            latch.entry(seat.clone()).or_insert(now);
        }
        while latch.len() > MAX_CYCLES {
            let oldest = latch.keys().next().cloned();
            if let Some(seat) = oldest { latch.remove(&seat); } else { break; }
        }
        let mut due: Vec<(String, String)> = armed
            .iter()
            .filter(|(seat, (period, _))| now - latch.get(seat.as_str()).copied().unwrap_or(now) >= *period)
            .map(|(seat, (_, line))| (seat.clone(), line.clone()))
            .collect();
        // A rested seat's cycle waits; it is not dropped, so one prompt lands when it can be typed.
        due.retain(|(seat, _)| records.get(seat).is_some_and(|rec| !seams.resting(seat, rec)));
        due.retain(|(seat, _)| {
            let Some(rec) = records.get(seat) else { return false };
            match rec.get("project").and_then(Value::as_str).filter(|p| !p.is_empty()) {
                Some(project) => seams.project_paused(project) == Ok(false),
                None => true,
            }
        });
        let names: Vec<String> = due.iter().map(|(seat, _)| seat.clone()).collect();
        let verdicts = if names.is_empty() { BTreeMap::new() } else { seams.verdicts(&names) };
        // Only a seat the verdict reads Listening is worth asking what it holds.
        let listening: Vec<String> = due
            .iter()
            .map(|(seat, _)| seat.clone())
            .filter(|seat| verdicts.get(seat).is_some_and(|v| v.as_deref() == Ok(crate::state::LISTENING)))
            .collect();
        let work = if listening.is_empty() {
            BTreeMap::new()
        } else {
            seams.open_tasks(&listening).unwrap_or_default()
        };
        due.retain(|(seat, _)| work.get(seat).copied().unwrap_or(0) > 0);
        // At most three lines a pass; the rest are due again next pass, their cycles waiting like a held pane's.
        let mut typed = 0usize;
        for (seat, line) in due {
            if typed >= MAX_TYPED_PER_PASS {
                break;
            }
            match verdicts.get(&seat) {
                Some(Ok(state)) if state == crate::state::LISTENING => {}
                _ => continue,
            }
            let Some(record) = records.get(&seat) else { continue };
            match seams.type_line(&seat, record, &line) {
                Ok(()) => {
                    typed += 1;
                    latch.insert(seat.clone(), now);
                    report.sent.push(seat);
                }
                Err(why) => report.failed.push(format!("{seat}: {why}")),
            }
        }
        if latch != was {
            if let Err(why) = write_latch(&self.state_dir, &latch) {
                report.failed.push(format!("latch write failed: {why}"));
            }
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    fn state(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("goalrefresh-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".state")).unwrap();
        d.join(".state")
    }

    #[derive(Default)]
    struct FakeSeams {
        seats: Vec<(String, Map<String, Value>)>,
        resting: Vec<String>,
        verdicts: BTreeMap<String, Result<String, String>>,
        paused: Vec<String>,
        tasks: BTreeMap<String, usize>,
        tasks_unread: Vec<String>,
        task_reads: std::cell::Cell<usize>,
        task_names: RefCell<Vec<String>>,
        typed: RefCell<Vec<(String, String)>>,
        fail: bool,
    }

    impl FakeSeams {
        fn new(seats: Vec<(String, Map<String, Value>)>) -> Self { Self { seats, ..Default::default() } }
    }

    impl Seams for FakeSeams {
        fn seats(&self) -> Vec<(String, Map<String, Value>)> { self.seats.clone() }
        fn resting(&self, seat: &str, _record: &Map<String, Value>) -> bool { self.resting.iter().any(|s| s == seat) }
        fn verdicts(&self, seats: &[String]) -> BTreeMap<String, Result<String, String>> {
            seats.iter().map(|s| (s.clone(), self.verdicts.get(s).cloned().unwrap_or_else(|| Ok(crate::state::LISTENING.into())))).collect()
        }
        fn project_paused(&self, project: &str) -> Result<bool, String> { Ok(self.paused.iter().any(|p| p == project)) }
        fn open_tasks(&self, names: &[String]) -> Result<BTreeMap<String, usize>, String> {
            self.task_reads.set(self.task_reads.get() + 1);
            *self.task_names.borrow_mut() = names.to_vec();
            if names.iter().any(|n| self.tasks_unread.iter().any(|u| u == n)) {
                return Err("tasks unread".into());
            }
            Ok(names.iter().map(|n| (n.clone(), self.tasks.get(n).copied().unwrap_or(1))).collect())
        }
        fn type_line(&self, seat: &str, _record: &Map<String, Value>, line: &str) -> Result<(), String> {
            if self.fail { return Err("held".into()); }
            self.typed.borrow_mut().push((seat.to_owned(), line.to_owned()));
            Ok(())
        }
    }

    fn cfg() -> Config {
        Config { traits: vec!["*=goal_loop:on,goal_period:1h".to_owned(), "worker=goal_loop:off".to_owned()], prompt: "Check <room> for <seat>.".to_owned() }
    }

    fn rec(fields: Value) -> Map<String, Value> { fields.as_object().unwrap().clone() }
    fn agy(seat: &str) -> (String, Map<String, Value>) {
        (seat.to_owned(), rec(json!({"harness": "vendor-cli", "cli": "agy", "role": "lead", "room": "alpha"})))
    }

    #[test]
    fn armed_seats_get_the_filled_prompt_once_per_period_and_gated_seats_never() {
        let mut watch = Watch::new(state("once"));
        let seams = FakeSeams::new(vec![
            agy("seat-a"),
            ("claude".to_owned(), rec(json!({"harness": "claude-native", "role": "lead"}))),
            ("standin".to_owned(), rec(json!({"harness": "vendor-cli", "cli": "agy", "role": "lead", "test": {"for": "x", "until": 1.0}}))),
            ("worker".to_owned(), rec(json!({"harness": "vendor-cli", "cli": "codex", "role": "worker"}))),
        ]);
        let t0 = 1_000_000.0;
        for tick in [t0, t0 + 1800.0, t0 + 3600.0] { watch.run(&cfg(), tick, &seams); }
        // Only the armed agy lead is typed, once, filled; the gated seats never arm.
        assert_eq!(seams.typed.borrow().as_slice(), &[("seat-a".to_owned(), "Check alpha for seat-a.".to_owned())]);
        watch.run(&cfg(), t0 + 3660.0, &seams);
        assert_eq!(seams.typed.borrow().len(), 1);
        watch.run(&cfg(), t0 + 7200.0, &seams);
        assert_eq!(seams.typed.borrow().len(), 2);
    }

    // danger: lost-data: the cycle latch is the only record a period began, so a restart or a held pane
    // must neither repeat nor drop the goal prompt; a prompt typed while the seat works can jam its turn.
    #[test]
    fn a_due_seat_waits_for_listening_and_the_cycle_survives_restart_and_retry() {
        let dir = state("wait");
        let mut watch = Watch::new(dir.clone());
        let mut seams = FakeSeams::new(vec![agy("seat-a")]);
        seams.verdicts.insert("seat-a".to_owned(), Ok(crate::state::WORKING.to_owned()));
        let t0 = 2_000_000.0;
        watch.run(&cfg(), t0, &seams);
        watch.run(&cfg(), t0 + 7200.0, &seams);
        assert!(seams.typed.borrow().is_empty(), "Working: deferred, the cycle does not advance");
        seams.resting.push("seat-a".to_owned());
        watch.run(&cfg(), t0 + 10800.0, &seams);
        assert!(seams.typed.borrow().is_empty(), "resting: deferred");
        seams.resting.clear();
        seams.verdicts.remove("seat-a");
        assert_eq!(watch.run(&cfg(), t0 + 11000.0, &seams).sent, vec!["seat-a".to_owned()]);
        assert_eq!(seams.typed.borrow().len(), 1);
        // A held type retries next pass; a restarted Watch reads the same latch.
        seams.fail = true;
        let rep = watch.run(&cfg(), t0 + 14600.0, &seams);
        assert!(rep.sent.is_empty() && rep.failed.len() == 1, "{rep:?}");
        seams.fail = false;
        let mut watch = Watch::new(dir.clone());
        let rep = watch.run(&cfg(), t0 + 14660.0, &seams);
        assert_eq!(rep.sent, vec!["seat-a".to_owned()], "{rep:?}");
        let seams = FakeSeams::new(vec![agy("seat-a")]);
        Watch::new(dir.clone()).run(&cfg(), t0 + 14720.0, &seams);
        assert!(seams.typed.borrow().is_empty(), "the next period is a fresh wait");
    }

    #[test]
    fn a_reminder_types_only_seats_with_open_work_in_unpaused_projects_three_at_a_time() {
        let mut watch = Watch::new(state("gate"));
        let mut seams = FakeSeams::new(vec![
            ("paused-seat".to_owned(), rec(json!({"harness": "vendor-cli", "cli": "agy", "role": "lead", "project": "project-paused"}))),
            agy("idle-seat"),
            // Its only task waits for an event: nothing it may start or is in work, so the seam answers 0.
            agy("event-seat"),
            agy("unread-seat"),
            agy("seat-a"),
            agy("seat-b"),
            agy("seat-c"),
            agy("seat-d"),
            agy("seat-e"),
            // Never between turns: a pane that does not read is due every period, and its verdict must be
            // read BEFORE the tasks fold, or it costs that fold every pass forever.
            agy("working-seat"),
        ]);
        seams.verdicts.insert("working-seat".to_owned(), Ok(crate::state::WORKING.to_owned()));
        seams.paused.push("project-paused".to_owned());
        seams.tasks.insert("idle-seat".to_owned(), 0);
        seams.tasks.insert("event-seat".to_owned(), 0);
        seams.tasks.insert("unread-seat".to_owned(), 0);
        seams.tasks_unread.push("unread-seat".to_owned());
        let t0 = 3_000_000.0;
        // The arming pass and the wait before the first period read no tasks: nobody is due.
        watch.run(&cfg(), t0, &seams);
        watch.run(&cfg(), t0 + 1800.0, &seams);
        assert_eq!(seams.task_reads.get(), 0, "no due seat, no tasks read");
        // First due pass: ONE read for the whole due set; it is unread, so nobody is typed and every
        // cycle waits — unread = not typed, tried again.
        let rep = watch.run(&cfg(), t0 + 3600.0, &seams);
        assert!(rep.sent.is_empty(), "{rep:?}");
        assert_eq!(seams.task_reads.get(), 1, "one tasks read a pass");
        assert!(!seams.task_names.borrow().iter().any(|s| s == "paused-seat"), "the paused seat never reaches the tasks read: {:?}", seams.task_names.borrow());
        assert!(!seams.task_names.borrow().iter().any(|s| s == "working-seat"), "a seat that is not Listening never reaches the tasks read: {:?}", seams.task_names.borrow());
        seams.tasks_unread.clear();
        let rep = watch.run(&cfg(), t0 + 3660.0, &seams);
        assert_eq!(rep.sent.len(), 3, "{rep:?}");
        {
            let typed = seams.typed.borrow();
            assert!(typed.iter().all(|(s, _)| ["seat-a", "seat-b", "seat-c"].contains(&s.as_str())), "{typed:?}");
        }
        assert_eq!(seams.task_reads.get(), 2);
        let rep = watch.run(&cfg(), t0 + 3720.0, &seams);
        assert_eq!(rep.sent.len(), 2, "the rest type next pass: {rep:?}");
        assert_eq!(seams.task_reads.get(), 3);
        let rep = watch.run(&cfg(), t0 + 3780.0, &seams);
        assert!(rep.sent.is_empty() && rep.failed.is_empty(), "{rep:?}");
        assert_eq!(seams.task_reads.get(), 4, "the seats that can never be typed still cost the one read");
        {
            let typed = seams.typed.borrow();
            assert_eq!(typed.len(), 5, "{typed:?}");
            assert!(!typed.iter().any(|(s, _)| ["paused-seat", "idle-seat", "event-seat", "unread-seat"].contains(&s.as_str())), "{typed:?}");
        }
    }
}
