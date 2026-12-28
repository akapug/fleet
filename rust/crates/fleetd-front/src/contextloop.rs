//! The model is Python's, ported line for line: the streamed fold of the transcript (`_consume`, resumed from the last
//! complete line and kept per transcript, 6 at once), what the fold says (`series`, `floor`, `floors`,
//! `summary_size`, `window_estimate`), the replay (`knobs`, `prep`, `simulate`, `actual`, `best`) and which
//! transcript is a seat's (the chat roster's session and cwd, the config homes `seatconfig.claude_homes` names and every
//! minted seat's projects root). The JSON answer is built in Python's own key order and written by `json.dumps`'s rules
//! ([`pyjson::dumps_default`]), so the bytes are the ones the Python front prints.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use fleetd_infra::argv::asks_help;
use fleetd_infra::duty::CliAnswer as Answer;
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::heap::locked as relock;
use fleetd_infra::pyjson::{self as pyjson, PyJson};
use fleetd_infra::time::UtcTimestamp;
use fleetd_infra::transcript;
use serde_json::{Map as JsonMap, Value as JsonValue};

type Why = String;
/// This verb's parts: the answer's plain Rust values, the fold, which transcript is a seat's, what the fold says and the
/// replay at another knob, the model, and the verb itself.
mod values;
mod fold;
mod read;
mod say;
mod model;
mod serve;

use fold::{fold_read, First, Fold};
use model::{summary_lines, view};
use read::{exact_index, locate, project_dirs, Exact};
use say::{floor, floors, replay, replay_json, series, summary_size, trunc, window_estimate};
use serve::stamp;
use values::*;

pub use serve::answer;

/// contextloop.py's constants.
const CHARS_PER_TOKEN: f64 = 2.7;
const FIRE_PCT: i64 = 74;
const FIRE_PCT_RANGE: (i64, i64) = (72, 76);
const PRICE_CACHE_READ: f64 = 0.1;
const PRICE_CACHE_WRITE: f64 = 1.25;
const PRICE_OUTPUT: i64 = 5;
const REGROUND_READS: i64 = 5;
const SLIP_CALLS: i64 = 50;
const SUMMARY_TOKENS: i64 = 6700;
const TEXT_KEEP: usize = 64;
const IDS_KEEP: usize = 256;
const ATTACH_LOOK: usize = 600;
const RESTORED: &[&str] = &[
    "file",
    "task_status",
    "environment",
    "model",
    "session_context",
    "date",
    "compact_file_reference",
    "remote_session_change",
];
const EXACT_KEYS: &[(&str, &str)] = &[
    ("compaction summary", "compact_summary"),
    ("deferred tool names", "deferred_tool_names"),
    ("agent listing", "agent_listing"),
    ("MCP server instructions", "mcp_instructions"),
    ("SessionStart hook text", "sessionstart_additionalContext"),
    ("skill listing", "skill_listing(if resent)"),
    ("restored files, tasks and environment", "misc_restored(file/task/env/model)"),
];
/// `KNOBS`: (name, lo, hi, step), in the order Python walks them.
const KNOBS: &[(&str, i64, i64, i64)] =
    &[("W", 120000, 1000000, 10000), ("F", 40000, 160000, 1000), ("G", 0, 60, 1), ("M", 2, 30, 1), ("D", 0, 100, 1)];
/// `DEFAULTS`, in `KNOBS` order.
const DEFAULTS: [i64; 5] = [400000, 106000, 5, 10, 24];

const USAGE: &str = "usage: fleet loop [SEAT] [--session ID] [--W N] [--F N] [--G N] [--M N] [--D N] [--json]\n\
One seat's context loop, read from its own transcript: each request's size, its compactions, what every request\n\
re-sends (the floor, MEASURED, and its parts, ESTIMATE), the injector's budgets, and a replay of the history at\n\
another window W, floor F, re-grounding G, with the best window under M compactions a day, and the same history\n\
reset by a `cv distill` pack of D% of each window's growth instead of a compaction. No SEAT lists the\n\
seats.";
const VALUED: &[&str] = &["--session", "--W", "--F", "--G", "--M", "--D"];

