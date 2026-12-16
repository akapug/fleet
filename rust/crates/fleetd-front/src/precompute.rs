//! `fleet precompute status|refresh [--due] [--dry-run] [--json]|watch` on duty 1's words, and the refresher's own loop:
//! gen3's Rust arm (fleet-rebuild rust/crates/fleetd-bin/src/cli_precompute.rs) and its composition (compose.rs
//! `build_sole_precompute`) over gen5's seams, the refresher itself fleetd_bones::precompute. The CLI ledger gives the
//! verb duty 1 (ledger/rows.jsonl `invocation:routes:fleet precompute`, 01-front-router), so this is a duty-1 object beside
//! `FrontDuty`: the front composes the seat register (duty 2), the settings fold (duty 11) and the chat door (duty 9) it
//! reads, which `FrontDuty` does not hold.
//!
//! WHY IT IS HERE (owner 12-08 1:52pm PT, "the fix has been lost repeatedly"): gen5's cutover answered this verb
//! not_implemented and ran no refresher, so from 12-07 05:39Z nothing re-forced `tengu_sepia_moth`; each home Claude Code
//! refreshed after that read false, and its seats compacted in the foreground (60-120 s) from 12-07 21:15Z.
//!
//! THE LOOP runs on its own thread (gen3 `PrecomputeRefresher::start`), never on duty 5's clock: a fetching pass starts one
//! headless Claude Code per account (precompute.fetch_timeout_s each), which would hold the shared clock. It starts when the
//! front serves (`Duty::serving`) and only for a front running from an installed release: a test's composed front would
//! otherwise force the flag in the real user's Claude homes.

use fleetd_bones::precompute::{self, PostFn, PrecomputeAnswer, PrecomputeLoopHandle, PrecomputeRefresher, SeatNamesFn, SeatRecordFn, SettingsFn};
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// The verb this duty answers.
pub const VERBS: [&str; 1] = ["precompute"];

/// What a call keeps of its deadline for the answer itself; a pass still running then answers that it runs on.
const ANSWER_MARGIN: Duration = Duration::from_secs(3);

/// How long one read of the seat register serves the refresher's per-seat asks within a pass.
const REGISTER_MEMO: Duration = Duration::from_secs(5);

/// Duty 1's `fleet precompute`.
pub struct PrecomputeDuty {
    refresher: Arc<PrecomputeRefresher>,
    /// Whether this front runs from an installed release, the only front whose loop may write the user's Claude homes.
    live: bool,
    looping: Mutex<Option<PrecomputeLoopHandle>>,
}

impl PrecomputeDuty {
    pub fn new(refresher: Arc<PrecomputeRefresher>, live: bool) -> PrecomputeDuty {
        PrecomputeDuty { refresher, live, looping: Mutex::new(None) }
    }

    /// One `fleet precompute` answer within the call's deadline. A pass that outlives it runs on to its end on its worker
    /// (it holds the refresher's pass lock, so the loop's next tick waits for it) and its report lands in the state file.
    fn answer(&self, args: Vec<String>, left: Duration) -> CliAnswer {
        let (tx, rx) = mpsc::sync_channel::<PrecomputeAnswer>(1);
        let refresher = Arc::clone(&self.refresher);
        if let Err(e) = std::thread::Builder::new().name("precompute-verb".into()).spawn(move || { let _ = tx.send(refresher.serve(&args, None)); }) {
            return CliAnswer::refuse(1, format!("fleet precompute: the pass did not start: {e}"));
        }
        match rx.recv_timeout(left.saturating_sub(ANSWER_MARGIN)) {
            Ok(a) => CliAnswer { lines: a.lines, notes: a.notes, rc: i32::try_from(a.rc).unwrap_or(1) },
            Err(mpsc::RecvTimeoutError::Timeout) => CliAnswer::out(0, vec![format!(
                "fleet precompute: the pass is still running at the call's deadline; it runs to its end and its report lands in {}",
                self.refresher.state_path().display()
            )]),
            Err(mpsc::RecvTimeoutError::Disconnected) => CliAnswer::refuse(1, "fleet precompute: the pass failed: its worker exited without an answer".into()),
        }
    }
}

