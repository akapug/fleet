use super::*;
use crate::host::{Draft, DraftState, HostError, Pane, PaneHost, Start};
use crate::lifecycle::{episode_id, PARK_FIELD};
use crate::wake::rebind::PaneInfo;
use crate::wallturn::Waker;
use std::cell::RefCell;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const SEAT: &str = "opencode-free";
const SESSION: &str = "ses_0123456789abcdef0123456789abcdef";
const PROMPT: &str = "Back after a restart of your process. Run the boot brief, then read your room.";

/// The pane of a free seat at its limit; its reset is a clock time with no date, as the CLI draws it.
fn walled_pane(reset: f64) -> String {
    let hm = crate::health::clock_hm(reset);
    let (h, m) = hm.trim_end_matches('Z').split_once(':').unwrap();
    let h: u32 = h.parse().unwrap();
    let (half, h12) = (if h < 12 { "AM" } else { "PM" }, if h.is_multiple_of(12) { 12 } else { h % 12 });
    format!("     You've used today's free messages. They\n     reset at {h12}:{m} {half}.\n     Build \u{b7} Example Model Free \u{b7} 324ms\n")
}

fn wall_clock() -> f64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() }
fn minute(at: f64) -> f64 { (at / 60.0).floor() * 60.0 }

/// The pane host: its box holds `draft`, and every send is kept with whether it pressed Enter.
struct BoxHost { draft: String, sends: RefCell<Vec<(String, bool)>> }
impl BoxHost { fn with(draft: &str) -> Self { BoxHost { draft: draft.to_owned(), sends: RefCell::default() } } }
impl PaneHost for BoxHost {
    fn name(&self) -> &str { "headless" }
    fn present(&self) -> bool { true }
    fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(vec![]) }
    fn start(&self, _: &Start) -> Result<String, HostError> { panic!("a live walled seat is typed its turn, never relaunched") }
    fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok("     Build \u{b7} Example Model Free\n".into()) }
    fn stop(&self, _: &str) -> Result<(), HostError> { panic!("no stop") }
    fn draft(&self, _: &str) -> Option<Draft> { Some(Ok((self.draft.clone(), DraftState::String))) }
    fn send(&self, _: &str, text: &str, enter: bool) -> Result<(), HostError> {
        self.sends.borrow_mut().push((text.to_owned(), enter));
        Ok(())
    }
}