/// The injector's per-turn limits `budgets()` reports: (setting, default, what, unit, catalog floor, catalog ceiling).
const BUDGETS: &[(&str, i64, &str, &str, i64, i64)] = &[
    ("inject.pinned_budget", 1860, "always-on rules, per turn", "B", 0, 65536),
    ("inject.jit_budget", 3200, "entries matched to the prompt, per turn", "B", 0, 32768),
];
/// Fixed per-turn entry caps.
const JIT_CAP: i64 = 8;
const TURN_ENTRY_BUDGET: i64 = 8;
/// The fixed caps `budgets()` lists after the settings: (limit, what, unit).
const CAPS: &[(i64, &str, &str)] = &[
    (800, "a matched rule's preconditions, per turn", "B"),
    (JIT_CAP, "matched entries per turn", "entries"),
    (TURN_ENTRY_BUDGET, "entries per turn over every firing lane", "entries"),
    (400, "one entry's line", "B"),
    (280, "one reflex steer", "B"),
    (350, "the operator digest", "B"),
];


/// The estate `fleet loop` reads: the fleet's `_global` dir (its settings, the seats' records beside it), the chat store
/// whose roster names the seats, and the folds the front holds across calls.
pub struct LoopEstate {
    pub fleet_global: PathBuf,
    pub state_root: PathBuf,
    pub chat_dir: Option<PathBuf>,
    pub folds: Arc<LoopMount>,
}

/// The folds `fleet loop` holds and the reads running behind an answer, one per front.
pub struct LoopMount {
    /// Held folds, least recently read first.
    slots: Mutex<Vec<(PathBuf, Arc<Slot>)>>,
    /// The thread folding each transcript for [`LoopMount::read_within`], while it runs.
    runners: Mutex<HashMap<PathBuf, Arc<Runner>>>,
}

#[derive(Default)]
struct Slot {
    fold: Mutex<Option<Fold>>,
    /// (bytes read, bytes to read) while a read runs.
    reading: Mutex<Option<(u64, u64)>>,
}

#[derive(Default)]
struct Runner {
    done: Mutex<Option<Result<Arc<Slot>, std::io::Error>>>,
    cv: Condvar,
}

/// Ensures a spawned `loop-fold` worker always retires its `LoopMount::runners` entry and wakes any waiting
/// `read_within` callers—both on normal completion (even when every caller already timed out) and on unwind.
struct RunnerGuard {
    mount: Arc<LoopMount>,
    path: PathBuf,
    runner: Option<Arc<Runner>>,
}

impl RunnerGuard {
    fn complete(&mut self, got: Result<Arc<Slot>, std::io::Error>) {
        let Some(runner) = self.runner.take() else {
            return;
        };
        {
            let mut runners = relock(&self.mount.runners);
            if runners.get(&self.path).is_some_and(|r| Arc::ptr_eq(r, &runner)) {
                runners.remove(&self.path);
            }
        }
        if Arc::strong_count(&runner) > 1 {
            *relock(&runner.done) = Some(got);
            runner.cv.notify_all();
        }
    }
}

impl Drop for RunnerGuard {
    fn drop(&mut self) {
        self.complete(Err(std::io::Error::other("the fold panicked")));
    }
}

impl Default for LoopMount {
    fn default() -> Self {
        Self::new()
    }
}

impl LoopMount {
    /// The heap census's reading of what the folds hold now: (runners, ids, id_at, ups) summed over the held folds. A
    /// slot whose fold is busy (a read holds it) is skipped rather than waited on.
    pub fn census_counts(&self) -> (usize, usize, usize, usize) {
        let runners = relock(&self.runners).len();
        let slots: Vec<Arc<Slot>> = relock(&self.slots).iter().map(|(_, s)| Arc::clone(s)).collect();
        let (mut ids, mut id_at, mut ups) = (0, 0, 0);
        for slot in slots {
            if let Ok(held) = slot.fold.try_lock() {
                if let Some(f) = held.as_ref() {
                    ids += f.ids.len();
                    id_at += f.id_at.len();
                    ups += f.ups.len();
                }
            }
        }
        (runners, ids, id_at, ups)
    }

