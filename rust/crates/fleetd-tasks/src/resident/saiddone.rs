
use super::{secs, values, Tell};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::work_passes::checks::{apply_saiddone_line, saiddone_due_text, SaidDoneState};
use fleetd_bones::Bones;
use fleetd_chat::ownerclock::OwnerClock;
use fleetd_chat::settings::Settings;
use fleetd_infra::json::{decode, py_float};
use fleetd_infra::time::epoch_ts_f64;
use serde_json::{Map, Value};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Ledger registration for the said-done file tail (`ledger/duty5.jsonl`).
pub const TAIL: &str = "timer:kernel:tail:said-done";
/// Ledger registration for the said-done due subscription (`ledger/duty5.jsonl`).
pub const SUB: &str = "timer:kernel:sub:said-done-due";

const MAX_REMINDED: usize = 4096;

#[derive(Clone, Debug)]
struct Knobs {
    enabled: bool,
    window_s: f64,
    remind_after_turns: i64,
    remind_fresh_s: f64,
    sentence_chars: usize,
}

/// Days of said-done ledger history folded by the resident tail (formerly `saiddone.window_days`).
const WINDOW_DAYS: f64 = 7.0;
/// Unstarted turns elapsed before a timed promise triggers a reminder (formerly `saiddone.remind_after_turns`).
const REMIND_AFTER_TURNS: i64 = 3;
/// Maximum age in seconds of a due row eligible for reminder delivery (formerly `saiddone.remind_fresh_s`).
const REMIND_FRESH_S: f64 = 21_600.0;
/// Maximum sentence characters quoted in a reminder DM (formerly `saiddone.sentence_chars`).
const SENTENCE_CHARS: usize = 220;

impl Knobs {
    fn of(v: &Map<String, Value>) -> Result<Knobs, String> {
        use crate::settings::switch;
        Ok(Knobs {
            enabled: switch(v, "saiddone.enabled", true)?,
            window_s: WINDOW_DAYS * 86_400.0,
            remind_after_turns: REMIND_AFTER_TURNS,
            remind_fresh_s: REMIND_FRESH_S,
            sentence_chars: SENTENCE_CHARS,
        })
    }
}

type Held = Arc<Mutex<SaidDoneState>>;

struct Tail {
    state: Held,
    root: PathBuf,
}

impl Body for Tail {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let knobs = match Knobs::of(&values(&self.root)) {
            Ok(k) => k,
            Err(why) => return Outcome::Failed(why),
        };
        let mut emitted: Vec<(&'static str, String, Value, f64)> = Vec::new();
        {
            let mut fold = hold(&self.state);
            for (_, delta) in &ctx.deltas {
                if delta.reset {
                    *fold = SaidDoneState::default();
                }
                for raw in delta.bytes.split(|&b| b == b'\n') {
                    if raw.is_empty() {
                        continue;
                    }
                    let Ok(line) = std::str::from_utf8(raw) else {
                        continue;
                    };
                    if !apply_saiddone_line(&mut fold, line, now, knobs.window_s) {
                        continue;
                    }
                    let Ok(row) = decode::<Value>(raw) else {
                        continue;
                    };
                    let (Some(kind), Some(id), Some(seat), Some(at)) = (
                        row.get("kind").and_then(Value::as_str),
                        row.get("id").and_then(Value::as_str),
                        row.get("seat").and_then(Value::as_str),
                        py_float(row.get("at")).filter(|t| t.is_finite()),
                    ) else {
                        continue;
                    };
                    match kind {
                        "said" => emitted.push(("promise.said", format!("said/{seat}/{id}"), row, at)),
                        "started" => emitted.push(("promise.started", format!("started/{seat}/{id}"), row, at)),
                        "due" => emitted.push(("promise.due", format!("said-done/{id}"), row, at)),
                        _ => {}
                    }
                }
            }
        }
        let moved = !emitted.is_empty();
        for (etype, key, data, at) in emitted {
            ctx.emit_at(etype, &key, data, super::safe_system_time(at));
        }
        if moved { Outcome::Changed } else { Outcome::Unchanged }
    }
}

struct Reminded {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl Reminded {
    fn new() -> Self {
        Self { order: VecDeque::new(), set: HashSet::new() }
    }

    fn contains(&self, id: &str) -> bool {
        self.set.contains(id)
    }