/// `refresh` writes unless --dry-run (gen3 `is_write_call`); `status` and `watch` read.
fn writes_by_words(request: &Map<String, Value>) -> bool {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    words.first().map(String::as_str) == Some("precompute") && precompute::is_write_call(&words[1..])
}

impl Duty for PrecomputeDuty {
    fn number(&self) -> u8 { 1 }
    fn ops(&self) -> &[&'static str] { &[] }
    fn verbs(&self) -> &[&'static str] { &VERBS }
    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let words = call.words();
        match (call.op, words.first().map(String::as_str)) {
            (WORDS_OP, Some("precompute")) => Ok(self.answer(words[1..].to_vec(), call.left()).to_value()),
            _ => Err(Refusal::new("unsupported_operation")),
        }
    }
    fn writes(&self, op: &str) -> Option<Writes> { (op == WORDS_OP).then_some(writes_by_words as Writes) }

    /// The live front's loop starts here, once it serves.
    fn serving(&self) {
        if !self.live { return; }
        let mut held = self.looping.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_none() {
            match Arc::clone(&self.refresher).start() {
                Ok(handle) => *held = Some(handle),
                Err(e) => eprintln!("fleetd: precompute: the refresher loop did not start ({e}); `fleet precompute refresh` still runs a pass"),
            }
        }
    }

    fn stop(&self) {
        if let Some(handle) = self.looping.lock().unwrap_or_else(|e| e.into_inner()).take() { handle.stop(); }
    }
}

/// The refresher over this front's seams (gen3 compose.rs `build_sole_precompute`): settings from duty 11's fold, the seat
/// register from duty 2 (one read serves a pass's per-seat asks, `REGISTER_MEMO`), and its pages as keyed machine DMs from
/// the `bones` sender to precompute.notify_seat, else tasks.trunk_keeper.escalation_seat (gen3's target order).
pub fn refresher(
    global: &Path, chat_dir: &Path, state_root: &Path,
    seats: Arc<fleetd_seats::SeatsDuty>, settings: Arc<fleetd_store::SettingsDuty>,
) -> Arc<PrecomputeRefresher> {
    let setting = crate::residentpasses::Setting::from_duty(settings);
    let setting: SettingsFn = Arc::new(move |key: &str| setting.found(key));
    type Memo = Option<(Instant, Arc<BTreeMap<String, Map<String, Value>>>)>;
    let memo: Arc<Mutex<Memo>> = Arc::new(Mutex::new(None));
    let read = Arc::new(move || -> Arc<BTreeMap<String, Map<String, Value>>> {
        let mut held = memo.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, records)) = held.as_ref().filter(|(at, _)| at.elapsed() < REGISTER_MEMO) { return Arc::clone(records); }
        let records = Arc::new(seats.records().unwrap_or_default());
        *held = Some((Instant::now(), Arc::clone(&records)));
        records
    });
    let names_read = Arc::clone(&read);
    let seat_names: SeatNamesFn = Arc::new(move || names_read().keys().cloned().collect());
    let seat_record: SeatRecordFn = Arc::new(move |seat: &str| read().get(seat).cloned());
    let (tell, target_setting) = (crate::landtell::bones(chat_dir, state_root), Arc::clone(&setting));
    let post: PostFn = Arc::new(move |text: &str, key: &str| {
        let pick = |k: &str| target_setting(k).and_then(|v| v.as_str().map(str::to_owned)).filter(|s| !s.trim().is_empty());
        pick("precompute.notify_seat").or_else(|| pick("tasks.trunk_keeper.escalation_seat")).is_some_and(|to| tell(&to, text, key).is_ok())
    });
    let user_home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from);
    Arc::new(PrecomputeRefresher::new(global.to_path_buf(), user_home, setting, seat_names, seat_record, post))
}