    pub fn new() -> Self {
        Self { slots: Mutex::new(Vec::new()), runners: Mutex::new(HashMap::new()) }
    }

    /// `Folds._slot`: the held slot for `path`, made most recently read; idle slots past `cap` dropped, oldest first.
    fn slot(&self, path: &Path, cap: usize) -> Arc<Slot> {
        let mut held = relock(&self.slots);
        let slot = match held.iter().position(|(p, _)| p == path) {
            Some(at) => held.remove(at).1,
            None => Arc::new(Slot::default()),
        };
        held.push((path.to_path_buf(), Arc::clone(&slot)));
        let cap = cap.max(1);
        let mut at = 0;
        while held.len() > cap && at < held.len() {
            if Arc::strong_count(&held[at].1) == 1 {
                held.remove(at);
            } else {
                at += 1;
            }
        }
        slot
    }

    fn peek(&self, path: &Path) -> Option<Arc<Slot>> {
        relock(&self.slots).iter().find(|(p, _)| p == path).map(|(_, s)| Arc::clone(s))
    }

    /// `Folds.read_within`: the fold of `path` when it is ready inside `wall_s`, else how far the read got; the read goes
    /// on behind the caller and a later call joins it or takes what it held.
    fn read_within(self: &Arc<Self>, path: &Path, wall_s: f64, cap: usize, home: String) -> Within {
        let runner = {
            let mut runners = relock(&self.runners);
            match runners.get(path) {
                Some(r) if relock(&r.done).is_none() => Arc::clone(r),
                _ => {
                    let r = Arc::new(Runner::default());
                    runners.insert(path.to_path_buf(), Arc::clone(&r));
                    let (me, p, theirs) = (Arc::clone(self), path.to_path_buf(), Arc::clone(&r));
                    let spawned = std::thread::Builder::new().name("loop-fold".into()).spawn(move || {
                        fleetd_infra::dutyio::fold("loop-fold", || {
                            let mut guard = RunnerGuard { mount: Arc::clone(&me), path: p.clone(), runner: Some(theirs) };
                            let slot = me.slot(&p, cap);
                            let got = fold_read(&slot, &p, &home).map(|()| slot);
                            guard.complete(got);
                        });
                    });
                    if spawned.is_err() {
                        runners.remove(path);
                        return Within::Failed(std::io::Error::other("the fold could not start"));
                    }
                    r
                }
            }
        };
        let deadline = Instant::now() + fleetd_infra::time::safe_duration_secs(wall_s.max(0.0));
        let mut done = relock(&runner.done);
        while done.is_none() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            done = runner.cv.wait_timeout(done, deadline - now).map(|(g, _)| g).unwrap_or_else(|e| e.into_inner().0);
        }
        let got = match done.as_ref() {
            Some(Ok(slot)) => Within::Ready(Arc::clone(slot)),
            Some(Err(e)) => Within::Failed(std::io::Error::new(e.kind(), e.to_string())),
            None => {
                drop(done);
                let (read, end) = self.peek(path).and_then(|s| *relock(&s.reading)).unwrap_or((0, 0));
                return Within::Folding(read, end);
            }
        };
        drop(done);
        got
    }
}
enum Within {
    Ready(Arc<Slot>),
    Folding(u64, u64),
    Failed(std::io::Error),
}

/// One setting, read as the resolver reads it and held to its catalog law; a value outside it, or an unreadable settings
/// file, is refused rather than guessed.
fn setting(mount: &LoopEstate, key: &str) -> Result<JsonValue, Why> {
    fleetd_store::SettingsDuty::new(&mount.fleet_global)
        .fold()
        .get("fleet")
        .and_then(|p| p.lookup(key, None))
        .map(|(v, _)| fleetd_store::settings::val::to_serde(&v))
        .ok_or_else(|| format!("setting {key} is not readable"))
}