    fn insert(&mut self, id: String) {
        if !self.set.insert(id.clone()) {
            return;
        }
        self.order.push_back(id);
        while self.order.len() > MAX_REMINDED {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
    }
}

struct DueSub {
    state: Held,
    root: PathBuf,
    tell: Tell,
    reminded: Reminded,
}

impl DueSub {
    fn new(state: Held, root: PathBuf, tell: Tell) -> Self {
        Self { state, root, tell, reminded: Reminded::new() }
    }
}

/// Evaluate pending due rows in `state` at `now` against `knobs`, delivering one keyed DM per
/// newly due, fresh, unstarted promise. Returns `(Outcome, optional next wake in seconds)`.
fn deliver_due(
    state: &SaidDoneState,
    knobs: &Knobs,
    now: f64,
    tell: &Tell,
    reminded: &mut Reminded,
    clock: &OwnerClock,
) -> (Outcome, Option<f64>) {
    if !knobs.enabled || knobs.remind_after_turns <= 0 {
        return (Outcome::Unchanged, None);
    }
    let mut delivered = 0usize;
    let mut errors: Vec<String> = Vec::new();
    let mut next_wait: Option<f64> = None;

    for (id, row) in &state.due {
        if reminded.contains(id) {
            continue;
        }
        let seat = row.get("seat").and_then(Value::as_str).unwrap_or("");
        let sentence = row.get("sentence").and_then(Value::as_str).unwrap_or("");
        let Some(at) = py_float(row.get("at")).filter(|t| t.is_finite()) else {
            reminded.insert(id.clone());
            continue;
        };
        if seat.is_empty() || sentence.is_empty() {
            reminded.insert(id.clone());
            continue;
        }
        let item = state.seats.get(seat).and_then(|items| items.get(id));
        let started = item.is_some_and(|item| item.started_at.is_some());
        if started {
            reminded.insert(id.clone());
            continue;
        }
        let Some(due_at) = py_float(row.get("due_at")).filter(|t| t.is_finite()) else {
            reminded.insert(id.clone());
            continue;
        };
        if due_at > now {
            let wait = (due_at - now).max(1.0);
            next_wait = Some(next_wait.map_or(wait, |cur| cur.min(wait)));
            continue;
        }
        // Its due moment has arrived: the age the freshness bound reads is from there, so the row a morning wrote
        // for tonight is still fresh when tonight comes.
        let anchor = at.max(due_at);
        if now - anchor > knobs.remind_fresh_s {
            reminded.insert(id.clone());
            continue;
        }
        let turns = row.get("turns").and_then(Value::as_i64).unwrap_or(0);
        if turns < knobs.remind_after_turns {
            continue;
        }
        // The `said` row's own time: the due row's `at` is the later turn that wrote it.
        let said = item.and_then(|item| item.at).and_then(|at| clock.when(&epoch_ts_f64(at)));
        let text = fleetd_chat::store::address_dm_text(
            seat,
            &saiddone_due_text(said.as_deref(), sentence, knobs.sentence_chars),
        );
        let key = format!("said-done/{id}");
        match tell(seat, &text, &key) {
            Ok(()) => {
                reminded.insert(id.clone());
                delivered += 1;
            }
            Err(why) if why.starts_with(fleetd_bones::bnw::REUSED) => {
                reminded.insert(id.clone());
            }
            Err(why) => errors.push(format!("{id}: {why}")),
        }
    }

    let outcome = if !errors.is_empty() {
        Outcome::Failed(errors.join("; "))
    } else if delivered > 0 {
        Outcome::Changed
    } else {
        Outcome::Unchanged
    };
    (outcome, next_wait)
}

impl Body for DueSub {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let knobs = match Knobs::of(&values(&self.root)) {
            Ok(k) => k,
            Err(why) => return Outcome::Failed(why),
        };
        let snapshot = hold(&self.state).clone();
        let clock = OwnerClock::of(&Settings::new(&self.root));
        let (due_out, due_wait) = deliver_due(&snapshot, &knobs, now, &self.tell, &mut self.reminded, &clock);
        if let Some(wait) = due_wait {
            ctx.wake_in(super::safe_duration(wait));
        }
        due_out
    }
}

/// Mount `timer:kernel:tail:said-done` and `timer:kernel:sub:said-done-due` on `bones`.
pub fn mount(bones: &Bones, global: &Path, tell: Tell) -> Result<(), String> {
    let ledger = global.join(".state").join("said-done.jsonl");
    let state = Arc::new(Mutex::new(SaidDoneState::default()));
    bones.mount(
        TAIL,
        Mount {
            inputs: vec![Input::Ledger(ledger)],
            due_in: None,
            at_start: true,
            doc: "the said-versus-done record, one promise.said/started/due per row".into(),
            body: Box::new(Tail { state: Arc::clone(&state), root: global.to_path_buf() }),
        },
    )?;
    bones.mount(
        SUB,
        Mount {
            inputs: vec![Input::Event("promise.due".into())],
            due_in: None,
            at_start: true,
            doc: "reminds a seat once when a timed unstarted promise crosses due".into(),
            body: Box::new(DueSub::new(state, global.to_path_buf(), tell)),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const NOW: f64 = 1_797_500_000.0;

    fn clock() -> OwnerClock {
        OwnerClock::of(&Settings::new(Path::new("/nonexistent")))
    }

    fn default_knobs() -> Knobs {
        Knobs::of(&Map::new()).expect("default knobs")
    }

    type Sent = Arc<Mutex<Vec<(String, String, String)>>>;

    fn fake_tell() -> (Tell, Sent) {
        let sent: Sent = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&sent);
        let tell: Tell = Arc::new(move |to, text, key| {
            sink.lock().unwrap().push((to.to_owned(), text.to_owned(), key.to_owned()));
            Ok(())
        });
        (tell, sent)
    }

    fn fold_lines(lines: &[Value]) -> SaidDoneState {
        let mut st = SaidDoneState::default();
        for row in lines {
            let line = row.to_string();
            let _ = apply_saiddone_line(&mut st, &line, NOW, 7.0 * 86_400.0);
        }
        st
    }

    #[test]
    fn fresh_due_promise_reminds_once_and_clips_sentence() {
        let mut knobs = default_knobs();
        knobs.sentence_chars = 40;
        let long = "I'll publish the full reconciliation report before 3pm today without fail.";
        let said_at = NOW - 3_600.0;
        let st = fold_lines(&[json!({"kind": "said", "id": "p1", "seat": "seat-a", "turn": 1, "at": said_at, "sentence": long, "state": "unstarted"}), json!({
            "kind": "due",
            "id": "p1",
            "seat": "seat-a",
            "at": NOW - 10.0,
            "due_at": NOW - 5.0,
            "sentence": long,
            "turns": 3
        })]);
        let (tell, sent) = fake_tell();
        let mut reminded = Reminded::new();

        let (out1, wake1) = deliver_due(&st, &knobs, NOW, &tell, &mut reminded, &clock());
        assert_eq!(out1, Outcome::Changed);
        assert!(wake1.is_none());
        let rows = sent.lock().unwrap().clone();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "seat-a");
        let said = clock().when(&epoch_ts_f64(said_at)).expect("a time");
        assert_eq!(rows[0].1, format!("@seat-a {}", saiddone_due_text(Some(&said), long, 40)));
        assert_eq!(rows[0].2, "said-done/p1");

        // Second pass on the same state must stay silent.
        let (out2, _) = deliver_due(&st, &knobs, NOW + 5.0, &tell, &mut reminded, &clock());
        assert_eq!(out2, Outcome::Unchanged);
        assert_eq!(sent.lock().unwrap().len(), 1);
    }

    #[test]
    fn stale_started_disabled_and_below_bar_stay_silent() {
        let st = fold_lines(&[
            json!({"kind": "due", "id": "stale", "seat": "s1", "at": NOW - 25_000.0, "due_at": NOW - 25_000.0, "sentence": "I'll ship by noon.", "turns": 3}),
            json!({"kind": "due", "id": "done", "seat": "s2", "at": NOW - 10.0, "due_at": NOW - 5.0, "sentence": "I'll ship by 1pm.", "turns": 3}),
            json!({"kind": "started", "id": "done", "seat": "s2", "at": NOW - 5.0, "turn": 5, "turns_later": 2}),
            json!({"kind": "due", "id": "early", "seat": "s3", "at": NOW - 10.0, "due_at": NOW - 5.0, "sentence": "I'll ship by 2pm.", "turns": 2}),
        ]);
        let (tell, sent) = fake_tell();
        let mut reminded = Reminded::new();

        let (out, wake) = deliver_due(&st, &default_knobs(), NOW, &tell, &mut reminded, &clock());
        assert_eq!(out, Outcome::Unchanged);
        assert!(wake.is_none());
        assert!(sent.lock().unwrap().is_empty());

        // Also check switches: saiddone.enabled=false and remind_after_turns=0.
        let fresh = fold_lines(&[
            json!({"kind": "due", "id": "ok", "seat": "s4", "at": NOW - 5.0, "due_at": NOW - 2.0, "sentence": "I'll ship by 4pm.", "turns": 3}),
        ]);
        let mut off = default_knobs();
        off.enabled = false;
        assert_eq!(deliver_due(&fresh, &off, NOW, &tell, &mut reminded, &clock()).0, Outcome::Unchanged);
        let mut zero_bar = default_knobs();
        zero_bar.remind_after_turns = 0;
        assert_eq!(deliver_due(&fresh, &zero_bar, NOW, &tell, &mut reminded, &clock()).0, Outcome::Unchanged);
        assert!(sent.lock().unwrap().is_empty());
    }

    #[test]
    fn explicit_future_due_at_waits_then_fires_once_due() {
        let st = fold_lines(&[json!({
            "kind": "due",
            "id": "timed1",
            "seat": "s1",
            "at": NOW - 10.0,
            "due_at": NOW + 120.0,
            "sentence": "I'll post it by 1pm.",
            "turns": 3
        })]);
        let (tell, sent) = fake_tell();
        let mut reminded = Reminded::new();

        let (out_early, wake) = deliver_due(&st, &default_knobs(), NOW, &tell, &mut reminded, &clock());
        assert_eq!(out_early, Outcome::Unchanged);
        assert_eq!(wake, Some(120.0));
        assert!(sent.lock().unwrap().is_empty());

        let (out_due, wake2) = deliver_due(&st, &default_knobs(), NOW + 120.0, &tell, &mut reminded, &clock());
        assert_eq!(out_due, Outcome::Changed);
        assert!(wake2.is_none());
        assert_eq!(sent.lock().unwrap().len(), 1);
    }

    #[test]
    fn reused_key_marks_reminded_while_transient_error_retries() {
        let st = fold_lines(&[json!({
            "kind": "due",
            "id": "r1",
            "seat": "s1",
            "at": NOW - 5.0,
            "due_at": NOW - 2.0,
            "sentence": "I'll retry at 5pm.",
            "turns": 3
        })]);
        let attempts = Arc::new(AtomicUsize::new(0));
        let a = Arc::clone(&attempts);
        let tell: Tell = Arc::new(move |_to, _text, _key| {
            match a.fetch_add(1, Ordering::SeqCst) {
                0 => Err("chat locked".into()),
                _ => Ok(()),
            }
        });
        let mut reminded = Reminded::new();
        let (first, _) = deliver_due(&st, &default_knobs(), NOW, &tell, &mut reminded, &clock());
        assert!(matches!(first, Outcome::Failed(_)), "{first:?}");
        let (second, _) = deliver_due(&st, &default_knobs(), NOW + 1.0, &tell, &mut reminded, &clock());
        assert_eq!(second, Outcome::Changed);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        // REUSED from chat store means already delivered before restart: mark reminded, Unchanged.
        let reused_tell: Tell = Arc::new(|_, _, _| Err(format!("{}: already delivered", fleetd_bones::bnw::REUSED)));
        let mut reminded2 = Reminded::new();
        let (out, _) = deliver_due(&st, &default_knobs(), NOW, &reused_tell, &mut reminded2, &clock());
        assert_eq!(out, Outcome::Unchanged);
        assert!(reminded2.contains("r1"));
    }

    /// danger: reached-people: without this guard, due rows lacking `due_at` page seats immediately on turn count.
    #[test]
    fn due_without_due_at_is_never_sent_and_timed_sends_once_at_due_at() {
        let st = fold_lines(&[
            json!({"kind": "due", "id": "5cbb630c9846", "seat": "seat-a", "at": NOW - 10.0,
                   "sentence": "Both my lanes are busy, so I'll build it at the next free one.", "turns": 3}),
            json!({"kind": "due", "id": "1e5a1870bf72", "seat": "seat-a", "at": NOW - 10.0, "due_at": NOW + 3600.0,
                   "sentence": "I'll check the real pace at 6 PM and adjust it if one helper uses more than I expect.", "turns": 3}),
        ]);
        let (tell, sent) = fake_tell();
        let mut reminded = Reminded::new();

        let (out_before, wake) = deliver_due(&st, &default_knobs(), NOW, &tell, &mut reminded, &clock());
        assert_eq!(out_before, Outcome::Unchanged);
        assert_eq!(wake, Some(3600.0));
        assert!(sent.lock().unwrap().is_empty());

        let (out_at, wake2) = deliver_due(&st, &default_knobs(), NOW + 3600.0, &tell, &mut reminded, &clock());
        assert_eq!(out_at, Outcome::Changed);
        assert!(wake2.is_none());
        let rows = sent.lock().unwrap().clone();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].2, "said-done/1e5a1870bf72");