struct World { root: PathBuf, duty: SeatsDuty, store: rusqlite::Connection, log: PathBuf }
impl World {
    fn new(reset: f64) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!("fleetd-opencode-wall-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let (state, chat) = (global.join("front"), global.join("chat"));
        let stat = fs::read_to_string("/proc/self/stat").unwrap();
        let start: u64 = stat[stat.rfind(')').unwrap() + 2..].split_whitespace().nth(19).unwrap().parse().unwrap();
        let pid = i64::from(std::process::id());
        let data = global.join("seats").join(SEAT).join("opencode/data/opencode");
        let hooks = global.join(".state/reflex-state").join(SESSION);
        for dir in [state.join("panes"), chat.clone(), data.clone(), hooks.clone(), root.join(format!("proc/{pid}")), root.join("tree")] {
            fs::create_dir_all(dir).unwrap();
        }
        // The only hook this CLI writes: a session start, and no turn.
        fs::write(hooks.join("counters.json"), json!({"session-started-at": 1_797_469_612.2, "session-start-source": "compact"}).to_string()).unwrap();
        fs::write(global.join("settings.json"), json!({
            "seats.wall_park_enabled": true, "seats.integrator_seat": "operator", "seats.pane_host": "headless", "seats.pane_tail_lines": 40,
            "seats.vendor_reset_zone": ["opencode=UTC"], "seats.pane_list_max_age_s": 0,
        }).to_string()).unwrap();
        let log = state.join("panes/pane_1.log");
        fs::write(&log, walled_pane(reset)).unwrap();
        fs::write(state.join("panes/pane_1.json"), json!({"handle": "pane_1", "pid": pid, "start": start, "log": log}).to_string()).unwrap();
        fs::write(root.join(format!("proc/{pid}/stat")), format!("{pid} (opencode2) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0")).unwrap();
        let mut census = crate::census::Census::default();
        census.by_seat.insert(SEAT.into(), vec![pid as _]);
        census.rows.push(crate::census::Row {
            pid: pid as _, ppid: 1, starttime: start as _, comm: "opencode2".into(), kind: crate::census::Kind::Vendor, cli: "vendor",
            seat: Some(SEAT.into()), home: None, session: None, session_via: None, attribution: "env",
            family_env: None, session_shared: false, harness_pid: None, cwd: None, pane: Some("pane_1".into()), leader: None,
            parent_pid: None, headless: false, child: false,
        });
        let pane_row = PaneInfo { handle: "pane_1".into(), alive: true, leader: Some(100), title: None };
        let duty = SeatsDuty::new(&global, &state, Some(chat))
            .with_runtime(root.join("proc"), Arc::new(move |_| census.clone()), Arc::new(move || Ok(vec![pane_row.clone()])));
        let mut record = json!({"seat": SEAT, "harness": "vendor-cli", "cli": "opencode", "family": "deepseek", "model": "example-free",
            "session": SESSION, "worktree": root.join("tree"), "pane_host": "headless", "handle": "pane_1"});
        record::put_map(&duty.register(), SEAT, record.as_object_mut().unwrap()).unwrap();
        duty.bind_pane_door(crate::walldoor::Door::new(&global), global.join(".state/landfast")).unwrap();
        let store = rusqlite::Connection::open(data.join("opencode.db")).unwrap();
        store.execute_batch("create table session_message (id text primary key, session_id text, type text, seq integer, time_created integer, time_updated integer, data text)").unwrap();
        store.execute("create table session_v2 (id text primary key)", []).unwrap();
        store.execute("insert into session_v2 values (?)", [SESSION]).unwrap();
        World { root, duty, store, log }
    }
    /// The screen once the refused prompt, back in the box, has pushed the limit answer out of a short pane.
    fn scroll_away(&self) { fs::write(&self.log, "     model \u{2192} /models\n     Build \u{b7} Example Model Free \u{b7} 324ms\n").unwrap(); }
    fn state(&self) -> (crate::state::Verdict, crate::state::Facts) {
        self.duty.verdict_with(SEAT, &self.duty.walk_census(), &self.duty.proc_root).unwrap()
    }
    fn row(&self, kind: &str, at: f64, data: Value) {
        let seq: i64 = self.store.query_row("select count(*) from session_message", [], |r| r.get(0)).unwrap();
        self.store.execute("insert into session_message values (?, ?, ?, ?, ?, ?, ?)",
            rusqlite::params![format!("msg_{seq}"), SESSION, kind, seq, (at * 1000.0) as i64, (at * 1000.0) as i64, data.to_string()]).unwrap();
    }
    /// One prompt the provider refused at `at` for its free limit, as the CLI stores it.
    fn refused(&self, at: f64, text: &str, reset: f64) {
        let error = json!({"type": "provider.free-limit", "message": "Free usage limit reached.", "status": 429, "retryAfterMs": ((reset - at - 0.2) * 1000.0) as i64});
        self.row("user", at, json!({"time": {"created": (at * 1000.0) as i64}, "text": text, "files": [], "agents": []}));
        self.row("assistant", at, json!({"content": [], "finish": "error", "error": error}));
        self.row("idle", at + 0.2, json!({"outcome": "failed", "error": error}));
    }
    fn redraw(&self, reset: f64) { fs::write(&self.log, walled_pane(reset)).unwrap(); }
    fn park(&self) -> Value { self.duty.register().get_map(SEAT).unwrap().unwrap().get(PARK_FIELD).cloned().unwrap_or(Value::Null) }
    fn pass(&self, now: f64) -> Vec<String> {
        let free = || Some(false);
        self.duty.wall_turns(now, None, Some(&free))
    }
    fn wake(&self, host: &BoxHost, now: f64) -> Option<String> {
        let register = self.duty.register();
        let settings = DutyRecipeSettings { global: &self.duty.global_dir };
        let waker = DutyWaker { duty: &self.duty, register: &register, host_name: "headless", host, settings: &settings, now, waking: None, asking: None };
        let free = || Some(false);
        let seams = ParkSeams::new(&self.duty, &register, Some(&free), Some(waker), None, now);
        self.duty.wall_park_due(&seams, SEAT, &register.get_map(SEAT).unwrap().unwrap(), now)
    }
}
impl Drop for World {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
}

