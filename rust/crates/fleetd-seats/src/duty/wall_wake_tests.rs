use super::*;
use crate::host::{BoxClock, Draft, DraftState, HostError, Pane, PaneHost, Start};
use crate::lifecycle::{episode_id, park_binding, rest_path, PARK_FIELD};
use crate::wallturn::Waker;
use std::cell::{Cell, RefCell};
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const SEAT: &str = "fixture-seat";
const RESET: f64 = 1_760_000_000.0;
const NOW: f64 = RESET + 10.0;

#[derive(Default)]
pub(super) struct FakeHost<'a> {
    on_draft: Option<&'a dyn Fn()>,
    draft: &'a str,
    pub(super) sends: Cell<usize>,
}
impl PaneHost for FakeHost<'_> {
    fn name(&self) -> &str { "orca" }
    fn present(&self) -> bool { true }
    fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(vec![]) }
    fn start(&self, _: &Start) -> Result<String, HostError> { panic!("no launch") }
    fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok(String::new()) }
    fn stop(&self, _: &str) -> Result<(), HostError> { panic!("no stop") }
    fn draft(&self, _: &str) -> Option<Draft> {
        if let Some(call) = self.on_draft { call(); }
        Some(Ok((self.draft.into(), DraftState::String)))
    }
    fn send(&self, handle: &str, _: &str, enter: bool) -> Result<(), HostError> {
        assert_eq!(handle, "term_1");
        assert!(enter);
        self.sends.set(self.sends.get() + 1);
        Ok(())
    }
}

