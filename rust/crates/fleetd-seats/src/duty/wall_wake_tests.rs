use super::*;
use crate::host::{Draft, DraftState, HostError, Pane, PaneHost, Start};
use crate::lifecycle::rest_path;
use crate::walldoor::{Door, Waker};
use std::cell::{Cell, RefCell};
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const SEAT: &str = "fixture-seat";
const RESET: f64 = 1_760_000_000.0;
/// Past the reset and its skew (`seats.wall_continue_skew_s`).
const NOW: f64 = RESET + 40.0;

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
        fs::write(global.join("settings.json"), r#"{"bones.seathealth.wall_door":true,"seats.integrator_seat":"operator"}"#).unwrap();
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
        record::put_map(&register, SEAT, record.as_object_mut().unwrap()).unwrap();
        let door = Door::new(&global);
        door.enter_watch(SEAT, RESET, "walled", RESET - 600.0, RESET - 600.0, None, "wall-wake").unwrap();
        Self { root, duty, register }
    }
    fn read(&self) -> Map<String, Value> { self.register.get_map(SEAT).unwrap().unwrap() }
    fn entry(&self) -> Value { Door::new(&self.duty.global_dir).held().unwrap_or_default().get(SEAT).cloned().unwrap_or(Value::Null) }
    fn edit(&self, change: impl FnOnce(&mut Map<String, Value>)) {
        let mut record = self.read();
        change(&mut record);
        record::put_map(&self.register, SEAT, &mut record).unwrap();
    }
    /// One due `walldoor` tick with this world's host as its waker.
    fn tick_lines(&self, host: &FakeHost<'_>) -> Vec<String> {
        self.duty.tick_door_with_host(&self.register, "orca", host, NOW)
    }
}
impl Drop for World {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
}

#[test]
fn watch_wake_uses_the_persisted_due_phase_once_while_ordinary_typers_stay_held() {
    let world = World::new();
    let host = FakeHost { on_draft: None, draft: "", sends: Cell::new(0) };
    let settings = DutyRecipeSettings { global: &world.duty.global_dir };
    // Before the reset, an ordinary typer is held by the walldoor rest.
    let early = DutyWaker { duty: &world.duty, register: &world.register, host_name: "orca", host: &host, settings: &settings, now: RESET - 10.0, asking: None };
    assert_eq!(early.resume(SEAT, "not a wake", "ordinary").unwrap().unwrap().0, "held-seat");
    assert_eq!(host.sends.get(), 0);
    // At NOW (> RESET), walldoor ends the rest and types the first line once.
    let lines = world.tick_lines(&host);
    assert!(lines.iter().any(|l| l.contains("typed its first line") || l.contains("resumed")), "{lines:?}");
    assert_eq!(host.sends.get(), 1);
    assert!(world.entry()["resumed"].is_number(), "{}", world.entry());
    assert!(world.tick_lines(&host).is_empty());
    assert_eq!(host.sends.get(), 1);
}

#[test]
fn watch_wake_rechecks_holds_and_presence_before_the_no_dialog_send() {
    for reason in ["rest", "down", "freeze", "person"] {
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
                _ => {}
            }
        };
        let host = FakeHost { on_draft: Some(&appear), draft: if reason == "person" { "my reply" } else { "" }, sends: Cell::new(0) };
        let lines = world.tick_lines(&host);
        assert!(changed.get(), "{reason} must reach the draft seam: {lines:?}");
        assert_eq!(host.sends.get(), 0, "{reason}: {lines:?}");
        assert!(world.entry()["resumed"].is_null(), "{reason}: {lines:?} {}", world.entry());
    }
}