fn int_setting(mount: &LoopEstate, key: &str, lo: i64, hi: i64) -> Result<i64, Why> {
    match setting(mount, key)?.as_i64() {
        Some(n) if (lo..=hi).contains(&n) => Ok(n),
        _ => Err(format!("setting {key} is outside its catalog law")),
    }
}

fn words_setting(mount: &LoopEstate, key: &str) -> Result<Vec<String>, Why> {
    match setting(mount, key)? {
        JsonValue::Array(items) if !items.is_empty() => items
            .into_iter()
            .map(|w| match w {
                JsonValue::String(s) if !s.trim().is_empty() => Ok(s),
                _ => Err(format!("setting {key} holds no words")),
            })
            .collect(),
        _ => Err(format!("setting {key} holds no words")),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use super::fold::consume;
    use super::say::knobs;

    #[test]
    fn float_formats_round_as_the_percent_formats_do() {
        let cases: &[(f64, &str, &str, &str, i64)] = &[
            (0.5, "0", "0.5", "+0.5", 0),
            (2.5, "2", "2.5", "+2.5", 2),
            (-0.0, "-0", "-0.0", "-0.0", 0),
            (123456.789, "123457", "123456.8", "+123456.8", 123456),
            (99.95, "100", "100.0", "+100.0", 99),
            (0.0, "0", "0.0", "+0.0", 0),
        ];
        for &(x, f0, f1, p1, d) in cases {
            assert_eq!(
                (format!("{x:.0}"), format!("{x:.1}"), format!("{x:+.1}"), trunc(x)),
                (f0.into(), f1.into(), p1.into(), d),
                "{x}"
            );
        }
        assert_eq!((round_int(0.5), round_int(1.5), round_int(-2.5)), (0, 2, -2));
    }

    #[test]
    fn float_sum_is_the_compensated_sum() {
        // The compensation is what a plain sum loses: 1e16 swallows 1.0 and gives 0.0 back.
        assert_eq!(py_fsum([1e16, 1.0, -1e16]), 1.0);
        assert_eq!((1e16 + 1.0) - 1e16, 0.0);
        assert_eq!(py_fsum([0.5, 0.25, 0.125]), 0.875);
        assert_eq!(py_fsum(std::iter::empty()), 0.0);
    }

    #[test]
    fn knobs_clamp_to_their_range_and_step() {
        let ask = |w: &str| knobs(None, None, &HashMap::from([("W".to_string(), w.to_string())]))[0];
        assert_eq!(ask("9.5e18"), 1000000);
        assert_eq!(ask("-9.5e18"), 120000);
        assert_eq!(ask("1e300"), 1000000);
        assert_eq!(ask("455000"), 460000);
        assert_eq!(ask("abc"), 400000);
        // nan and inf PARSE in Rust, so they land on the knob's high end; main deferred on them instead.
        assert_eq!(ask("nan"), 1000000);
        assert_eq!(ask("inf"), 1000000);
    }

    #[test]
    fn a_stamp_reads_as_the_one_reader_reads_it() {
        let at = |s: &str| stamp(Some(&JsonValue::String(s.to_owned())));
        assert_eq!(at("2026-11-08T00:00:01Z"), Some(1794096001.0));
        assert_eq!(at("2026-11-08T00:00:01.5+05:30"), Some(1794076201.5));
        assert_eq!(at("2026-11-08"), Some(1794096000.0));
        assert_eq!(at(""), None);
        assert_eq!(at("yesterday"), None);
        assert_eq!(at("2026-02-30T00:00:00Z"), None);
        assert_eq!(stamp(Some(&JsonValue::Number(serde_json::Number::from(5)))), None);
        let frac = at("2026-11-08T00:00:01.123456789Z").unwrap();
        let want = 1794096001.0 + f64::from(123456789_u32) / 1e9;
        assert_eq!(frac, want);
    }

    #[test]
    fn the_fold_measures_the_floor_and_seals_it() {
        let mut f = Fold::new(FileStamp::default());
        let lines = [
            r#"{"type":"system","subtype":"compact_boundary","timestamp":"2026-11-08T00:00:00Z","compactMetadata":{"preTokens":740000,"postTokens":9000,"trigger":"auto"}}"#,
            r#"{"type":"attachment","attachment":{"type":"instructions","files":[{"path":"/x/CLAUDE.md","content":"abcdefghij"}]}}"#,
            r#"{"type":"assistant","timestamp":"2026-11-08T00:00:01Z","message":{"id":"m1","role":"assistant","usage":{"input_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":20,"output_tokens":7}}}"#,
            r#"{"type":"attachment","attachment":{"type":"instructions","files":[{"path":"/x/LATE.md","content":"zz"}]}}"#,
            r#"not json "usage" "role":"assistant""#,
        ];
        for l in lines {
            consume(&mut f, format!("{l}\n").as_bytes(), "/home/u");
        }
        assert_eq!(f.reqs.len(), 1);
        assert_eq!(f.comp.len(), 1);
        assert_eq!(f.after.parts.len(), 1);
        let fl = floor(&f, &Exact::default()).unwrap();
        assert_eq!((fl.first.ctx, fl.estimated, fl.remainder), (125, 4, 21));
        assert_eq!(floors(&f), vec![125]);
        assert_eq!(window_estimate(&f), Some(1000000));
    }

    #[test]
    fn timed_out_fold_releases_runner_and_evicts_slot_past_cap() {
        let dir = std::env::temp_dir().join(format!("cli-loop-runner-leak-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let line = concat!(
            r#"{"type":"assistant","timestamp":"2026-11-08T00:00:01Z","message":{"id":"m1","role":"assistant","#,
            r#""usage":{"input_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":20,"output_tokens":7}}}"#,
            "\n"
        );
        let t1 = dir.join("one.jsonl");
        let t2 = dir.join("two.jsonl");
        fs::write(&t1, line).unwrap();
        fs::write(&t2, line).unwrap();

        let mount = Arc::new(LoopMount::new());
        let slot1 = mount.slot(&t1, 1);
        let hold = relock(&slot1.fold);
        assert!(matches!(mount.read_within(&t1, 0.0, 1, "/home/u".to_owned()), Within::Folding(_, _)));
        assert_eq!(mount.census_counts().0, 1);

        let runner = Arc::clone(relock(&mount.runners).get(&t1).expect("in-flight runner"));
        let weak_runner = Arc::downgrade(&runner);
        drop(hold);
        drop(slot1);

        {
            let mut done = relock(&runner.done);
            while done.is_none() {
                done = runner.cv.wait(done).unwrap_or_else(|e| e.into_inner());
            }
        }
        drop(runner);
        assert_eq!(mount.census_counts().0, 0);
        while weak_runner.strong_count() > 0 {
            std::thread::yield_now();
        }

        let slot2 = match mount.read_within(&t2, 10.0, 1, "/home/u".to_owned()) {
            Within::Ready(slot) => slot,
            Within::Folding(_, _) => panic!("expected t2 fold to finish"),
            Within::Failed(_) => panic!("expected t2 fold to succeed"),
        };
        drop(slot2);
        let held: Vec<PathBuf> = relock(&mount.slots).iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(held, vec![t2]);
        assert_eq!(mount.census_counts().0, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn runner_guard_drop_clears_runners_and_wakes_waiter_on_panic() {
        let mount = Arc::new(LoopMount::new());
        let path = PathBuf::from("/nonexistent/panic-transcript.jsonl");
        let runner = Arc::new(Runner::default());
        relock(&mount.runners).insert(path.clone(), Arc::clone(&runner));
        assert_eq!(mount.census_counts().0, 1);

        let guard = RunnerGuard { mount: Arc::clone(&mount), path, runner: Some(Arc::clone(&runner)) };
        drop(guard);

        assert_eq!(mount.census_counts().0, 0);
        assert!(matches!(*relock(&runner.done), Some(Err(_))));
    }
}