struct World { root: PathBuf, duty: SeatsDuty, register: Register }
impl World {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!("fleetd-watch-wake-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let global = root.join("_global");
        let state = global.join("front");
        fs::create_dir_all(state.join("seats")).unwrap();
        let hooks = global.join(".state/reflex-state/bound-session");
        fs::create_dir_all(&hooks).unwrap();
        fs::write(hooks.join("counters.json"), r#"{"turn-ended-at":1760000000}"#).unwrap();
        fs::write(global.join("settings.json"), r#"{"seats.wall_park_enabled":true,"seats.integrator_seat":"operator"}"#).unwrap();
        let chat = global.join("chat");
        fs::create_dir_all(&chat).unwrap();
        let mut census = crate::census::Census::default();
        census.by_seat.insert(SEAT.into(), vec![4242]);
        census.rows.push(crate::census::Row {
            pid: 4242, ppid: 1, starttime: 777, comm: "claude".into(), kind: crate::census::Kind::Anthropic, cli: "claude",
            seat: Some(SEAT.into()), home: None, session: Some("bound-session".into()), session_via: Some("harness"), attribution: "env",
            family_env: None, session_shared: false, harness_pid: None, cwd: None, pane: Some("term_1".into()), leader: None,
            parent_pid: None, headless: false, child: false,
        });
        let duty = SeatsDuty::new(&global, &state, Some(chat)).with_runtime(root.join("proc"), Arc::new(move |_| census.clone()), Arc::new(|| Ok(vec![])));
        let register = duty.register();
        let projects = root.join("home/projects/fixture");
        fs::create_dir_all(&projects).unwrap();
        fs::write(projects.join("bound-session.jsonl"), b"{}\n").unwrap();
        let mut record = json!({"seat": SEAT, "harness": "claude-native", "session": "bound-session",
            "config_home": root.join("home"), "worktree": root.join("tree"), "pane_host": "orca", "handle": "term_1"});
        let binding = Value::Object(park_binding(&record));
        let process = json!({"pid": 4242, "starttime": 777});
        let id = episode_id(&binding, &process, &json!(RESET)).unwrap();
        record[PARK_FIELD] = json!({"phase": "parked", "hold": "watch", "reset_at": RESET,
            "id": id, "binding": binding, "process": process});
        record::put_map(&register, SEAT, record.as_object_mut().unwrap()).unwrap();
        Self { root, duty, register }
    }
    fn read(&self) -> Map<String, Value> { self.register.get_map(SEAT).unwrap().unwrap() }
    fn edit(&self, change: impl FnOnce(&mut Map<String, Value>)) {
        let mut record = self.read();
        change(&mut record);
        record::put_map(&self.register, SEAT, &mut record).unwrap();
    }
    fn waker<'a>(&'a self, host: &'a FakeHost<'_>, settings: &'a DutyRecipeSettings<'a>) -> DutyWaker<'a> {
        DutyWaker { duty: &self.duty, register: &self.register, host_name: "orca", host, settings, now: NOW, waking: None, asking: None }
    }
    /// One due-park pass of the wall-park actuator (wall_turns' `wall_park_due`) with this world's host as its waker.
    fn tick_opt(&self, host: &FakeHost<'_>) -> Option<String> {
        let settings = DutyRecipeSettings { global: &self.duty.global_dir };
        let waker = self.waker(host, &settings);
        let free = || Some(false);
        let seams = ParkSeams::new(&self.duty, &self.register, Some(&free), Some(waker), None, NOW);
        self.duty.wall_park_due(&seams, SEAT, &self.read(), NOW)
    }
    fn tick(&self, host: &FakeHost<'_>) -> String { self.tick_opt(host).unwrap() }
}
impl Drop for World {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
}

#[test]
fn watch_wake_uses_the_persisted_due_phase_once_while_ordinary_typers_stay_held() {
    let world = World::new();
    let id = world.read()[PARK_FIELD]["id"].clone();
    let observed = RefCell::new(Vec::new());
    let inspect = || observed.borrow_mut().push(world.read()[PARK_FIELD].clone());
    let host = FakeHost { on_draft: Some(&inspect), draft: "", sends: Cell::new(0) };
    let settings = DutyRecipeSettings { global: &world.duty.global_dir };
    let ordinary = world.waker(&host, &settings);
    assert_eq!(ordinary.resume(SEAT, "not a wake", "ordinary").unwrap().unwrap().0, "held-seat");
    assert_eq!(host.sends.get(), 0);
    let note = world.tick(&host);
    assert!(note.contains("-> woken (sent:"), "{note}");
    assert_eq!(host.sends.get(), 1);
    assert!(observed.borrow().iter().all(|raw| raw["phase"] == json!("wake_due") && raw["id"] == id));
    assert!(ordinary.typed_rows(SEAT).contains_key(&crate::wallturn::turn_key(SEAT, RESET)));
    assert_eq!(world.read()[PARK_FIELD]["phase"], json!("woken"));
    assert!(world.tick_opt(&host).is_none());
    assert_eq!(host.sends.get(), 1);
}

#[test]
fn watch_wake_refuses_stale_foreign_or_unvalidated_custody() {
    let world = World::new();
    let entry = world.read()[PARK_FIELD].clone();
    let id = entry["id"].as_str().unwrap();
    let settings = DutyRecipeSettings { global: &world.duty.global_dir };
    let host = FakeHost { on_draft: None, draft: "", sends: Cell::new(0) };
    let ordinary = world.waker(&host, &settings);
    let fleet_free = || Some(false);
    let mut now = || NOW;
    let mut sleep = |_| panic!("no wait");
    let mut clock = BoxClock { now: &mut now, sleep: &mut sleep };
    for (phase, hold, target, token, binding) in [
        ("parked", "watch", SEAT, id, true),
        ("wake_due", "watch", "another-seat", id, true),
        ("wake_due", "watch", SEAT, "obsolete-id", true),
        ("wake_due", "watch", SEAT, id, false),
        ("wake_due", "stop", SEAT, id, true),
        ("wake_due", "malformed", SEAT, id, true),
    ] {
        world.edit(|r| {
            r.get_mut(PARK_FIELD).unwrap()["phase"] = json!(phase);
            r.get_mut(PARK_FIELD).unwrap()["hold"] = json!(hold);
            r.insert("session".into(), json!(if binding { "bound-session" } else { "new-session" }));
        });
        let wake = WatchWake { seat: target, id: token, now: NOW, fleet_held: Some(&fleet_free) };
        let claimed = DutyWaker { waking: Some(&wake), ..ordinary };
        assert_eq!(claimed.resume(SEAT, "Continue.", "wall").unwrap().unwrap().0, "held-seat", "{phase} {hold} {target} {token} {binding}");
        assert!(matches!(type_as(&world.duty, &host, SEAT, "wall-wake", "Continue.", 10.0, &mut clock), TypeAs::Held(_)));
    }
    assert_eq!(host.sends.get(), 0);
}

#[test]
fn watch_wake_rechecks_holds_and_presence_before_the_no_dialog_send() {
    for reason in ["rest", "down", "freeze", "repark", "person"] {
        let world = World::new();
        let changed = Cell::new(false);
        let appear = || {
            if changed.replace(true) { return; }
            match reason {
                "rest" => {
                    let path = rest_path(&world.duty.global_dir, SEAT);
                    fs::create_dir_all(path.parent().unwrap()).unwrap();
                    fs::write(path, json!({"seat": SEAT, "at": 1760000000, "until": 4000000000u64, "by": "owner", "why": "taking over"}).to_string()).unwrap();
                }
                "down" => world.edit(|r| { r.insert("desired_down".into(), json!({"by": "owner"})); }),
                "freeze" => {
                    let dir = world.duty.global_dir.join(".state/freeze");
                    fs::create_dir_all(&dir).unwrap();
                    fs::write(dir.join(format!("{SEAT}.json")), r#"{"until":4000000000}"#).unwrap();
                }
                "repark" => world.edit(|r| { r.get_mut(PARK_FIELD).unwrap()["phase"] = json!("parked"); }),
                _ => {}
            }
        };
        let host = FakeHost { on_draft: Some(&appear), draft: if reason == "person" { "my reply" } else { "" }, sends: Cell::new(0) };
        let note = world.tick(&host);
        assert!(changed.get(), "{reason} must reach the draft seam: {note}");
        assert_eq!(host.sends.get(), 0, "{reason}: {note}");
        assert_ne!(world.read()[PARK_FIELD]["phase"], json!("woken"), "{reason}: {note}");
    }
}

#[test]
fn an_expired_integrator_dose_no_longer_steers_the_wake() {
    let world = World::new();
    fs::write(world.duty.global_dir.join("settings.json"), json!({
        "seats.wall_park_enabled": true,
        "seats.integrator_seat": SEAT,
        "_settings_until": {"seats.integrator_seat": {"value": SEAT, "until": "2026-11-29T17:00:00Z", "prior": "operator", "prior_present": true}},
    }).to_string()).unwrap();
    let host = FakeHost { on_draft: None, draft: "", sends: Cell::new(0) };
    let note = world.tick(&host);
    assert!(note.contains("-> woken (sent:"), "the lapsed dose still made {SEAT} the integrator: {note}");
    assert_eq!(host.sends.get(), 1);

    // A live dose still holds: the same write with a deadline ahead keeps the seat the integrator.
    let live = World::new();
    fs::write(live.duty.global_dir.join("settings.json"), json!({
        "seats.wall_park_enabled": true,
        "seats.integrator_seat": SEAT,
        "_settings_until": {"seats.integrator_seat": {"value": SEAT, "until": 4_000_000_000.0, "prior": "operator", "prior_present": true}},
    }).to_string()).unwrap();
    let host = FakeHost { on_draft: None, draft: "", sends: Cell::new(0) };
    let held = live.tick_opt(&host);
    assert_eq!(host.sends.get(), 0, "a live integrator dose keeps the seat out of automated wakes: {held:?}");
}

#[test]
fn an_ordinary_hold_read_takes_the_one_freeze_read_and_an_unknown_freeze_dir_holds() {
    let hold = |world: &World| {
        world.edit(|r| { r.remove(PARK_FIELD); });
        let holds = DutyHolds { duty: &world.duty, register: &world.register, waking: None, asking: None };
        crate::host::Holds::hold_episode(&holds, SEAT).unwrap()
    };
    let control = World::new();
    assert_eq!(hold(&control), (None, None), "the control: no freeze, no rest, no park holds nothing");
    let blind = World::new();
    fs::write(blind.duty.global_dir.join("settings.json"),
              r#"{"seats.wall_park_enabled":true,"seats.integrator_seat":"operator","proxy.freeze_record_dir":""}"#).unwrap();
    let (why, token) = hold(&blind);
    assert_eq!(token.as_deref(), Some("frozen"), "an unknown freeze directory holds the seat: {why:?}");
    assert!(why.unwrap_or_default().contains("freeze directory is unknown"));
}


/// A pane host that records each start it is asked for and holds no pane: the wall's end relaunches through it.
#[derive(Clone, Default)]
struct StartHost { starts: Arc<std::sync::Mutex<Vec<String>>> }
impl PaneHost for StartHost {
    fn name(&self) -> &str { "orca" }
    fn present(&self) -> bool { true }
    fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(vec![]) }
    fn start(&self, start: &Start) -> Result<String, HostError> {
        self.starts.lock().unwrap().push(start.line.clone());
        Ok("term_started".into())
    }
    fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok(String::new()) }
    fn stop(&self, _: &str) -> Result<(), HostError> { Ok(()) }
    fn draft(&self, _: &str) -> Option<Draft> { None }
    fn send(&self, _: &str, _: &str, _: bool) -> Result<(), HostError> { Ok(()) }
}

#[test]
fn a_vendor_seat_walled_until_t_is_started_at_t_on_its_record_recipe() {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!("fleetd-wall-relaunch-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_dir_all(&root);
    let global = root.join("_global");
    let state = global.join("front");
    fs::create_dir_all(state.join("seats")).unwrap();
    fs::create_dir_all(root.join("tree")).unwrap();
    fs::create_dir_all(root.join("proc")).unwrap();
    fs::write(global.join("settings.json"), r#"{"seats.wall_park_enabled":true,"seats.integrator_seat":"operator"}"#).unwrap();
    let chat = global.join("chat");
    fs::create_dir_all(&chat).unwrap();
    let seat = "cursor-fixture";
    let tree = root.join("tree").to_string_lossy().into_owned();
    let cmd = format!("cd {tree} && exec /usr/bin/env cursor-agent --force --model grok-4.7-xhigh");
    let mut record = json!({"seat": seat, "harness": "vendor-cli", "family": "cursor", "model": "grok-4.7-xhigh",
        "agent_cmd": cmd, "worktree": tree, "repo": tree, "pane_host": "orca", "handle": "term_gone"});
    let binding = Value::Object(park_binding(&record));
    // The park's process: a pid above any kernel's pid_max, so the wake reads it proven gone.
    let process = json!({"pid": 2_147_480_000i64, "starttime": 1});
    let id = episode_id(&binding, &process, &json!(RESET)).unwrap();
    record[PARK_FIELD] = json!({"phase": "parked", "hold": "stop", "reset_at": RESET, "id": id, "binding": binding, "process": process});
    let census = crate::census::Census::default();
    let mut duty = SeatsDuty::new(&global, &state, Some(chat)).with_runtime(root.join("proc"), Arc::new(move |_| census.clone()), Arc::new(|| Ok(vec![])));
    let host = StartHost::default();
    let built = host.clone();
    duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(built.clone()) as Box<dyn PaneHost>)));
    let register = duty.register();
    record::put_map(&register, seat, record.as_object_mut().unwrap()).unwrap();
    let free = || Some(false);
    let phase = || register.get_map(seat).unwrap().unwrap()[PARK_FIELD]["phase"].clone();