#[test]
fn an_ordinary_hold_read_takes_the_one_freeze_read_and_an_unknown_freeze_dir_holds() {
    let hold = |world: &World| {
        let _ = fs::remove_file(rest_path(&world.duty.global_dir, SEAT));
        let _ = fs::remove_file(world.duty.global_dir.join(".state/wall-door.json"));
        let holds = DutyHolds { duty: &world.duty, register: &world.register, now: Some(NOW), asking: None };
        crate::host::Holds::hold_episode(&holds, SEAT).unwrap()
    };
    let control = World::new();
    assert_eq!(hold(&control), (None, None), "the control: no freeze, no rest, no wall holds nothing");
    let blind = World::new();
    fs::write(blind.duty.global_dir.join("settings.json"),
              r#"{"bones.seathealth.wall_door":true,"seats.integrator_seat":"operator","proxy.freeze_record_dir":""}"#).unwrap();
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
    fs::write(global.join("settings.json"), r#"{"bones.seathealth.wall_door":true,"seats.integrator_seat":"operator"}"#).unwrap();
    let chat = global.join("chat");
    fs::create_dir_all(&chat).unwrap();
    let seat = "cursor-fixture";
    let tree = root.join("tree").to_string_lossy().into_owned();
    let cmd = format!("cd {tree} && exec /usr/bin/env cursor-agent --force --model grok-4.7-xhigh");
    let mut record = json!({"seat": seat, "harness": "vendor-cli", "family": "cursor", "model": "grok-4.7-xhigh",
        "agent_cmd": cmd, "worktree": tree, "repo": tree, "pane_host": "orca", "handle": "term_gone"});
    let census = crate::census::Census::default();
    let mut duty = SeatsDuty::new(&global, &state, Some(chat)).with_runtime(root.join("proc"), Arc::new(move |_| census.clone()), Arc::new(|| Ok(vec![])));
    let host = StartHost::default();
    let built = host.clone();
    duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(built.clone()) as Box<dyn PaneHost>)));
    let register = duty.register();
    record::put_map(&register, seat, record.as_object_mut().unwrap()).unwrap();
    let door = Door::new(&global);
    let rest = crate::wake::rest::mark(&global, seat, "walled", crate::walldoor::BY, crate::walldoor::ROLE, Some(RESET), RESET - 600.0).unwrap();
    fs::write(
        global.join(".state/wall-door.json"),
        json!({seat: {"until": RESET, "since": RESET - 600.0, "rest_at": rest.at, "stopped": true, "hold": "stop", "resume_at": RESET, "resumed": null, "released": null}}).to_string(),
    ).unwrap();
    let free = || Some(false);
    let resumed = || door.held().unwrap()[seat]["resumed"].clone();

    // A stopped seat is the door's own tick to start: the five-second pass wakes watched seats only.
    let tick = |now: f64| {
        let resume = |seat: &str, line: &str| duty.wall_resume_as_kernel(seat, line);
        let (lanes, tickets, tell) = (|_: &str| (vec![], None), |_: &str| (Some(vec![]), None), |_: &str, _: &str, _: &str| {});
        let seams = crate::walldoor::Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: Some(&resume), waker: None, quiet: None, tell: &tell, hands: None };
        door.tick(&seams, now)
    };
    let early = tick(RESET - 10.0);
    assert!(host.starts.lock().unwrap().is_empty(), "nothing starts before the wall's end: {early:?}");
    assert!(resumed().is_null(), "{early:?}");

    let lines = duty.wall_turns(RESET + 10.0, None, Some(&free));
    assert!(host.starts.lock().unwrap().is_empty() && resumed().is_null(), "{lines:?}");
    let lines = tick(RESET + 10.0);
    let starts = host.starts.lock().unwrap().clone();
    assert_eq!(starts.len(), 1, "the wall's end starts the seat once: {lines:?}");
    assert!(starts[0].contains("cursor-agent --force --model grok-4.7-xhigh"), "on its record's own launch line: {starts:?}");
    assert!(resumed().is_number(), "{lines:?}");

    let again = tick(RESET + 20.0);
    assert_eq!(host.starts.lock().unwrap().len(), 1, "a resumed episode never starts it again: {again:?}");
    let _ = fs::remove_dir_all(&root);
}

