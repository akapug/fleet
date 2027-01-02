//! A wall belongs to an ACCOUNT, and a served turn is the proof that it is gone. Each tooth drives the door's own pass,
//! `SeatsDuty::wall_door_turn`, over a seat on the switched home, with a transcript, a process and a home link of its own.
use super::*;
use crate::census::{Census, Kind, Row};
use crate::wake::{read, rest, Reader};
use crate::walldoor::{self, Door, Seams};
use std::cell::RefCell;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

const SEAT: &str = "land-expert";
const OLD: &str = "old@example.com";
const NEW: &str = "new@example.com";
const PAGE: &str = "You've hit your weekly limit \u{b7} resets Dec 28, 8pm (America/Los_Angeles)";
const BTIME: f64 = 1_797_000_000.0;

fn at(stamp: &str) -> f64 { crate::health::rfc3339(stamp).unwrap() }
fn t(clock: &str) -> f64 { at(&format!("2026-12-23T{clock}Z")) }
fn stated() -> f64 { at("2026-12-29T04:01:00Z") }

struct Typed(RefCell<Vec<String>>, RefCell<BTreeMap<String, Value>>);
impl crate::walldoor::Waker for Typed {
    fn resume(&self, _: &str, line: &str, key: &str) -> Result<Option<(String, String)>, String> {
        self.0.borrow_mut().push(line.to_owned());
        self.1.borrow_mut().insert(key.to_owned(), json!(true));
        Ok(Some(("sent".into(), "the fixture's pane".into())))
    }
    fn typed_rows(&self, _: &str) -> BTreeMap<String, Value> { self.1.borrow().clone() }
}

struct Estate {
    root: PathBuf,
    global: PathBuf,
    duty: SeatsDuty,
    door: Door,
    page: RefCell<Option<f64>>,
    pane: Typed,
    posts: Arc<Mutex<Vec<String>>>,
    told: RefCell<Vec<String>>,
}

impl Drop for Estate {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
}

fn process(start: f64) -> Row {
    let ticks = fleetd_infra::proc::clock_ticks().unwrap() as f64;
    Row {
        pid: 4242, ppid: 1, starttime: ((start - BTIME) * ticks) as u64, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
        seat: Some(SEAT.into()), home: None, attribution: "env", session: Some("s-1".into()), session_via: Some("harness"),
        family_env: None, session_shared: false, harness_pid: None, cwd: None, pane: None, leader: None, parent_pid: None, headless: false, child: false,
    }
}