/// The clock it draws is cut to the minute: the wait its own store keeps is to the second, and the seat is due
/// then.
#[test]
fn a_free_opencode_wall_wakes_once_after_its_reset_and_a_new_wall_waits_for_its_own() {
    let now = wall_clock();
    let parked_to = |world: &World, reset: f64| world.park()["phase"] == json!("parked") && world.park()["reset_at"].as_f64().is_some_and(|at| (at - reset).abs() < 1.0);
    let reset = minute(now + 37.0 * 60.0) + 28.0;
    let world = World::new(reset);
    world.refused(now - 5.0, PROMPT, reset);
    let lines = world.pass(now);
    assert!(parked_to(&world, reset), "parked to the second its provider named, {reset}: {lines:?} {}", world.park());
    let host = BoxHost::with("");
    assert!(world.wake(&host, reset - 5.0).is_none() && host.sends.borrow().is_empty(), "nothing before the reset");
    let woke = world.wake(&host, reset + 40.0).expect("the reset wakes the park");
    assert!(woke.contains("-> woken (sent:"), "{woke}");
    assert_eq!(host.sends.borrow().len(), 1, "one line: {:?}", host.sends.borrow());
    assert!(host.sends.borrow()[0].0.starts_with("[fleet wall-wake] your wall reset at"), "{:?}", host.sends.borrow());

    let (again, next) = (reset + 41.0, minute(reset + 70.0 * 60.0) + 28.0);
    world.refused(again, &host.sends.borrow()[0].0.clone(), next);
    world.redraw(next);
    let lines = world.pass(reset + 60.0);
    assert!(parked_to(&world, next), "the new wall parks on its own date, {next}: {lines:?} {}", world.park());
    assert!(world.wake(&host, next - 5.0).is_none());
    assert_eq!(host.sends.borrow().len(), 1, "no poke before the new date");
    let woke = world.wake(&host, next + 40.0).expect("the new reset wakes it");
    assert!(woke.contains("-> woken (sent:"), "{woke}");
    assert_eq!(host.sends.borrow().len(), 2);
}

/// The refused prompt the CLI put back in its box was sent once already, so the wall's end is its Enter. Any other words in
/// the box are a person's: they hold, and nothing is pressed.
#[test]
fn a_refused_prompt_back_in_the_box_is_sent_again_and_other_words_hold() {
    for (draft, sent) in [(PROMPT, true), ("a person's half line", false)] {
        let now = wall_clock();
        let reset = minute(now + 37.0 * 60.0);
        let world = World::new(reset);
        world.refused(now - 5.0, PROMPT, reset);
        world.pass(now);
        let host = BoxHost::with(draft);
        let woke = world.wake(&host, reset + 40.0).expect("the park is due");
        let sends = host.sends.borrow().clone();
        if sent {
            assert!(woke.contains("-> woken (sent:"), "{woke}");
            assert_eq!(sends, [(String::new(), true)], "Enter alone, once: the words stand in the box");
        } else {
            assert!(woke.contains("holds a draft"), "{woke}");
            assert!(sends.is_empty(), "{sends:?}");
        }
    }
}

/// A seat started again in another pane while parked: its old park can never wake (its binding is gone) and held every
/// other line for good. The pass closes it, and the wall's owed turn goes in.
#[test]
fn a_park_of_before_a_relaunch_is_closed_and_the_owed_turn_is_typed() {
    let now = wall_clock();
    let reset = minute(now + 37.0 * 60.0);
    let world = World::new(reset);
    world.refused(now - 5.0, PROMPT, reset);
    world.pass(now);
    let register = world.duty.register();
    let mut record = register.get_map(SEAT).unwrap().unwrap();
    let park = record.get_mut(PARK_FIELD).unwrap();
    assert_eq!(park["phase"], json!("parked"), "the control: it is parked");
    park["binding"]["handle"] = json!("pane_0");
    park["id"] = json!(episode_id(&park["binding"], &park["process"], &park["reset_at"]).unwrap());
    record::put_map(&register, SEAT, &mut record).unwrap();

    let lines = world.pass(reset + 1.0);
    assert_eq!(world.park()["phase"], json!("cancelled"), "{lines:?} {}", world.park());
    let settings = DutyRecipeSettings { global: &world.duty.global_dir };
    let host = BoxHost::with("");
    // The wall has ended: the typers' hold reads the real clock against the end the store names, so its refusal is moved an hour back.
    world.store.execute("update session_message set time_created = time_created - 3600000", []).unwrap();
    let waker = DutyWaker { duty: &world.duty, register: &register, host_name: "headless", host: &host, settings: &settings, now: reset + 40.0, waking: None, asking: None };
    let (status, why) = waker.resume(SEAT, "[fleet wall-wake] go on", "wall-turn/opencode-free@1").unwrap().unwrap();
    assert_eq!(status, "sent", "{why}");
    assert_eq!(host.sends.borrow().len(), 1);
}