/// RED-FIRST TOOTH (review/api-error-continue-1214-neon): a crashed CLI whose pane is left at a shell prompt still has
/// `turn-ended-error` in its hooks `counters.json` (`facts.turn == TURN_ERRORED`), while `facts.program == NOT_RUNNING`.
/// `DutyWaker::resume` (bound by `healthtick::mount` as `SeatsDuty::resume_wall_turn`) must NEVER type a continue line
/// into a seat whose CLI process is not running, nor into a pane of a host that reads the composer itself (Orca) whose draft
/// state is not `DraftState::String`. A host that reads the screen knows less: a look that shows it no box holds nothing back.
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
    let dead_waker = DutyWaker { duty: &dead_duty, register: &register, host_name: "orca", host: &host, settings: &settings, now: NOW, asking: None };
    let dead_res = dead_waker.resume(SEAT, "[fleet seat-health] continue", "seat-health-continue/dead@1").unwrap();
    assert_eq!(dead_res, None, "a dead CLI (NOT_RUNNING) returns None so wall-door falls through to resume and nothing types: {dead_res:?}");
    assert_eq!(host.sends.get(), 0, "zero sends into a dead CLI's pane: {dead_res:?}");

    // Case 2: live CLI process, but host.draft returns DraftState::Unknown (unrendered screen / unproved empty box) or fails.
    struct UnknownDraftHost { composer: bool, draft: fn() -> Draft, sends: Cell<usize> }
    impl PaneHost for UnknownDraftHost {
        fn name(&self) -> &str { "orca" }
        fn present(&self) -> bool { true }
        fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(vec![]) }
        fn start(&self, _: &Start) -> Result<String, HostError> { panic!("no launch") }
        fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok(String::new()) }
        fn stop(&self, _: &str) -> Result<(), HostError> { panic!("no stop") }
        fn draft(&self, _: &str) -> Option<Draft> { Some((self.draft)()) }
        fn reads_composer(&self) -> bool { self.composer }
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
    let unknown: fn() -> Draft = || Ok((String::new(), DraftState::Unknown));
    let unread: fn() -> Draft = || Err(HostError::unreadable("no screen came"));
    // Held for good by a screen that shows no box, nobody wakes the seat once its wall ended (tmux, herdr).
    for (tag, composer, draft, sent) in [
        ("unknown", true, unknown, 0), ("unread", true, unread, 0), ("screen-unknown", false, unknown, 1), ("screen-unread", false, unread, 1),
        ("screen-half-line", false, || Ok(("half a line".into(), DraftState::String)), 0),
    ] {
        let unknown_host = UnknownDraftHost { composer, draft, sends: Cell::new(0) };
        let live_waker = DutyWaker { duty: &live_duty, register: &live_register, host_name: "orca", host: &unknown_host, settings: &settings, now: NOW, asking: None };
        let (status, why) = live_waker.resume(SEAT, "[fleet seat-health] continue", &format!("seat-health-continue/{tag}@1")).unwrap().unwrap();
        assert_eq!(status, if sent == 0 { "held" } else { "sent" }, "{tag}: {status}: {why}");
        assert_eq!(unknown_host.sends.get(), sent, "{tag}: {status}: {why}");
    }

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
    let empty_waker = DutyWaker { duty: &live_duty, register: &live_register, host_name: "orca", host: &empty_host, settings: &settings, now: NOW, asking: None };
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
    let waker = DutyWaker { duty: &duty, register: &register, host_name: "orca", host: &empty_claude, settings: &settings, now: NOW, asking: None };
    let (status, why) = waker.resume(SEAT, "[fleet seat-health] continue", "seat-health-continue/probe-empty@1").unwrap().unwrap();
    assert_eq!(status, "sent", "live empty Orca Claude composer must be proved empty and sent: {status}: {why}");
    assert_eq!(empty_claude.submitted.get(), 1);
    assert!(empty_claude.box_text.borrow().is_empty());

    // 2. Unrendered / dialog Orca Claude pane (`hidden = true`, Missing persists even after probe "x"): must refuse.
    let hidden_claude = OrcaComposerHost { box_text: RefCell::new(String::new()), hidden: true, omit_initial: Cell::new(false), submitted: Cell::new(0), raw_sends: Cell::new(0) };
    let waker = DutyWaker { duty: &duty, register: &register, host_name: "orca", host: &hidden_claude, settings: &settings, now: NOW, asking: None };
    let (status, why) = waker.resume(SEAT, "[fleet seat-health] continue", "seat-health-continue/probe-hidden@1").unwrap().unwrap();
    assert_eq!(status, "held", "unrendered/dialog Orca Missing must NOT send without probe proof: {status}: {why}");
    assert_eq!(hidden_claude.submitted.get(), 0, "zero submits on unproved Missing pane: {status}: {why}");

    // 3. Box holding human text ("wip") where initial draft read returned Missing: probe sees "wipx" != "x", restores "wip", refuses.
    let drafted_claude = OrcaComposerHost { box_text: RefCell::new("wip".into()), hidden: false, omit_initial: Cell::new(true), submitted: Cell::new(0), raw_sends: Cell::new(0) };
    let waker = DutyWaker { duty: &duty, register: &register, host_name: "orca", host: &drafted_claude, settings: &settings, now: NOW, asking: None };
    let (status, why) = waker.resume(SEAT, "[fleet seat-health] continue", "seat-health-continue/probe-draft@1").unwrap().unwrap();
    assert_eq!(status, "held", "hidden draft revealed by probe must refuse: {status}: {why}");
    assert_eq!(drafted_claude.submitted.get(), 0);
    assert_eq!(drafted_claude.box_text.borrow().as_str(), "wip", "human draft must be preserved intact");

    // 4. Vendor CLI (`draft_counts == true`) on Orca with Missing: must refuse immediately with ZERO keys typed.
    let mut vendor_rec = json!({"seat": SEAT, "harness": "vendor-cli", "cli": "devin", "family": "devin", "session": session, "pane_host": "orca", "handle": "term_1"});
    record::put_map(&register, SEAT, vendor_rec.as_object_mut().unwrap()).unwrap();
    let vendor_missing = OrcaComposerHost { box_text: RefCell::new(String::new()), hidden: true, omit_initial: Cell::new(false), submitted: Cell::new(0), raw_sends: Cell::new(0) };
    let waker = DutyWaker { duty: &duty, register: &register, host_name: "orca", host: &vendor_missing, settings: &settings, now: NOW, asking: None };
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
        let said = world.duty.tick_door_with_host(&world.register, "orca", &host, NOW);
        let lines = host.sent.borrow().iter().filter(|t| t.ends_with(" a-1 (\"lane one\"), a-2")).count();
        assert_eq!((lines, told.load(Ordering::SeqCst)), (sent, sent as u64), "{said:?} {:?}", host.sent.borrow());
    }
    // A login-probe ask while the rest still stands must send the probe without appending helpers or marking them told.
    let world = World::new();
    let _ = fs::remove_file(rest_path(&world.duty.global_dir, SEAT));
    let _ = fs::remove_file(world.duty.global_dir.join(".state/wall-door.json"));
    let told = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&told);
    world.duty.bind_helpers(Arc::new(move |_, _| {
        let count = Arc::clone(&count);
        Some(HelpersOwed { words: "a-1".into(), told: Box::new(move || { count.fetch_add(1, Ordering::SeqCst); }) })
    }));
    let rest_at = NOW - 60.0;
    let _ = crate::wake::rest::mark(&world.duty.global_dir, SEAT, "wall", crate::walldoor::BY, crate::walldoor::ROLE, Some(NOW + 600.0), rest_at).unwrap();
    let host = Heard { draft: "", ..Heard::default() };
    let settings = DutyRecipeSettings { global: &world.duty.global_dir };
    let waker = DutyWaker { duty: &world.duty, register: &world.register, host_name: "orca", host: &host, settings: &settings, now: NOW, asking: None };
    let asked = waker.ask(SEAT, "[fleet wall door] login probe", "wall-door/login-probe", rest_at).unwrap().unwrap();
    assert_eq!(asked.0, "sent", "login probe itself should send: {asked:?}");
    assert_eq!(host.sent.borrow().as_slice(), ["[fleet wall door] login probe"]);
    assert_eq!(told.load(Ordering::SeqCst), 0, "login probe must not mark helpers told");
}