impl Estate {
    fn new(start: f64, pinned: bool) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!("fleetd-wall-account-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state = global.join("front");
        for dir in [state.join("seats"), root.join("proc"), root.join("projects/-w"), global.join(".state")] { fs::create_dir_all(dir).unwrap(); }
        fs::write(root.join("proc/stat"), format!("cpu 0\nbtime {}\n", BTIME as u64)).unwrap();
        fs::write(global.join("settings.json"), "{}").unwrap();
        for account in [OLD, NEW] {
            let profile = root.join(account);
            fs::create_dir_all(&profile).unwrap();
            fs::write(profile.join(".claude.json"), json!({"oauthAccount": {"emailAddress": account}}).to_string()).unwrap();
            std::os::unix::fs::symlink(root.join("projects"), profile.join("projects")).unwrap();
        }
        let duty = SeatsDuty::new(&global, &state, None).with_runtime(root.join("proc"), Arc::new(move |_| {
            let mut census = Census::default();
            census.rows.push(process(start));
            census.by_seat.insert(SEAT.into(), vec![4242]);
            census
        }), Arc::new(|| Ok(vec![])));
        let home = if pinned { root.join(OLD) } else { root.join("fleet-claude-home") };
        let mut rec = json!({"v": 2, "seat": SEAT, "worktree": "/w", "harness": crate::recipe::CLAUDE_NATIVE, "session": "s-1", "config_home": home.display().to_string()})
            .as_object().unwrap().clone();
        record::put_map(&duty.register(), SEAT, &mut rec).unwrap();
        let posts = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&posts);
        let rows: crate::healthtick::RowsFn = Arc::new(|| {
            let row = json!({"status": "open", "owner": SEAT, "project": "alpha", "priority": "P1"});
            Ok(Arc::new([("task/1".to_owned(), Arc::new(row.as_object().unwrap().clone()))].into_iter().collect()))
        });
        let door = Door::new(&global).with_rows(rows, Arc::new(move |_: &str, text: &str, _: &str| { sink.lock().unwrap().push(text.to_owned()); Ok(()) }));
        let e = Estate { root, global, duty, door, page: RefCell::new(None), pane: Typed(RefCell::default(), RefCell::default()), posts, told: RefCell::default() };
        e.home_on(OLD, at("2026-12-20T00:00:00Z"));
        e
    }

    /// The host points the fleet home at `account` at `when`, as autoswitch's retarget does: a new link.
    fn home_on(&self, account: &str, when: f64) {
        let link = self.root.join("fleet-claude-home");
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(self.root.join(account), &link).unwrap();
        assert!(std::process::Command::new("touch").args(["-h", "-d", &format!("@{when}")]).arg(&link).status().unwrap().success());
    }

    fn row(&self, row: Value) {
        use std::io::Write;
        let mut file = fs::OpenOptions::new().create(true).append(true).open(self.root.join("projects/-w/s-1.jsonl")).unwrap();
        writeln!(file, "{row}").unwrap();
    }
    fn refused(&self, when: f64) {
        self.row(json!({"type": "assistant", "isSidechain": false, "timestamp": rest::epoch_ts(when), "isApiErrorMessage": true, "error": "rate_limit", "message": {"model": "<synthetic>"}}));
        *self.page.borrow_mut() = Some(when);
    }
    fn served(&self, when: f64) {
        self.row(json!({"type": "assistant", "isSidechain": false, "timestamp": rest::epoch_ts(when), "requestId": "r", "message": {"model": "claude-opus-5-5", "stop_reason": "tool_use"}}));
    }

    fn look(&self, now: f64) -> Vec<String> {
        let (lanes, tickets) = (|_: &str| (Vec::new(), None), |_: &str| (Some(Vec::new()), None));
        let tell = |_: &str, text: &str, _: &str| self.told.borrow_mut().push(text.to_owned());
        let seams = Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: None, waker: Some(&self.pane), quiet: None, tell: &tell, hands: None, page: None };
        let ending = |_: &Map<String, Value>| self.page.borrow().map(|at| json!({"uuid": format!("p-{at}"), "at": at, "error": "rate_limit", "text": PAGE}));
        self.duty.wall_door_turn(&self.door, &seams, &ending, &|_, _, _| Err("no meter is bound here".into()), now)
    }
    fn rest(&self) -> Option<rest::RestRecord> {
        match read::rest_record(&self.global, SEAT) { Reader::Read(r) => Some(r), Reader::Absent => None, Reader::Unknown(why) => panic!("{why}") }
    }
    fn resting(&self, now: f64) -> bool { self.rest().is_some_and(|r| !rest::over(&r, now)) }
    fn entry(&self) -> Value { self.door.held().unwrap().get(SEAT).cloned().unwrap_or(Value::Null) }
    fn lines(&self) -> Vec<String> { self.pane.0.borrow().clone() }
    fn posted(&self) -> usize { self.posts.lock().unwrap().len() }
}

fn yesterday() -> f64 { at("2026-12-22T09:00:00Z") }

/// The replay: refused on the old account, the home moved before the door looked. No rest, no lane or row given away, and
/// the seat's own next turn is all the proof there is: nothing is typed into it.
#[test]
fn a_refusal_from_before_the_home_moved_writes_no_rest() {
    let e = Estate::new(yesterday(), false);
    e.refused(t("00:44:44"));
    e.home_on(NEW, t("00:45:26"));
    let lines = e.look(t("00:45:51"));
    assert!(!e.resting(t("00:45:51")), "a wall of the account the home left rests nobody: {lines:?} {:?}", e.rest());
    e.served(t("00:46:22"));
    for now in ["00:46:51", "00:47:45", "00:55:00"] {
        let lines = e.look(t(now));
        assert!(!e.resting(t(now)) && e.posted() == 0, "{now}: {lines:?} {:?}", e.rest());
    }
    assert!(e.lines().is_empty(), "a seat that answered is typed nothing: {:?}", e.lines());
}