#[test]
fn a_wall_the_screen_no_longer_shows_is_read_from_the_seats_own_store() {
    let now = wall_clock();
    // Half a second in, so the store's whole milliseconds never read as the second before.
    let reset = minute(now + 37.0 * 60.0) + 28.5;
    let world = World::new(reset);
    world.scroll_away();
    let (free, facts) = world.state();
    assert_ne!(free.state, crate::state::CUT_OFF, "the control: nothing refused it yet: {:?}", facts.details);
    world.refused(now - 5.0, PROMPT, reset);
    let (walled, facts) = world.state();
    assert_eq!(walled.state, crate::state::CUT_OFF, "{walled:?} {:?}", facts.details);
    // scripts/reboot-acceptance excuses a walled seat by these words.
    assert!(walled.reason.contains(&format!("its own store says: refused until {}", crate::pytext::epoch_ts(reset))), "the wall is named with its date: {}", walled.reason);
    let register = world.duty.register();
    let holds = DutyHolds { duty: &world.duty, register: &register, waking: None, asking: None };
    let record = register.get_map(SEAT).unwrap().unwrap();
    assert!(holds.pane_wall_hold(SEAT, &record, now).is_some(), "no line is typed into it");
    assert!(holds.pane_wall_hold(SEAT, &record, reset + 1.0).is_none(), "past its end it holds nothing");
    let lines = world.pass(now);
    assert!(world.park()["phase"] == json!("parked") && world.park()["reset_at"].as_f64().is_some_and(|at| (at - reset).abs() < 1.0), "{lines:?} {}", world.park());
}

/// The clock on the screen has no day, so yesterday's wall reads as tonight's; the store's end has passed and frees the seat.
#[test]
fn a_wall_whose_end_has_passed_in_the_store_is_no_wall_whatever_the_old_screen_draws() {
    let now = wall_clock();
    let world = World::new(minute(now + 37.0 * 60.0));
    world.refused(now - 7200.0, PROMPT, now - 600.0);
    let (v, facts) = world.state();
    assert_ne!(v.state, crate::state::CUT_OFF, "{v:?} {:?}", facts.details);
    assert!(world.pass(now).iter().all(|l| !l.contains("wall")), "no wall is stated again");
    assert!(world.park().is_null(), "{}", world.park());
}

/// The CLI can close one refused turn twice, 11 ms apart: "failed", then "succeeded". No turn ran between them, so
/// the refusal is how it ended; a turn that did run after it ended well.
#[test]
fn a_refused_turn_closed_twice_ended_refused() {
    let now = wall_clock();
    let world = World::new(now + 3600.0);
    let store = world.duty.global_dir.join("seats").join(SEAT).join("opencode/data/opencode/opencode.db");
    world.refused(now - 5.0, PROMPT, now + 3600.0);
    world.row("idle", now - 4.7, json!({"outcome": "succeeded"}));
    let end = crate::opencodestore::last_ended(&store, SESSION).unwrap().unwrap();
    assert!(end.error.is_some_and(|e| e.contains("free-limit")) && end.retry_at.is_some() && end.prompt.as_deref() == Some(PROMPT));
    world.row("user", now - 3.0, json!({"text": "go on"}));
    world.row("assistant", now - 2.0, json!({"content": []}));
    world.row("idle", now - 1.0, json!({"outcome": "succeeded"}));
    assert_eq!(crate::opencodestore::last_ended(&store, SESSION).unwrap().unwrap().error, None, "the control: a later turn ended well");
}

#[test]
fn a_closed_seat_whose_store_holds_its_session_is_asleep_not_unknown() {
    let world = World::new(wall_clock() + 3600.0);
    let closed = || world.duty.verdict_with(SEAT, &crate::census::Census::default(), &world.root.join("no-proc")).unwrap();
    let (v, facts) = closed();
    assert_eq!((v.state, &facts.saved), (crate::state::ASLEEP, &crate::Fact::Bool(true)), "{v:?} {:?}", facts.details);
    world.store.execute("delete from session_v2", []).unwrap();
    let (v, facts) = closed();
    assert_eq!((v.state, &facts.saved), (crate::state::GONE, &crate::Fact::Bool(false)), "{v:?} {:?}", facts.details);
    world.store.execute("drop table session_v2", []).unwrap();
    assert_eq!(closed().1.saved, crate::Fact::Unknown, "a store that does not read proves nothing");
}

#[test]
fn the_pane_reader_dates_a_bare_reset_clock_in_the_zone_the_seat_s_vendor_names() {
    let now = wall_clock();
    let reset = minute(now + 37.0 * 60.0) + 28.0;
    let world = World::new(reset);
    let register = world.duty.register();
    let seams = ParkSeams::new(&world.duty, &register, None, None, None, now);
    let clock = move || now;
    let (rc, lines) = crate::wallpark::Lifecycle::new(&seams, &clock).serve(&crate::wallpark::Caller::worker(), &["park".to_owned(), SEAT.to_owned()]);
    assert_eq!(rc, 0, "the door parked it: {lines:?} {}", world.park());
    let held = world.park();
    // The pane draws its clock to the minute, so the park is cut to it.
    assert_eq!(held["reset_at"].as_f64(), Some(minute(reset)), "parked to the minute its pane draws, read in the vendor's zone: {}", held);
    assert_eq!(held["zone"], json!("UTC"), "the park names the zone it read the clock in");
}