fn run_freeze_ask_case(freeze_dir: &str, entry_frozen: bool, deadman: &str) -> (usize, usize, bool, String, Vec<String>) {
    use crate::walldoor::{FreezerSeam, Seams, Sight, BY, ROLE};
    let world = World::new();
    let global = world.duty.global_dir.clone();
    if freeze_dir != crate::lifecycle::FREEZE_RECORD_DIR {
        fs::write(global.join("settings.json"), json!({"proxy.freeze_record_dir": freeze_dir}).to_string()).unwrap();
    }
    let home = world.root.join("moved-home");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join(".claude.json"), json!({"oauthAccount": {"emailAddress": "now@example.com"}}).to_string()).unwrap();
    let _ = fs::remove_file(rest_path(&global, SEAT));
    let rested = crate::wake::rest::mark(&global, SEAT, "walled", BY, ROLE, Some(NOW + 600.0), NOW - 60.0).unwrap();
    fs::write(global.join(".state/wall-door.json"), json!({SEAT: {"until": NOW + 130_000.0, "since": NOW - 500.0, "rest_at": rested.at, "resume_at": NOW + 300.0,
        "pooled": true, "stopped": false, "frozen": entry_frozen, "was_frozen": !entry_frozen, "hold": "freeze", "home": home, "account": "walled@example.com", "resumed": null, "released": null}}).to_string()).unwrap();
    let freeze = global.join(".state").join(freeze_dir);
    fs::create_dir_all(&freeze).unwrap();
    let record = freeze.join(format!("{SEAT}.json"));
    fs::write(&record, json!({"seat": SEAT, "frozen_at": NOW - 500.0, "until": NOW + 3000.0, "reason": "walled", "deadman": deadman}).to_string()).unwrap();
    let thawed = record.clone();
    let door = Door::new(&global).with_freezer(FreezerSeam {
        freeze: Arc::new(|_, _, _, _| Ok(false)), retained: Arc::new(|_| Ok(false)),
        thaw: Arc::new(move |_, _| { let _ = fs::remove_file(&thawed); Ok(true) }),
    });
    let host = FakeHost::default();
    let settings = DutyRecipeSettings { global: &global };
    let waker = DutyWaker { duty: &world.duty, register: &world.register, host_name: "orca", host: &host, settings: &settings, now: NOW, asking: None };
    let said = RefCell::new(Vec::new());
    let (lanes, tickets) = (|_: &str| (Vec::new(), None), |_: &str| (Some(Vec::new()), None));
    let tell = |_: &str, text: &str, _: &str| said.borrow_mut().push(text.to_owned());
    let seams = Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: None, waker: Some(&waker), quiet: None, tell: &tell, hands: None };
    let at = home.display().to_string();
    let (seat_home, login, served) = (|_: &str| Some(at.clone()), |_: &str| Err("its process started before its home moved".to_owned()), |_: &str, _: f64| None);
    let sight = Sight { home: &seat_home, login: &login, served: &served };
    let mut lines = Vec::new();
    for look in 0..7 { lines.extend(door.tick_for(&seams, NOW + f64::from(look), Some(&sight))); }
    assert!(matches!(crate::wake::read::rest_record(&global, SEAT), crate::wake::Reader::Read(r) if r.ended.is_none()), "{deadman}: only a served turn ends the rest");
    let told = said.borrow().iter().filter(|t| t.starts_with("[ACT]")).count();
    (host.sends.get(), told, record.exists(), world.entry().to_string(), lines)
}