/// The same with no turn of its own: one line, once, and it never says the seat is walled.
#[test]
fn a_seat_idle_after_the_move_is_typed_one_line_and_never_told_it_is_walled() {
    let e = Estate::new(yesterday(), false);
    e.refused(t("00:44:44"));
    e.home_on(NEW, t("00:45:26"));
    for now in ["00:45:51", "00:46:51", "00:47:51"] { e.look(t(now)); }
    let lines = e.lines();
    assert_eq!(lines.len(), 1, "{lines:?} {}", e.entry());
    assert!(!lines[0].contains("alled until") && !e.resting(t("00:47:51")), "{lines:?}");
}

/// The link says where the NEXT login comes from. A process that started before the move may still hold the old login, so
/// the rest neither ends by guess nor goes unquestioned: one line asks, and only a served turn ends it.
#[test]
fn a_home_that_moved_under_a_process_that_may_hold_the_old_login_lifts_nothing() {
    let e = Estate::new(yesterday(), false);
    e.refused(t("00:44:44"));
    e.look(t("00:44:51"));
    assert!(e.resting(t("00:44:51")), "it is walled");
    e.home_on(NEW, t("00:45:26"));
    for now in ["00:45:51", "00:46:51", "00:47:51"] {
        let lines = e.look(t(now));
        assert!(e.resting(t(now)), "{now}: which login its process holds is UNKNOWN: {lines:?} {:?}", e.rest());
    }
    assert_eq!(e.lines().len(), 1, "one line asks: {:?}", e.lines());
    // The process is still on the old login: that turn is refused too. Still no lift.
    e.refused(t("00:48:00"));
    e.look(t("00:48:51"));
    assert!(e.resting(t("00:48:51")), "{:?}", e.rest());
    e.served(t("00:49:00"));
    let lines = e.look(t("00:49:51"));
    assert!(!e.resting(t("00:49:51")), "a served turn ends it: {lines:?} {:?}", e.rest());
}

/// A second move inside minutes is another login to prove: it is asked again.
// danger: reached-people: the second account is never asked for, and its seat rests to the first wall's date.
#[test]
fn a_home_that_moves_again_is_asked_again() {
    let e = Estate::new(yesterday(), false);
    e.refused(t("00:44:44"));
    e.look(t("00:44:51"));
    for (moved, lines) in [("00:45:26", 1), ("00:48:26", 2)] {
        e.home_on(NEW, t(moved));
        e.look(t(moved) + 25.0);
        e.look(t(moved) + 85.0);
        assert_eq!(e.lines().len(), lines, "{moved}: {} {:?}", e.entry(), e.lines());
    }
}

#[test]
fn a_process_that_started_after_the_move_is_on_the_new_account_so_its_rest_ends() {
    let e = Estate::new(t("00:45:40"), false);
    e.refused(t("00:44:44"));
    e.look(t("00:44:51"));
    e.home_on(NEW, t("00:45:26"));
    let lines = e.look(t("00:45:51"));
    assert!(!e.resting(t("00:45:51")), "{lines:?} {:?}", e.rest());
}