/// Whom a refused latch relaunch pages: the seat `bones.latch.page_seat` names, else the keeper's escalation lead.
fn latch_page_to(named: Option<String>, lead: impl FnOnce() -> Result<Option<String>, String>) -> Result<String, String> {
    let set = |s: &String| !s.trim().is_empty();
    match named.filter(set) {
        Some(to) => Ok(to),
        None => lead()?.filter(set).ok_or_else(|| "no page seat is named and the keeper names no escalation lead".to_string()),
    }
}

/// Mount the LATCHED-seat source beside the front's other bones sources (gen3 `fleetd/bones/latch.py` `LatchRecord`):
/// `fleetd_bones::latch::mount` over the detector ported in `fleetd_bones::precompute::Detector`. The `detect` seam is the
/// detector's own `detect_seam`; `seat_record` and `read_turn` read the seat register and the seat's turn (the same reads
/// `fleet seat state` uses). The relaunch door is `SeatsDuty::relaunch_by_kernel(seat, &[])`, the same door
/// `Seams.relaunch` uses, with no flags. A refusal is sent through `tell`, to
/// `bones.latch.page_seat` or else `escalation_lead`, keyed by the obligation.
pub fn latch(
    bones: &fleetd_bones::Bones,
    global: &Path,
    seats: Arc<fleetd_seats::SeatsDuty>,
    setting: &crate::residentpasses::Setting,
    tell: fleetd_bones::bnw::Tell,
) -> Result<(), String> {
    // The detector reads the same three seams the refresher above does: the settings fold, the seat names, each seat's
    // register record. A 5 s memo keeps one register read serving the detector's per-seat asks within a poll. The setting
    // is an Arc over the fold, so the detector's seam holds its own clone (the `dyn Fn` seam is 'static, never a borrow).
    let setting_for_detector = setting.clone();
    let detector_setting: SettingsFn = Arc::new(move |key: &str| setting_for_detector.found(key));
    // `read_turn` and the relaunch door both need the seat duty. Clone them before the register
    // reader's `move` takes the only handle.
    let seats_for_turn = Arc::clone(&seats);
    let door = Arc::clone(&seats);
    type Memo = Option<(Instant, Arc<BTreeMap<String, Map<String, Value>>>)>;
    let memo: Arc<Mutex<Memo>> = Arc::new(Mutex::new(None));
    let read = Arc::new(move || -> Arc<BTreeMap<String, Map<String, Value>>> {
        let mut held = memo.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, records)) = held.as_ref().filter(|(at, _)| at.elapsed() < REGISTER_MEMO) {
            return Arc::clone(records);
        }
        let records = Arc::new(seats.records().unwrap_or_default());
        *held = Some((Instant::now(), Arc::clone(&records)));
        records
    });
    let detector_names = Arc::clone(&read);
    let detector_names: SeatNamesFn = Arc::new(move || detector_names().keys().cloned().collect());
    let detector_records = Arc::clone(&read);
    let detector_record: SeatRecordFn = Arc::new(move |seat: &str| detector_records().get(seat).cloned());
    let detector = fleetd_bones::precompute::Detector::new(
        detector_setting,
        detector_names,
        detector_record,
        PathBuf::from("/proc"),
    );
    let detector = Arc::new(detector.with_checkpoints(global.join(".state")));

    // latch::mount seams. `detect` is the detector's own verdict read.
    let detect: fleetd_bones::latch::Detect = {
        let detector = Arc::clone(&detector);
        Arc::new(move || detector.detect_seam())
    };
    // `seat_record(seat)` -> the register record as a SeatRegister; `turn_stamp` is the hook record's stat, so a rewritten
    // turn re-reads (gen3 `_stamp`), bounded to the record the front already settles.
    let seat_record: fleetd_bones::latch::SeatRecord = {
        // Read from the register each time, never the memo: the remedy's last look before it restarts a seat is this one,
        // and a seat that came up again inside the memo's life would still show the process it left.
        let register = Arc::clone(&seats_for_turn);
        let global = global.to_path_buf();
        Arc::new(move |seat: &str| {
            let rec = register.records().ok().and_then(|mut all| all.remove(seat)).unwrap_or_default();
            let text = |k: &str| rec.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
            let session = text("session");
            // gen3 `latch._stamp`: the hook record's (ino, size, mtime_ns) — its stat alone holds the read, so a rewritten
            // turn re-reads. The front's record cache already settles a racy rewrite, so the digest arm is not repeated.
            let turn_stamp = session.as_deref().and_then(|sess| {
                use std::os::unix::fs::MetadataExt;
                let path = fleetd_seats::gather::counters_path(&global, sess);
                let m = std::fs::metadata(&path).ok()?;
                Some(format!("{}:{}:{}", m.ino(), m.len(), m.mtime()))
            });
            fleetd_bones::loops::SeatRegister {
                session,
                session_pid: rec.get("session_pid").and_then(Value::as_u64).map(|p| p as u32),
                turn_stamp,
            }
        })
    };
    // `read_turn(session, now)` -> the seat's turn state, the read `fleet seat state` shows (gen3 `turn`). The poller hands
    // a session; resolve it to its seat and reuse the front's own turn read.
    let read_turn: fleetd_bones::latch::ReadTurn = {
        let read = Arc::clone(&read);
        let seats = seats_for_turn;
        Arc::new(move |session: &str, now: f64| {
            let seat = read()
                .iter()
                .find(|(_, rec)| rec.get("session").and_then(Value::as_str) == Some(session))
                .map(|(seat, _)| seat.clone());
            match seat {
                Some(seat) => {
                    let (state, why) = fleetd_seats::atrest::turn_state(&seats, &seat, now);
                    (state.map(str::to_owned), if why.is_empty() { None } else { Some(why) })
                }
                None => (None, Some(format!("no seat owns the session {session}"))),
            }
        })
    };
    let confirm: fleetd_bones::latch::Confirm = {
        // The register itself, never the memo, as `seat_record` above reads it.
        let (detector, register) = (Arc::clone(&detector), Arc::clone(&door));
        let record: SeatRecordFn = Arc::new(move |seat: &str| register.records().ok().and_then(|mut all| all.remove(seat)));
        Arc::new(move |seat: &str, pid: u32| detector.confirm(seat, pid, Arc::clone(&record)))
    };
    // The same door Seams.relaunch uses (lib.rs seat_bodies): no flags, so the verb runs at the end of the turn.
    let relaunch: fleetd_bones::latch::Relaunch = Arc::new(move |seat: &str| {
        let (rc, said) = door.relaunch_by_kernel(seat, &[]);
        (rc, Some(said))
    });
    // Whom: bones.latch.page_seat, else the keeper's escalation lead (gen3's order). "paged" is recorded only after tell
    // succeeds. `Setting` is an Arc over the fold, so the closure holds its own clone.
    let lead = crate::escalation_lead(global);
    let page_setting = setting.clone();
    let page: fleetd_bones::latch::PageSeat = Arc::new(move |body: &str, key: &str| {
        let to = latch_page_to(page_setting.text("bones.latch.page_seat"), || lead())?;
        tell(&to, body, key)?;
        Ok(to)
    });

    let every = fleetd_infra::time::safe_duration_secs(setting.num("bones.latch.every_s").unwrap_or(60.0).max(1.0));
    let again = setting.clone();
    let window = setting.clone();
    let limit = fleetd_bones::latch::Limit {
        file: global.join(".state").join("latch-relaunch.json"),
        again_s: Arc::new(move || again.num("bones.latch.relaunch_again_s").unwrap_or(86_400.0)),
        outcome_window: Arc::new(move || window.num("bones.latch.outcome_window").unwrap_or(6.0)),
    };
    fleetd_bones::latch::mount(bones, every, detect, seat_record, read_turn, confirm, relaunch, limit, page)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::duty::register;
    use crate::routes::Table;
    use fleetd_infra::duty::Roster;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The setting names whom a refused relaunch pages; unset or blank, the keeper's lead; neither, the page says so.
    #[test]
    fn a_refused_latch_relaunch_pages_the_named_seat_then_the_lead() {
        let lead = || Ok(Some("lead-x".to_string()));
        assert_eq!(latch_page_to(Some("pager-x".into()), lead), Ok("pager-x".to_string()));
        assert_eq!(latch_page_to(Some(" ".into()), lead), Ok("lead-x".to_string()));
        assert_eq!(latch_page_to(None, lead), Ok("lead-x".to_string()));
        assert!(latch_page_to(None, || Ok(None)).unwrap_err().contains("no escalation lead"));
        assert_eq!(latch_page_to(None, || Err("unread".into())), Err("unread".to_string()));
    }

    struct Nobody;

    impl Roster for Nobody {
        fn known(&self, _name: &str) -> Option<bool> {
            None
        }
    }

    /// The two units gen 1 installed on the hub (~/.config/systemd/user, read 12-08): what each one's ExecStart says
    /// after `fleet`. Gen3's door held both off (routes.json old_timers_off) because its resident did the work; gen5 ran
    /// no resident and served neither verb, so the force lapsed. Either unit may be turned back on: both must reach a
    /// built duty, and `watch` must answer at once (its unit restarts what exits; it holds no loop of its own).
    const UNIT_WORDS: [(&str, &[&str]); 2] = [
        ("fleet-precompute.service (fleet-precompute.timer)", &["precompute", "refresh", "--due"]),
        ("fleet-precompute-watch.service", &["precompute", "watch"]),
    ];

    fn tmp(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("front-precompute-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A refresher over an empty temp tree: no account home, no seat, a fetch that never runs.
    fn bare(dir: &Path) -> Arc<PrecomputeRefresher> {
        let orca = dir.join("orca").to_string_lossy().into_owned();
        let setting: SettingsFn = Arc::new(move |key: &str| match key {
            "seats.orca_user_data" => Some(Value::String(orca.clone())),
            _ => None,
        });
        Arc::new(PrecomputeRefresher::with_overrides(
            dir.join("global"),
            dir.to_path_buf(),
            dir.join("proc"),
            setting,
            Arc::new(Vec::new),
            Arc::new(|_| None),
            Arc::new(|_, _| true),
            Arc::new(|_, _, _, _| Ok(0)),
        ))
    }

    fn request(words: &[&str]) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("words".into(), Value::Array(words.iter().map(|w| Value::String((*w).into())).collect()));
        m
    }

    #[test]
    fn the_installed_precompute_units_reach_a_built_duty() {
        let dir = tmp("units");
        let duty: Arc<dyn Duty> = Arc::new(PrecomputeDuty::new(bare(&dir), false));
        let registry = register(&Table::ledger(), vec![Arc::clone(&duty)]).expect("duty 1 may claim fleet precompute");
        for (unit, words) in UNIT_WORDS {
            let req = request(words);
            let served = registry.route_words(&req).unwrap_or_else(|u| panic!("{unit}: {words:?} is not served: {:?}", u.refusal));
            assert_eq!(served.duty.number(), 1, "{unit}");
            assert!(served.duty.verbs().contains(&"precompute"), "{unit}: routed to a duty that does not claim the verb");
            let call = Call { op: WORDS_OP, request: &req, caller: None, roster: &Nobody, deadline: Instant::now() + Duration::from_secs(30) };
            let answer = served.duty.call(&call).unwrap_or_else(|r| panic!("{unit}: refused {r:?}"));
            assert_eq!(answer["rc"], Value::from(0), "{unit}: {answer}");
        }
        assert!(writes_by_words(&request(&["precompute", "refresh", "--due"])));
        assert!(!writes_by_words(&request(&["precompute", "refresh", "--dry-run"])));
        assert!(!writes_by_words(&request(&["precompute", "status"])));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_front_not_run_from_a_release_starts_no_loop() {
        let dir = tmp("loop");
        let duty = PrecomputeDuty::new(bare(&dir), false);
        duty.serving();
        assert!(duty.looping.lock().unwrap().is_none());
        let live = PrecomputeDuty::new(bare(&dir), true);
        live.serving();
        assert!(live.looping.lock().unwrap().is_some());
        live.stop();
        assert!(live.looping.lock().unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