        assert_eq!(deliver_due(&st, &default_knobs(), NOW + 3605.0, &tell, &mut reminded, &clock()).0, Outcome::Unchanged);
        assert_eq!(sent.lock().unwrap().len(), 1);
    }

    /// danger: lost-data: without this guard, agreed numbered plan parts like 2c fall through without a task, commit,
    /// or dropped marker and are never named to their writer within an hour.
    #[test]
    fn plan_of_12_23_names_2c_as_fallen_through() {
        let root = std::env::temp_dir().join(format!("saiddone-plan-15485-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let journal = root.join("proj").join("journal");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&journal).unwrap();
        let plan_path = journal.join("2026-12-23-new-landing-build.md");
        let charter = concat!(
            "# The new landing system: build charter (5:58 AM PT, 12-23, seat-lead)\n",
            "\n",
            "## 2b. For every project, not for fleet\n",
            "Since 12-21 28 seats of other projects were refused by fleet land.\n",
            "\n",
            "## 2c. What no test can see (6:05 AM, journal/2026-12-23-real-bad-landings-as-cases.md)\n",
            "For 30 of 45 real bad landings no test existed at landing that could see the fault; D takes a change out also by NAME, on an alarm or a person's word; E can step back.\n",
            "\n",
            "## 2r. First whole round of tests on real main\n",
            "Now each one main can do without losing stays (24c53f1173).\n",
            "\n",
            "## 2s. Shared tree experiment\n",
            "Measured worse on Rust 1,000/h; dropped in favour of single hunts.\n",
        );
        std::fs::write(&plan_path, charter).unwrap();

        let tasks = crate::Tasks::open(&global);
        let st = crate::settings::Settings::load(&global).expect("settings");
        let ans = crate::books::q(
            &tasks,
            &st,
            "saiddone",
            &["--plans".into(), plan_path.display().to_string()],
        );
        let out = ans.lines.join("\n");
        assert_eq!(ans.rc, 0, "rc!=0: {ans:?}");
        assert!(out.contains("2026-12-23-new-landing-build.md"), "plan file missing: {out}");
        assert!(out.contains("2c") && out.contains("UNCOVERED"), "2c must be named uncovered: {out}");
        assert!(!out.lines().any(|l| l.contains("2b") && l.contains("UNCOVERED")), "2b has task/23764: {out}");
        assert!(!out.lines().any(|l| l.contains("2r") && l.contains("UNCOVERED")), "2r has commit 24c53f1173: {out}");
        assert!(!out.lines().any(|l| l.contains("2s") && l.contains("UNCOVERED")), "2s is dropped: {out}");
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn a_clock_time_sentence_wakes_at_its_time_and_not_before() {
        let st = fold_lines(&[json!({
            "kind": "due",
            "id": "70a4c740e52c",
            "seat": "seat-a",
            "at": NOW - 3000.0,
            "due_at": NOW + 12_600.0,
            "sentence": "I'll have the first real numbers at 11 PM.",
            "turns": 3,
        })]);
        let (tell, sent) = fake_tell();
        let mut reminded = Reminded::new();

        // Before the stated time: nothing said, the wheel armed for it.
        let (before, wake) = deliver_due(&st, &default_knobs(), NOW, &tell, &mut reminded, &clock());
        assert_eq!(before, Outcome::Unchanged);
        assert_eq!(wake, Some(12_600.0));
        assert!(sent.lock().unwrap().is_empty(), "said before its time: {:?}", sent.lock().unwrap());

        // At the stated time: said once.
        let (at, wake2) = deliver_due(&st, &default_knobs(), NOW + 12_600.0, &tell, &mut reminded, &clock());
        assert_eq!(at, Outcome::Changed);
        assert!(wake2.is_none());
        assert_eq!(sent.lock().unwrap().len(), 1);

        let untimed = fold_lines(&[json!({
            "kind": "due",
            "id": "no-time",
            "seat": "seat-a",
            "at": NOW - 3000.0,
            "sentence": "Both my lanes are busy, so I'll build it at the next free one.",
            "turns": 3,
        })]);
        let (tell2, sent2) = fake_tell();
        let mut reminded2 = Reminded::new();
        let (out, _) = deliver_due(&untimed, &default_knobs(), NOW, &tell2, &mut reminded2, &clock());
        assert_eq!(out, Outcome::Unchanged);
        assert!(sent2.lock().unwrap().is_empty());
    }

}