/// Served means a model answered. An API error, Claude Code's own synthetic row and a tool result are no proof.
#[test]
fn only_a_served_turn_ends_a_wall_rest_and_the_wall_stays_recorded_on_its_account() {
    let e = Estate::new(yesterday(), false);
    e.refused(t("00:44:44"));
    e.look(t("00:44:51"));
    e.row(json!({"type": "assistant", "isSidechain": false, "timestamp": "2026-12-23T00:45:12.897Z", "isApiErrorMessage": false, "isVirtual": true, "message": {"model": "<synthetic>", "stop_reason": "tool_use"}}));
    e.row(json!({"type": "user", "isSidechain": false, "timestamp": "2026-12-23T00:45:13Z", "message": {"content": [{"type": "tool_result", "content": "ok"}]}}));
    let lines = e.look(t("00:45:51"));
    assert!(e.resting(t("00:45:51")), "no model answered: {lines:?}");
    e.served(t("00:46:22"));
    let lines = e.look(t("00:46:51"));
    let ended = e.rest().and_then(|r| r.ended).unwrap_or_else(|| panic!("the served turn ends it: {lines:?}"));
    assert_eq!(ended.by, walldoor::BY);
    assert!(e.lines().is_empty() && e.entry()["released"].is_number(), "{} {:?}", e.entry(), e.lines());
    assert_eq!((e.entry()["account"].clone(), e.entry()["until"].clone()), (json!(OLD), json!(stated())), "the account's wall keeps its own date");
}

/// Served and then refused again on the same weekly page, both between two looks: the turn ends the first refusal's rest,
/// never the wall of the refusal that came after it.
#[test]
fn a_turn_older_than_the_newest_refusal_ends_no_live_wall() {
    let e = Estate::new(yesterday(), true);
    e.refused(t("00:44:44"));
    e.look(t("00:44:51"));
    e.served(t("00:45:10"));
    e.refused(t("00:45:30"));
    for now in ["00:45:51", "00:46:51"] {
        let lines = e.look(t(now));
        assert!(e.resting(t(now)), "{now}: the newest word is a refusal: {lines:?} {}", e.entry());
    }
    e.served(t("00:47:10"));
    let lines = e.look(t("00:47:51"));
    assert!(!e.resting(t("00:47:51")), "a turn after it ends it: {lines:?} {}", e.entry());
    // An entry that kept only that it was served, not when: a refusal after its release is a new wall too.
    let mut entry = e.entry();
    entry["served"] = json!(true);
    fs::write(e.global.join(".state/wall-door.json"), json!({ SEAT: entry }).to_string()).unwrap();
    e.refused(t("00:48:00"));
    let lines = e.look(t("00:48:51"));
    assert!(e.resting(t("00:48:51")), "{lines:?} {}", e.entry());
}

/// Its work is offered to others only after the wall has held for a while with no served turn.
#[test]
fn a_walled_seats_work_is_offered_only_after_the_wall_has_held() {
    let e = Estate::new(yesterday(), false);
    e.refused(t("00:44:44"));
    for now in ["00:44:51", "00:45:51", "00:48:51"] { e.look(t(now)); assert_eq!(e.posted(), 0, "{now}"); }
    for now in ["00:49:52", "00:50:52", "00:55:00"] { e.look(t(now)); }
    assert_eq!(e.posted(), 1, "offered once: {}", e.entry());
}

#[test]
fn a_rest_a_lead_wrote_for_another_reason_and_a_pinned_seats_date_stand() {
    let e = Estate::new(yesterday(), false);
    let held = rest::mark(&e.global, SEAT, "hold for the review", "a-lead", "owner", Some(stated()), t("00:40:00")).unwrap();
    e.served(t("00:46:22"));
    e.look(t("00:46:51"));
    assert_eq!(e.rest(), Some(held));
    let pinned = Estate::new(yesterday(), true);
    pinned.refused(t("00:44:44"));
    pinned.look(t("00:44:51"));
    pinned.home_on(NEW, t("00:45:26"));
    pinned.look(t("00:45:51"));
    assert_eq!(pinned.rest().and_then(|r| r.until), Some(stated()), "a seat on a home of its own goes by its own account");
    assert!(pinned.resting(t("00:45:51")));
}