    let early = duty.wall_turns(RESET - 10.0, None, Some(&free));
    assert!(host.starts.lock().unwrap().is_empty(), "nothing starts before the wall's end: {early:?}");
    assert_eq!(phase(), json!("parked"), "{early:?}");

    let lines = duty.wall_turns(RESET + 10.0, None, Some(&free));
    let starts = host.starts.lock().unwrap().clone();
    assert_eq!(starts.len(), 1, "the wall's end starts the seat once: {lines:?}");
    assert!(starts[0].contains("cursor-agent --force --model grok-4.7-xhigh"), "on its record's own launch line: {starts:?}");
    assert_eq!(phase(), json!("woken"), "{lines:?}");

    let again = duty.wall_turns(RESET + 20.0, None, Some(&free));
    assert_eq!(host.starts.lock().unwrap().len(), 1, "a woken episode never starts it again: {again:?}");
    let _ = fs::remove_dir_all(&root);
}

/// RED-FIRST TOOTH (review/api-error-continue-1214-neon): a crashed CLI whose pane is left at a shell prompt still has
/// `turn-ended-error` in its hooks `counters.json` (`facts.turn == TURN_ERRORED`), while `facts.program == NOT_RUNNING`.
/// `DutyWaker::resume` (bound by `healthtick::mount` as `SeatsDuty::resume_wall_turn`) must NEVER type a continue line
/// into a seat whose CLI process is not running, nor into a pane whose composer draft state is not `DraftState::String`.
#[test]
fn continue_waker_refuses_dead_cli_and_unproved_draft_box() {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!("fleetd-dead-continue-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_dir_all(&root);
    let global = root.join("_global");
    let state = global.join("front");
    fs::create_dir_all(state.join("seats")).unwrap();
    fs::create_dir_all(root.join("proc")).unwrap();
    let chat = global.join("chat");
    fs::create_dir_all(&chat).unwrap();
    let session = "dead-cli-session";
    let hooks = global.join(".state/reflex-state").join(session);
    fs::create_dir_all(&hooks).unwrap();
    fs::write(hooks.join("counters.json"), json!({
        "turn-open": 1, "turn-calls": 3, "call-edges": 2,
        "turn-opened-at": NOW - 600.0, "call-at": NOW - 310.0, "turn-ended-at": NOW - 300.0,
        "turn-ended-error": "server_error",
        "turn-ended-text": "API Error: Connection lost mid-response.",
    }).to_string()).unwrap();
    fs::write(global.join("settings.json"), r#"{"seats.integrator_seat":"operator","seats.presence_settle_s":0.0}"#).unwrap();

    // Case 1: empty census (CLI crashed/exited -> facts.program == NOT_RUNNING, yet counters.json reads TURN_ERRORED).
    let dead_census = crate::census::Census::default();
    let dead_duty = SeatsDuty::new(&global, &state, Some(chat.clone()))
        .with_runtime(root.join("proc"), Arc::new(move |_| dead_census.clone()), Arc::new(|| Ok(vec![])));
    let register = dead_duty.register();
    let mut record = json!({"seat": SEAT, "harness": "claude-proxy", "session": session, "pane_host": "orca", "handle": "term_1"});
    record::put_map(&register, SEAT, record.as_object_mut().unwrap()).unwrap();
    let settings = DutyRecipeSettings { global: &global };
    let host = FakeHost { on_draft: None, draft: "", sends: Cell::new(0) };
    let dead_waker = DutyWaker { duty: &dead_duty, register: &register, host_name: "orca", host: &host, settings: &settings, now: NOW, waking: None, asking: None };
    let dead_res = dead_waker.resume(SEAT, "[fleet seat-health] continue", "seat-health-continue/dead@1").unwrap();
    assert_eq!(dead_res, None, "a dead CLI (NOT_RUNNING) returns None so wall-door falls through to resume and nothing types: {dead_res:?}");
    assert_eq!(host.sends.get(), 0, "zero sends into a dead CLI's pane: {dead_res:?}");

    // Case 2: live CLI process, but host.draft returns DraftState::Unknown (unrendered screen / unproved empty box).
    struct UnknownDraftHost { sends: Cell<usize> }
    impl PaneHost for UnknownDraftHost {
        fn name(&self) -> &str { "orca" }
        fn present(&self) -> bool { true }
        fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(vec![]) }
        fn start(&self, _: &Start) -> Result<String, HostError> { panic!("no launch") }
        fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok(String::new()) }
        fn stop(&self, _: &str) -> Result<(), HostError> { panic!("no stop") }
        fn draft(&self, _: &str) -> Option<Draft> { Some(Ok((String::new(), DraftState::Unknown))) }
        fn send(&self, _: &str, _: &str, _: bool) -> Result<(), HostError> {
            self.sends.set(self.sends.get() + 1);
            Ok(())
        }
    }
    let mut live_census = crate::census::Census::default();
    live_census.by_seat.insert(SEAT.into(), vec![4242]);
    live_census.rows.push(crate::census::Row {
        pid: 4242, ppid: 1, starttime: 777, comm: "claude".into(), kind: crate::census::Kind::Anthropic, cli: "claude",
        seat: Some(SEAT.into()), home: None, session: Some(session.into()), session_via: Some("harness"), attribution: "env",
        family_env: None, session_shared: false, harness_pid: None, cwd: None, pane: Some("term_1".into()), leader: None,
        parent_pid: None, headless: false, child: false,
    });
    let live_duty = SeatsDuty::new(&global, &state, Some(chat))
        .with_runtime(root.join("proc"), Arc::new(move |_| live_census.clone()), Arc::new(|| Ok(vec![])));
    let live_register = live_duty.register();
    let unknown_host = UnknownDraftHost { sends: Cell::new(0) };
    let live_waker = DutyWaker { duty: &live_duty, register: &live_register, host_name: "orca", host: &unknown_host, settings: &settings, now: NOW, waking: None, asking: None };
    let (status, why) = live_waker.resume(SEAT, "[fleet seat-health] continue", "seat-health-continue/unknown@1").unwrap().unwrap();
    assert_eq!(status, "held", "must refuse DraftState::Unknown: {status}: {why}");
    assert_eq!(unknown_host.sends.get(), 0, "zero sends when input box is unproved: {status}: {why}");

    struct EmptyOrcaHost { box_text: RefCell<String>, sends: Cell<usize> }
    impl PaneHost for EmptyOrcaHost {
        fn name(&self) -> &str { "orca" }
        fn present(&self) -> bool { true }
        fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(vec![]) }
        fn start(&self, _: &Start) -> Result<String, HostError> { panic!("no launch") }
        fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok("API Error: Connection lost mid-response.\n\n> \n".into()) }
        fn stop(&self, _: &str) -> Result<(), HostError> { panic!("no stop") }
        fn draft(&self, _: &str) -> Option<Draft> {
            let text = self.box_text.borrow();
            if text.is_empty() {
                Some(Ok((String::new(), DraftState::Missing)))
            } else {
                Some(Ok((text.clone(), DraftState::String)))
            }
        }
        fn send(&self, _: &str, text: &str, enter: bool) -> Result<(), HostError> {
            let mut b = self.box_text.borrow_mut();
            if enter {
                self.sends.set(self.sends.get() + 1);
                b.clear();
            } else if text == "\x7f" {
                b.pop();
            } else {
                b.push_str(text);
            }
            Ok(())
        }
    }
    let empty_host = EmptyOrcaHost { box_text: RefCell::new(String::new()), sends: Cell::new(0) };
    let empty_waker = DutyWaker { duty: &live_duty, register: &live_register, host_name: "orca", host: &empty_host, settings: &settings, now: NOW, waking: None, asking: None };
    let (status, why) = empty_waker.resume(SEAT, "[fleet seat-health] continue", "seat-health-continue/missing@1").unwrap().unwrap();
    assert!(!why.contains("not proved empty"), "an empty Orca box (Missing) is the empty box, never unproved: {status}: {why}");
    assert_eq!(status, "sent", "an empty Orca box takes the continue: {status}: {why}");
    assert!(empty_host.sends.get() >= 1, "the continue was typed: {status}: {why}");

    let _ = fs::remove_dir_all(&root);
}

