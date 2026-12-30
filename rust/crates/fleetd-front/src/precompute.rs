
use fleetd_bones::precompute::{self, PostFn, PrecomputeAnswer, PrecomputeLoopHandle, PrecomputeRefresher, SeatNamesFn, SeatRecordFn, SettingsFn, SharedHomes};
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// The verb this duty answers.
pub const VERBS: &[&str] = &["precompute"];

/// What a call keeps of its deadline for the answer itself; a pass still running then answers that it runs on.
const ANSWER_MARGIN: Duration = Duration::from_secs(3);

/// How long one read of the seat register serves the refresher's per-seat asks within a pass.
const REGISTER_MEMO: Duration = Duration::from_secs(5);

/// Each seat's record, by name.
type Records = BTreeMap<String, Map<String, Value>>;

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
        if let Err(e) = std::thread::Builder::new().name("precompute-verb".into()).spawn(move || { let _ = tx.send(fleetd_infra::dutyio::fold("precompute-verb", || refresher.serve(&args, None))); }) {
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

fn writes_by_words(request: &Map<String, Value>) -> bool {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    words.first().map(String::as_str) == Some("precompute") && precompute::is_write_call(&words[1..])
}

impl Duty for PrecomputeDuty {
    fn number(&self) -> u8 { 1 }
    fn ops(&self) -> &[&'static str] { &[] }
    fn verbs(&self) -> &[&'static str] { VERBS }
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

pub fn refresher_with_homes(
    global: &Path, chat_dir: &Path, state_root: &Path,
    seats: Arc<fleetd_seats::SeatsDuty>, settings: Arc<fleetd_store::SettingsDuty>,
    shared_homes: SharedHomes,
) -> Arc<PrecomputeRefresher> {
    let setting = crate::residentpasses::Setting::from_duty(settings);
    let keeper_global = global.to_path_buf();
    // The seat a line names and the seat it is sent to are this one reading: the keeper of precompute, else the seat named.
    let setting: SettingsFn = Arc::new(move |key: &str| {
        let keeper = (key == "precompute.notify_seat").then(|| fleetd_seats::realms::keeper_of(&keeper_global, None, &["precompute", "rust/crates/fleetd-bones/src/precompute.rs"]));
        keeper.flatten().map(Value::String).or_else(|| setting.found(key))
    });
    let helper_duty = Arc::clone(&seats);
    let helper_census = seats
        .helper_census()
        .cloned()
        .unwrap_or_else(|| fleetd_planner::census::helper_census(global));
    type Memo = Option<(Instant, Arc<Records>)>;
    let memo: Arc<Mutex<Memo>> = Arc::new(Mutex::new(None));
    let read = Arc::new(move || -> Result<Arc<Records>, String> {
        let mut held = memo.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, records)) = held.as_ref().filter(|(at, _)| at.elapsed() < REGISTER_MEMO) { return Ok(Arc::clone(records)); }
        let records = Arc::new(seats.records()?);
        *held = Some((Instant::now(), Arc::clone(&records)));
        Ok(records)
    });
    let names_read = Arc::clone(&read);
    let seat_names: SeatNamesFn = Arc::new(move || Ok(names_read()?.keys().cloned().collect()));
    let helpers: fleetd_bones::precompute::HelpersFn = Arc::new(move |seat: &str| helpers_of(&helper_duty, &helper_census, seat));
    let seat_record: SeatRecordFn = Arc::new(move |seat: &str| read().ok()?.get(seat).cloned());
    let (tell, target_setting) = (crate::landtell::bones(chat_dir, state_root), Arc::clone(&setting));
    let post: PostFn = Arc::new(move |text: &str, key: &str| {
        let pick = |k: &str| target_setting(k).and_then(|v| v.as_str().map(str::to_owned)).filter(|s| !s.trim().is_empty());
        pick("precompute.notify_seat").or_else(|| pick("tasks.trunk_keeper.escalation_seat")).is_some_and(|to| tell(&to, text, key).is_ok())
    });
    let user_home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from);
    let (arm_setting, arm_global) = (Arc::clone(&setting), global.to_path_buf());
    let arm: fleetd_bones::precompute::ArmFn = Arc::new(move |seat: &str, record: &Map<String, Value>| {
        use fleetd_infra::scoped_words::{ARMS, PROFILES, PROFILE_OF};
        let held: Map<String, Value> = [ARMS, PROFILES, PROFILE_OF].iter().filter_map(|k| Some(((*k).to_owned(), arm_setting(k)?))).collect();
        let native = arm_setting("seats.native_family");
        let named = fleetd_seats::profiles::Named::of(&arm_global, seat, record, native.as_ref().and_then(Value::as_str));
        fleetd_seats::profiles::arms(|k| held.get(k), named.who())
    });
    let (res_global, res_front) = (global.to_path_buf(), state_root.to_path_buf());
    let resolve_seat: fleetd_bones::precompute::ResolveSeatFn = Arc::new(move |raw: String| {
        fleetd_seats::record::current_name(&res_global, &res_front, raw)
    });
    Arc::new(PrecomputeRefresher::new(global.to_path_buf(), user_home, setting, seat_names, seat_record, post).with_shared_homes(shared_homes).with_arm(arm).with_helpers(helpers).with_resolve_seat(resolve_seat))
}

/// Whom a refused latch relaunch pages: the seat `bones.latch.page_seat` names, else the keeper's escalation lead.
fn latch_page_to(named: Option<String>, lead: impl FnOnce() -> Result<Option<String>, String>) -> Result<String, String> {
    let set = |s: &String| !s.trim().is_empty();
    match named.filter(set) {
        Some(to) => Ok(to),
        None => lead()?.filter(set).ok_or_else(|| "no page seat is named and the keeper names no escalation lead".to_string()),
    }
}

pub fn latch_with_homes(
    bones: &fleetd_bones::Bones,
    global: &Path,
    seats: Arc<fleetd_seats::SeatsDuty>,
    setting: &crate::residentpasses::Setting,
    tell: fleetd_bones::bnw::Tell,
    shared_homes: SharedHomes,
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
    type Memo = Option<(Instant, Arc<Records>)>;
    let memo: Arc<Mutex<Memo>> = Arc::new(Mutex::new(None));
    let read = Arc::new(move || -> Result<Arc<Records>, String> {
        let mut held = memo.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, records)) = held.as_ref().filter(|(at, _)| at.elapsed() < REGISTER_MEMO) {
            return Ok(Arc::clone(records));
        }
        let records = Arc::new(seats.records()?);
        *held = Some((Instant::now(), Arc::clone(&records)));
        Ok(records)
    });
    let detector_names = Arc::clone(&read);
    let detector_names: SeatNamesFn = Arc::new(move || Ok(detector_names()?.keys().cloned().collect()));
    let detector_records = Arc::clone(&read);
    let detector_record: SeatRecordFn = Arc::new(move |seat: &str| detector_records().ok()?.get(seat).cloned());
    let detector = fleetd_bones::precompute::Detector::new(
        detector_setting,
        detector_names,
        detector_record,
        PathBuf::from("/proc"),
    );
    let detector = Arc::new(
        detector
            .with_checkpoints(global.join(".state"))
            .with_shared_homes(shared_homes),
    );

    // latch::mount seams. `detect` is the detector's own verdict read.
    let detect: fleetd_bones::latch::Detect = {
        let detector = Arc::clone(&detector);
        Arc::new(move || detector.detect_seam())
    };
    let seat_record: fleetd_bones::latch::SeatRecord = {
        // Read from the register each time, never the memo: the remedy's last look before it restarts a seat is this one,
        // and a seat that came up again inside the memo's life would still show the process it left.
        let register = Arc::clone(&seats_for_turn);
        let global = global.to_path_buf();
        Arc::new(move |seat: &str| {
            let rec = register.records().ok().and_then(|mut all| all.remove(seat)).unwrap_or_default();
            let text = |k: &str| rec.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
            let session = text("session");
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
    let read_turn = latch_reader(
        move |session| read().ok()?.iter()
            .find(|(_, rec)| rec.get("session").and_then(Value::as_str) == Some(session))
            .map(|(seat, _)| seat.clone()),
        move || fleetd_seats::atrest::latch_turns(Arc::clone(&seats_for_turn)),
    );
    let confirm: fleetd_bones::latch::Confirm = {
        // The register itself, never the memo, as `seat_record` above reads it.
        let (detector, register) = (Arc::clone(&detector), Arc::clone(&door));
        let record: SeatRecordFn = Arc::new(move |seat: &str| register.records().ok().and_then(|mut all| all.remove(seat)));
        Arc::new(move |seat: &str, pid: u32| detector.confirm(seat, pid, Arc::clone(&record)))
    };
    // The same door Seams.relaunch uses (lib.rs seat_bodies): no flags, so the verb runs at the end of the turn.
    let latch_helpers = door
        .helper_census()
        .cloned()
        .unwrap_or_else(|| fleetd_planner::census::helper_census(global));
    let relaunch: fleetd_bones::latch::Relaunch = Arc::new(move |seat: &str| {
        let (rc, mut said) = door.relaunch_by_kernel(seat, &[]);
        // The refusal goes into a page: with helpers running (or unknown) its reader must not run the verb again by hand.
        let helpers = if rc == Some(0) { Some(0) } else { helpers_of(&door, &latch_helpers, seat) };
        if helpers != Some(0) {
            said = format!("{said}. Do not force it: {}; look at `fleet seat state {seat}`", fleetd_bones::seat_passes::keep_up(helpers));
        }
        (rc, Some(said))
    });
    let lead = crate::escalation_lead(global);
    let page_setting = setting.clone();
    let page: fleetd_bones::latch::PageSeat = Arc::new(move |body: &str, key: &str| {
        let to = latch_page_to(page_setting.text("bones.latch.page_seat"), || lead())?;
        tell(&to, body, key)?;
        Ok(to)
    });

    /// Seconds between latch-source polls.
    const LATCH_EVERY_S: u64 = 60;
    /// Consecutive compaction outcomes window for native harnesses before flagging latched.
    const LATCH_OUTCOME_WINDOW: f64 = 6.0;
    let every = std::time::Duration::from_secs(LATCH_EVERY_S);
    let limit = fleetd_bones::latch::Limit {
        file: global.join(".state").join("latch-relaunch.json"),
        again_s: Arc::new(|| 86_400.0),
        outcome_window: Arc::new(|| LATCH_OUTCOME_WINDOW),
    };
    fleetd_bones::latch::mount(bones, every, detect, seat_record, read_turn, confirm, relaunch, limit, page)
}

/// Count running helpers of `seat` through `census.rs` (`HelperCensus::seat_helpers`); `None` is UNKNOWN, never 0.
pub fn helpers_of(
    seats: &fleetd_seats::SeatsDuty,
    census: &fleetd_seats::atrest::HelperCensus,
    seat: &str,
) -> Option<usize> {
    let record = seats.records().ok()?.remove(seat)?;
    let pids = if fleetd_seats::duty::claude_harness(&record) {
        Vec::new()
    } else {
        seats.live_seat_pids(&record, seat)
    };
    (census.seat_helpers)(&record, &pids, seats.proc_dir()).ok()
}

/// The source asks for one reader per poll. Resolve each session as before; only the
/// process walk is shared, never the turn hooks or the remedy's independent last look.
fn latch_reader<T>(
    owner: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    turns: impl Fn() -> T + Send + Sync + 'static,
) -> fleetd_bones::latch::ReadTurn
where
    T: Fn(&str, f64) -> (Option<&'static str>, String) + 'static,
{
    let owner = Arc::new(owner);
    Arc::new(move || {
        let owner = Arc::clone(&owner);
        let turn = turns();
        Box::new(move |session, now| match owner(session) {
            Some(seat) => {
                let (state, why) = turn(&seat, now);
                (state.map(str::to_owned), (!why.is_empty()).then_some(why))
            }
            None => (None, Some(format!("no seat owns the session {session}"))),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::duty::register;
    use crate::routes::Table;
    use fleetd_infra::duty::Roster;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn latch_source_drops_the_turn_reader_between_polls() {
        use fleetd_bones::{latch, loops::SeatRegister, Bones};
        let root = tmp("latch-polls");
        let bones = Bones::start_in(&root, &|k: &str| (k == "HOME").then(|| root.display().to_string())).unwrap();
        let (tx, rx) = mpsc::channel();
        let generation = AtomicUsize::new(0);
        let reader = latch_reader(|session| session.strip_prefix("session-").map(str::to_owned), move || {
            let pass = generation.fetch_add(1, Ordering::SeqCst);
            let tx = tx.clone();
            move |seat: &str, _: f64| {
                let _ = tx.send((seat.to_owned(), pass));
                (Some("BUSY"), String::new())
            }
        });
        let limit = latch::Limit { file: root.join("limit"), again_s: Arc::new(|| 86400.0), outcome_window: Arc::new(|| 6.0) };
        latch::mount(&bones, Duration::from_secs(1),
            Arc::new(|| Ok(BTreeMap::from([("a".into(), 1), ("b".into(), 2)]))),
            Arc::new(|seat| SeatRegister { session: Some(format!("session-{seat}")), ..Default::default() }),
            reader, Arc::new(|_, _| panic!()), Arc::new(|_| panic!()), limit, Arc::new(|_, _| panic!())).unwrap();
        for (seat, pass) in [("a", 0), ("b", 0), ("a", 1), ("b", 1)] {
            assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), (seat.to_owned(), pass));
        }
    }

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
            Arc::new(|| Ok(Vec::new())),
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