/// A seat on the switched home rests by its pool, never by the refused account's own date: until the soonest account works
/// again when all are at their limit, and only to the next look while the pool has room or does not read.
#[test]
fn a_pool_seat_rests_until_the_soonest_account_and_never_by_a_pool_that_did_not_read() {
    use walldoor::PoolLook;
    let soonest = t("04:00:00");
    for (look, until) in [
        (Some(Ok(PoolLook::Walled(soonest))), soonest + 60.0),
        (Some(Ok(PoolLook::Walled(f64::INFINITY))), stated()),
        (Some(Ok(PoolLook::Room("other".into()))), t("00:49:51")),
        (Some(Err("the pace record is stale".into())), t("00:49:51")),
        (None, t("00:49:51")),
    ] {
        let mut e = Estate::new(yesterday(), false);
        if let Some(look) = look.clone() { e.door = e.door.clone().with_pool(Arc::new(move |_, _, _| look.clone())); }
        e.refused(t("00:44:44"));
        e.look(t("00:44:51"));
        assert_eq!(e.rest().and_then(|r| r.until), Some(until), "{look:?}");
        // Looked at again before it lapses, the rest is carried with no gap and no line typed.
        for now in ["00:45:51", "00:48:51", "00:49:49", "00:53:40"] {
            e.look(t(now));
            assert!(e.resting(t(now)) && e.lines().is_empty(), "{look:?} {now}: {:?} {:?}", e.rest(), e.lines());
        }
    }
}

/// A real pool reset measures the work to offer. A poll, even one as far off as a real reset, does not.
#[test]
fn pool_cover_uses_the_actual_reset_but_not_the_next_look() {
    use walldoor::{PoolLook, Wall};
    let now = t("00:45:00");
    let lanes = |_: &str| (vec![json!({"branch":"lane/asked"}), json!({"branch":"lane/quiet"})], None);
    let seams = Seams { lanes: &lanes, tickets: &|_| (Some(Vec::new()), None), stop: None, resume: None,
        waker: None, quiet: None, tell: &|_, _, _| {}, hands: None, page: None };
    let walled = |minutes: f64| Ok(PoolLook::Walled(now + minutes * 60.0));
    let unknown = Err("stale pool".to_owned());
    for (first, later, effective_minutes, moved) in [
        (walled(19.0), None, 20, 0),
        (walled(44.0), None, 45, 1),
        (unknown.clone(), Some(walled(19.0)), 20, 0),
        (walled(4.0), Some(unknown), 9, 2),
    ] {
        for delay in [0, 300] {
            if delay == 0 && later.is_some() { continue; }
            let e = Estate::new(yesterday(), false);
            let rows: crate::healthtick::RowsFn = Arc::new(|| {
                let rows = [
                    ("task/1", json!({"status":"open", "owner":SEAT, "project":"alpha"})),
                    ("task/2", json!({"status":"open", "owner":SEAT, "project":"alpha"})),
                    ("task/3", json!({"status":"open", "owner":"next", "after":["task/1"], "waits_for":"the asked lane"})),
                ];
                Ok(Arc::new(rows.into_iter().map(|(id, row)| (id.into(), Arc::new(row.as_object().unwrap().clone()))).collect()))
            });
            let sink = Arc::clone(&e.posts);
            let (initial, next) = (first.clone(), later.clone());
            let door = e.door.clone().with_cover_after(f64::from(delay)).with_rows(rows, Arc::new(move |_, text, _| { sink.lock().unwrap().push(text.into()); Ok(()) }))
                .with_pool(Arc::new(move |_, _, at| if at == now { initial.clone() } else { next.clone().unwrap() }));
            let home = e.root.join("fleet-claude-home");
            let wall = Wall { since: now, until: now + 90.0 * 60.0, reading: PAGE, login: Some((home.to_str().unwrap(), OLD)),
                meter: &|| panic!("pool seat"), refused_at: None };
            let said = door.enter(&seams, SEAT, &wall, now);
            if delay > 0 {
                if later.is_some() { door.tick(&seams, now + 240.0); }
                assert_eq!(e.posted(), 0);
                door.tick(&seams, now + 301.0);
            }
            let entry = door.held().unwrap()[SEAT].clone();
            assert_eq!(e.rest().and_then(|r| r.until), Some(now + f64::from(effective_minutes) * 60.0), "{said}");
            assert_eq!(entry["cover_at"], Value::Null, "{entry}");
            assert_eq!((e.posted(), entry["rerouted"].as_array().unwrap().len()), (moved, moved), "{first:?} -> {later:?}, delay {delay}: {entry}");
            if moved == 1 { assert!(e.posts.lock().unwrap()[0].contains("task/1 ")); }
        }
    }
}