/// RED-FIRST TOOTH (review/api-continue-draft-1214-neon): `DraftState::Missing` on Orca (`reads_composer() == true`) is ambiguous — Orca emits `Missing` for an empty Claude composer AND for `!source_is_screen` (detached/unrendered), modal/permission dialogs, and any vendor CLI whose framed box is absent (`host.rs:3533-3559`).
#[test]
fn continue_waker_proves_missing_orca_composer_via_probe_and_refuses_hidden_or_vendor_missing() {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!("fleetd-probe-missing-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_dir_all(&root);
    let global = root.join("_global");
    let state = global.join("front");
    fs::create_dir_all(state.join("seats")).unwrap();
    fs::create_dir_all(root.join("proc")).unwrap();
    let chat = global.join("chat");
    fs::create_dir_all(&chat).unwrap();
    let session = "probe-missing-session";
    let hooks = global.join(".state/reflex-state").join(session);
    fs::create_dir_all(&hooks).unwrap();
    fs::write(hooks.join("counters.json"), json!({
        "turn-open": 1, "turn-calls": 3, "call-edges": 2,
        "turn-opened-at": NOW - 600.0, "call-at": NOW - 310.0, "turn-ended-at": NOW - 300.0,
        "turn-ended-error": "server_error",
        "turn-ended-text": "API Error: Connection lost mid-response.",
    }).to_string()).unwrap();
    fs::write(global.join("settings.json"), r#"{"seats.integrator_seat":"operator"}"#).unwrap();

    // Stateful Orca composer model (mirrors tests/foldresume.rs:106-128): empty box omits draft (Missing);
    // typing "x" makes a live Claude composer report String("x"); hidden/unrendered pane stays Missing even after "x";
    // a box with hidden text reports String("<text>x") once keyed.
    struct OrcaComposerHost {
        box_text: RefCell<String>,
        hidden: bool,
        omit_initial: Cell<bool>,
        submitted: Cell<usize>,
        raw_sends: Cell<usize>,
    }
    impl PaneHost for OrcaComposerHost {
        fn name(&self) -> &str { "orca" }
        fn present(&self) -> bool { true }
        fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(vec![]) }
        fn start(&self, _: &Start) -> Result<String, HostError> { panic!("no launch") }
        fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok("API Error: Connection lost mid-response.\n\n> \n".into()) }
        fn stop(&self, _: &str) -> Result<(), HostError> { panic!("no stop") }
        fn draft(&self, _: &str) -> Option<Draft> {
            if self.hidden || self.omit_initial.get() {
                return Some(Ok((String::new(), DraftState::Missing)));
            }
            let text = self.box_text.borrow();
            if text.is_empty() {
                Some(Ok((String::new(), DraftState::Missing)))
            } else {
                Some(Ok((text.clone(), DraftState::String)))
            }
        }
        fn send(&self, _: &str, text: &str, enter: bool) -> Result<(), HostError> {
            self.raw_sends.set(self.raw_sends.get() + 1);
            self.omit_initial.set(false);
            let mut b = self.box_text.borrow_mut();
            if enter {
                self.submitted.set(self.submitted.get() + 1);
                b.clear();
            } else if text == "\x7f" {
                b.pop();
            } else {
                b.push_str(text);
            }
            Ok(())
        }
    }

    let mut live_census = crate::census::Census::default();
    live_census.by_seat.insert(SEAT.into(), vec![4242]);
    live_census.rows.push(crate::census::Row {
        pid: 4242, ppid: 1, starttime: 777, comm: "claude".into(), kind: crate::census::Kind::Anthropic, cli: "claude",
        seat: Some(SEAT.into()), home: None, session: Some(session.into()), session_via: Some("harness"), attribution: "env",
        family_env: None, session_shared: false, harness_pid: None, cwd: None, pane: Some("term_1".into()), leader: None,
        parent_pid: None, headless: false, child: false,
    });
    let duty = SeatsDuty::new(&global, &state, Some(chat))
        .with_runtime(root.join("proc"), Arc::new(move |_| live_census.clone()), Arc::new(|| Ok(vec![])));
    let register = duty.register();
    let settings = DutyRecipeSettings { global: &global };
    let mut record = json!({"seat": SEAT, "harness": "claude-proxy", "session": session, "pane_host": "orca", "handle": "term_1"});
    record::put_map(&register, SEAT, record.as_object_mut().unwrap()).unwrap();

    // 1. Live empty Orca Claude composer: Missing -> probe("x") sees String("x") -> Backspace -> proved empty -> sent.
    let empty_claude = OrcaComposerHost { box_text: RefCell::new(String::new()), hidden: false, omit_initial: Cell::new(false), submitted: Cell::new(0), raw_sends: Cell::new(0) };
    let waker = DutyWaker { duty: &duty, register: &register, host_name: "orca", host: &empty_claude, settings: &settings, now: NOW, waking: None, asking: None };
    let (status, why) = waker.resume(SEAT, "[fleet seat-health] continue", "seat-health-continue/probe-empty@1").unwrap().unwrap();
    assert_eq!(status, "sent", "live empty Orca Claude composer must be proved empty and sent: {status}: {why}");
    assert_eq!(empty_claude.submitted.get(), 1);
    assert!(empty_claude.box_text.borrow().is_empty());

    // 2. Unrendered / dialog Orca Claude pane (`hidden = true`, Missing persists even after probe "x"): must refuse.
    let hidden_claude = OrcaComposerHost { box_text: RefCell::new(String::new()), hidden: true, omit_initial: Cell::new(false), submitted: Cell::new(0), raw_sends: Cell::new(0) };
    let waker = DutyWaker { duty: &duty, register: &register, host_name: "orca", host: &hidden_claude, settings: &settings, now: NOW, waking: None, asking: None };
    let (status, why) = waker.resume(SEAT, "[fleet seat-health] continue", "seat-health-continue/probe-hidden@1").unwrap().unwrap();
    assert_eq!(status, "held", "unrendered/dialog Orca Missing must NOT send without probe proof: {status}: {why}");
    assert_eq!(hidden_claude.submitted.get(), 0, "zero submits on unproved Missing pane: {status}: {why}");

    // 3. Box holding human text ("wip") where initial draft read returned Missing: probe sees "wipx" != "x", restores "wip", refuses.
    let drafted_claude = OrcaComposerHost { box_text: RefCell::new("wip".into()), hidden: false, omit_initial: Cell::new(true), submitted: Cell::new(0), raw_sends: Cell::new(0) };
    let waker = DutyWaker { duty: &duty, register: &register, host_name: "orca", host: &drafted_claude, settings: &settings, now: NOW, waking: None, asking: None };
    let (status, why) = waker.resume(SEAT, "[fleet seat-health] continue", "seat-health-continue/probe-draft@1").unwrap().unwrap();
    assert_eq!(status, "held", "hidden draft revealed by probe must refuse: {status}: {why}");
    assert_eq!(drafted_claude.submitted.get(), 0);
    assert_eq!(drafted_claude.box_text.borrow().as_str(), "wip", "human draft must be preserved intact");

    // 4. Vendor CLI (`draft_counts == true`) on Orca with Missing: must refuse immediately with ZERO keys typed.
    let mut vendor_rec = json!({"seat": SEAT, "harness": "vendor-cli", "cli": "devin", "family": "devin", "session": session, "pane_host": "orca", "handle": "term_1"});
    record::put_map(&register, SEAT, vendor_rec.as_object_mut().unwrap()).unwrap();
    let vendor_missing = OrcaComposerHost { box_text: RefCell::new(String::new()), hidden: true, omit_initial: Cell::new(false), submitted: Cell::new(0), raw_sends: Cell::new(0) };
    let waker = DutyWaker { duty: &duty, register: &register, host_name: "orca", host: &vendor_missing, settings: &settings, now: NOW, waking: None, asking: None };
    let (status, why) = waker.resume(SEAT, "[fleet seat-health] continue", "seat-health-continue/vendor-missing@1").unwrap().unwrap();
    assert_eq!(status, "held", "vendor-cli with Missing must refuse immediately: {status}: {why}");
    assert_eq!(vendor_missing.raw_sends.get(), 0, "zero keys sent into vendor-cli with Missing box: {status}: {why}");

    let _ = fs::remove_dir_all(&root);
}