// danger: stuck: a walled seat whose account moved rests until a hand ends it, or a hand's freeze is undone.
#[test]
fn the_door_thaws_its_own_freeze_to_ask_for_the_new_login_and_leaves_a_hands() {
    for (deadman, want_sent, want_told) in [("pid:1:wallfront", 1, 0), ("pid:1:by-hand", 0, 1)] {
        let (sent, told, kept, entry, lines) = run_freeze_ask_case("freeze", true, deadman);
        assert_eq!(sent, want_sent, "{deadman}: {lines:?} {entry}");
        assert_eq!(told, want_told, "{deadman}: {lines:?} {entry}");
        assert_eq!(kept, want_sent == 0, "{deadman}");
    }
}

#[test]
fn thaw_to_ask_reads_configured_freeze_dir_and_thaws_wallfront_refreeze_when_entry_frozen_is_false() {
    // 1. Hand freeze in configured `proxy.freeze_record_dir` must stay untouched.
    let (sent, told, kept, entry, lines) = run_freeze_ask_case("freeze-alt", true, "pid:1:by-hand");
    assert_eq!((sent, told, kept), (0, 1, true), "hand freeze in custom freeze_record_dir must never be thawed: {lines:?} {entry}");

    // 2. Wallfront refreeze on disk while wall-door.json has frozen=false must still be thawed for the proof turn.
    let (sent, told, kept, entry, lines) = run_freeze_ask_case("freeze", false, "pid:2:wallfront");
    assert_eq!((sent, told, kept), (1, 0, false), "wallfront refreeze must be thawed even when entry.frozen is false: {lines:?} {entry}");
}