/// Refused again after the home moved, by a process that may still hold the old login: the account the home names reads
/// room, so the rest is short and one line asks. It never becomes the date of an account the seat may not be on.
#[test]
fn a_refusal_after_the_move_on_an_unknown_login_is_asked_not_dated() {
    let mut e = Estate::new(yesterday(), false);
    e.door = e.door.clone().with_pool(Arc::new(|account, _, _| { assert_eq!(account, NEW); Ok(walldoor::PoolLook::Active("new".into())) }));
    e.home_on(NEW, t("00:44:26"));
    e.refused(t("00:44:44"));
    e.look(t("00:44:51"));
    assert_eq!(e.rest().and_then(|r| r.until), Some(t("00:49:51")));
    for now in ["00:48:51", "00:49:49", "00:52:51", "00:53:40"] { e.look(t(now)); }
    assert_eq!(e.lines().len(), 1, "one line asks: {:?}", e.lines());
    assert!(e.resting(t("00:53:40")) && !e.lines()[0].contains("alled until"), "{:?}", e.lines());
}

/// Rollback: `seats.wall_move_all_min_s=0` moves every unfinished lane and row even on a 45-minute wall
/// (below the 3600 s default where only waited-on work moves).
#[test]
fn wall_move_all_min_s_zero_moves_all_unfinished_work_on_short_wall() {
    use walldoor::{PoolLook, Wall, MOVE_ALL_KEY};
    let now = t("00:45:00");
    let lanes = |_: &str| (vec![json!({"branch":"lane/asked"}), json!({"branch":"lane/quiet"})], None);
    let seams = Seams { lanes: &lanes, tickets: &|_| (Some(Vec::new()), None), stop: None, resume: None,
        waker: None, quiet: None, tell: &|_, _, _| {}, hands: None, page: None };
    let e = Estate::new(yesterday(), false);
    fs::write(e.global.join("settings.json"), json!({(MOVE_ALL_KEY): 0}).to_string()).unwrap();
    let rows: crate::healthtick::RowsFn = Arc::new(|| {
        let rows = [
            ("task/1", json!({"status":"open", "owner":SEAT, "project":"alpha"})),
            ("task/2", json!({"status":"open", "owner":SEAT, "project":"alpha"})),
            ("task/3", json!({"status":"open", "owner":"next", "after":["task/1"], "waits_for":"the asked lane"})),
        ];
        Ok(Arc::new(rows.into_iter().map(|(id, row)| (id.into(), Arc::new(row.as_object().unwrap().clone()))).collect()))
    });
    let sink = Arc::clone(&e.posts);
    let door = e.door.clone()
        .with_cover_after(0.0)
        .with_rows(rows, Arc::new(move |_, text, _| { sink.lock().unwrap().push(text.into()); Ok(()) }))
        .with_pool(Arc::new(move |_, _, _| Ok(PoolLook::Walled(now + 44.0 * 60.0))));
    let home = e.root.join("fleet-claude-home");
    let wall = Wall { since: now, until: now + 90.0 * 60.0, reading: PAGE, login: Some((home.to_str().unwrap(), OLD)),
        meter: &|| panic!("pool seat"), refused_at: None };
    let said = door.enter(&seams, SEAT, &wall, now);
    let entry = door.held().unwrap()[SEAT].clone();
    assert_eq!((e.posted(), entry["rerouted"].as_array().unwrap().len()), (2, 2), "move_all_min_s=0 must move all work: {said} {entry}");
}