/// The parent's own turn stopped on the limit its helpers ended on: the one line that continues it names them, and they are
/// recorded told only when that line was sent (never when a human draft holds it, and never on a login-probe ask).
#[test]
fn the_continue_after_a_wall_names_the_helpers_the_limit_ended() {
    #[derive(Default)]
    struct Heard { draft: &'static str, sent: RefCell<Vec<String>> }
    impl PaneHost for Heard {
        fn name(&self) -> &str { "orca" }
        fn present(&self) -> bool { true }
        fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(vec![]) }
        fn start(&self, _: &Start) -> Result<String, HostError> { panic!("no launch") }
        fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok(String::new()) }
        fn stop(&self, _: &str) -> Result<(), HostError> { panic!("no stop") }
        fn draft(&self, _: &str) -> Option<Draft> { Some(Ok((self.draft.into(), DraftState::String))) }
        fn send(&self, _: &str, text: &str, _: bool) -> Result<(), HostError> { self.sent.borrow_mut().push(text.to_owned()); Ok(()) }
    }
    for (draft, sent) in [("", 1), ("a person's draft", 0)] {
        let world = World::new();
        let told = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&told);
        world.duty.bind_helpers(Arc::new(move |seat, record| {
            assert_eq!((seat, record.get("session").and_then(Value::as_str)), (SEAT, Some("bound-session")));
            let count = Arc::clone(&count);
            Some(HelpersOwed { words: "a-1 (\"lane one\"), a-2".into(), told: Box::new(move || { count.fetch_add(1, Ordering::SeqCst); }) })
        }));
        let host = Heard { draft, ..Heard::default() };
        let settings = DutyRecipeSettings { global: &world.duty.global_dir };
        let waker = DutyWaker { duty: &world.duty, register: &world.register, host_name: "orca", host: &host, settings: &settings, now: NOW, waking: None, asking: None };
        let free = || Some(false);
        let seams = ParkSeams::new(&world.duty, &world.register, Some(&free), Some(waker), None, NOW);
        let said = world.duty.wall_park_due(&seams, SEAT, &world.read(), NOW);
        let lines = host.sent.borrow().iter().filter(|t| t.ends_with(" a-1 (\"lane one\"), a-2")).count();
        assert_eq!((lines, told.load(Ordering::SeqCst)), (sent, sent as u64), "{said:?} {:?}", host.sent.borrow());
    }
    // A login-probe ask while the rest still stands must send the probe without appending helpers or marking them told.
    let world = World::new();
    world.edit(|r| { r.remove(PARK_FIELD); });
    let told = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&told);
    world.duty.bind_helpers(Arc::new(move |_, _| {
        let count = Arc::clone(&count);
        Some(HelpersOwed { words: "a-1".into(), told: Box::new(move || { count.fetch_add(1, Ordering::SeqCst); }) })
    }));
    let rest_at = NOW - 60.0;
    let _ = crate::wake::rest::mark(&world.duty.global_dir, SEAT, "wall", "walldoor", "system", Some(NOW + 600.0), rest_at).unwrap();
    let host = Heard { draft: "", ..Heard::default() };
    let settings = DutyRecipeSettings { global: &world.duty.global_dir };
    let waker = DutyWaker { duty: &world.duty, register: &world.register, host_name: "orca", host: &host, settings: &settings, now: NOW, waking: None, asking: None };
    let asked = waker.ask(SEAT, "[fleet wall door] login probe", "wall-door/login-probe", rest_at).unwrap().unwrap();
    assert_eq!(asked.0, "sent", "login probe itself should send: {asked:?}");
    assert_eq!(host.sent.borrow().as_slice(), ["[fleet wall door] login probe"]);
    assert_eq!(told.load(Ordering::SeqCst), 0, "login probe must not mark helpers told");
}
