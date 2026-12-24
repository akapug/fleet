use super::*;
use crate::host::{Draft, DraftState, HostError, Pane, PaneHost, Start};
use std::fs;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const SEAT: &str = "fence-seat";
const PANE: &str = "term_1";
const S1: &str = "11111111-2222-3333-4444-555555555555";
const S2: &str = "66666666-7777-8888-9999-000000000000";
const ROWS: usize = 40;
const DIALOG_ON_1: &str = "  What do you want to do?\n  \u{276f} 1. Stop and wait for limit to reset\n    2. Upgrade your plan\n";
const DIALOG_ON_2: &str = "  What do you want to do?\n    1. Stop and wait for limit to reset\n  \u{276f} 2. Upgrade your plan\n";
const CLEAR: &str = "\u{276f} \n";

/// The caller's own predicates (autoswitch's rule::dialog_state lives in the planner): option 1 selected, dialog gone.
fn on_option_1(screen: &str) -> bool { screen.contains("\u{276f} 1. Stop and wait") }
fn cleared(screen: &str) -> bool { !screen.contains("Stop and wait") }

#[derive(Default)]
struct Pty {
    screen: String,
    draft: String,
    drafts: std::collections::VecDeque<String>,
    draft_calls: usize,
    last_draft_at: f64,
    on_draft: Option<Arc<dyn Fn(usize) + Send + Sync>>,
    leader: Option<i64>,
    fail: bool,
    writes: Vec<String>,
}

#[derive(Clone)]
struct FakeHost(Arc<Mutex<Pty>>);
impl PaneHost for FakeHost {
    fn name(&self) -> &str { "orca" }
    fn present(&self) -> bool { true }
    fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> {
        Ok(vec![Pane { handle: PANE.into(), alive: true, leader: self.0.lock().unwrap().leader, agent: Some("claude".into()), ..Pane::default() }])
    }
    fn start(&self, _: &Start) -> Result<String, HostError> { panic!("no start") }
    fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok(self.0.lock().unwrap().screen.clone()) }
    fn stop(&self, _: &str) -> Result<(), HostError> { panic!("no stop") }
    /// The box as read now: a queued read first (a person typing between two reads), else the standing draft.
    fn draft(&self, _: &str) -> Option<Draft> {
        let (text, n, hook) = {
            let mut pty = self.0.lock().unwrap();
            pty.draft_calls += 1;
            pty.last_draft_at = crate::record::now_epoch();
            let text = pty.drafts.pop_front().unwrap_or_else(|| pty.draft.clone());
            (text, pty.draft_calls, pty.on_draft.clone())
        };
        if let Some(f) = hook { f(n); }
        Some(Ok((text, DraftState::String)))
    }
    fn send(&self, handle: &str, text: &str, enter: bool) -> Result<(), HostError> {
        let mut pty = self.0.lock().unwrap();
        assert_eq!(handle, PANE);
        pty.writes.push(format!("send {text:?} enter={enter}"));
        if pty.fail { Err(HostError::unreadable("transport dropped after the request left")) } else { Ok(()) }
    }
    fn conditional_send(&self) -> bool { true }
    fn send_fold_input(&self, pane: &str, leader: i64, expected: &str, text: &str, enter: bool) -> Result<bool, HostError> {
        let mut pty = self.0.lock().unwrap();
        if pane != PANE || pty.leader.is_some_and(|l| l != leader) || pty.draft != expected { return Ok(false); }
        pty.writes.push(format!("line {text:?} enter={enter}"));
        if pty.fail { Err(HostError::unreadable("transport dropped after the request left")) } else { Ok(true) }
    }
}

struct World { root: PathBuf, duty: SeatsDuty, pty: Arc<Mutex<Pty>>, census: Arc<Mutex<crate::census::Census>>, walks: Arc<AtomicUsize> }

impl World {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!("fleetd-pane-fence-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let global = root.join("_global");
        let state = global.join("front");
        fs::create_dir_all(state.join("seats")).unwrap();
        fs::create_dir_all(state.join("harness-sessions")).unwrap();
        // The presence gate's two reads, 10 ms apart here (seats.presence_settle_s ships 2 s).
        fs::write(global.join("settings.json"), r#"{"seats.presence_settle_s": 0.01, "seats.submit_settle_s": 0}"#).unwrap();
        let chat = global.join("chat");
        fs::create_dir_all(&chat).unwrap();
        let census = Arc::new(Mutex::new(crate::census::Census::default()));
        let walks = Arc::new(AtomicUsize::new(0));
        let (read, count) = (Arc::clone(&census), Arc::clone(&walks));
        let mut duty = SeatsDuty::new(&global, &state, Some(chat))
            .with_runtime(root.join("proc"), Arc::new(move |_| { count.fetch_add(1, Ordering::SeqCst); read.lock().unwrap().clone() }), Arc::new(|| Ok(vec![])));
        let pty = Arc::new(Mutex::new(Pty { screen: DIALOG_ON_1.into(), leader: Some(4242), ..Pty::default() }));
        let host = FakeHost(Arc::clone(&pty));
        duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(host.clone()) as Box<dyn PaneHost>)));
        let mut record = json!({"seat": SEAT, "harness": "claude-native", "session": S1, "pane_host": "orca", "handle": PANE});
        record::put_map(&duty.register(), SEAT, record.as_object_mut().unwrap()).unwrap();
        let world = World { root, duty, pty, census, walks };
        world.process(4242, 777, S1, 1_797_177_400.5);
        world
    }

    /// [`World::new`] behind the host every production typer gets, which refuses a send at a `seats.blocking_prompts` question.
    fn guarded() -> Self {
        let mut world = World::new();
        let (host, global) = (FakeHost(Arc::clone(&world.pty)), world.duty.global_dir.clone());
        world.duty.host_fn = Some(Arc::new(move |_| {
            let settings = DutyHostSettings { global: &global, state_root: &global };
            Ok(Box::new(crate::host::Typing::over(Box::new(host.clone()), global.clone(), &settings)) as Box<dyn PaneHost>)
        }));
        world
    }

    /// The seat's one main harness process in the pane, and the hook word it filed (a relaunch or a /clear rewrites both).
    fn process(&self, pid: i32, starttime: u64, session: &str, at: f64) {
        let mut census = self.census.lock().unwrap();
        census.rows = vec![crate::census::Row {
            pid, ppid: 1, starttime, comm: "claude".into(), kind: crate::census::Kind::Anthropic, cli: "claude",
            seat: Some(SEAT.into()), home: None, session: Some(session.into()), session_via: Some("harness"), attribution: "env",
            family_env: None, session_shared: false, harness_pid: None, cwd: None, pane: Some(PANE.into()), leader: Some(4242),
            parent_pid: None, headless: false, child: false,
        }];
        census.by_seat.insert(SEAT.into(), vec![pid]);
        let hook = json!({"at": at, "pid": pid, "seat": SEAT, "session": session, "start": starttime.to_string()});
        fs::write(self.duty.state_root.join("harness-sessions").join(format!("{pid}.json")), hook.to_string()).unwrap();
    }

    fn sight(&self) -> PaneBinding {
        let sight = self.duty.pane_sight(SEAT, ROWS).unwrap().unwrap();
        assert_eq!(sight.screen, self.pty.lock().unwrap().screen);
        sight.binding.unwrap_or_else(|| panic!("no binding: {:?}", sight.why))
    }
    fn enter(&self, binding: &PaneBinding) -> Fenced { self.duty.type_if(SEAT, binding, "switch-1", FenceWrite::Enter, ROWS, &on_option_1) }
    fn line(&self, binding: &PaneBinding) -> Fenced { self.duty.type_if(SEAT, binding, "switch-1", FenceWrite::Line("[fleet] continue"), ROWS, &cleared) }
    fn writes(&self) -> Vec<String> { self.pty.lock().unwrap().writes.clone() }
    fn edit(&self, change: impl FnOnce(&mut Map<String, Value>)) {
        let register = self.duty.register();
        let mut record = register.get_map(SEAT).unwrap().unwrap();
        change(&mut record);
        record::put_map(&register, SEAT, &mut record).unwrap();
    }
}
impl Drop for World {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
}

/// A send's answer carries its measured window, in order: owner read, then screen read, then the send's return.
fn sent(answer: &Fenced) {
    let Fenced::Sent(w) = answer else { panic!("want Sent, got {answer:?}") };
    assert!(w.owner_read > 1.7e9 && w.owner_read <= w.screen_read && w.screen_read <= w.send_return, "{w:?}");
    let said = w.say();
    assert!(said.contains("owner read") && said.contains("screen read") && said.contains("send returned"), "{said}");
}

fn refused(answer: &Fenced, words: &str) {
    assert!(matches!(answer, Fenced::Refused(why) if why.contains(words)), "want a refusal naming {words:?}, got {answer:?}");
}

#[test]
fn the_happy_path_types_the_enter_once_and_the_line_once() {
    let world = World::new();
    let binding = world.sight();
    assert_eq!(binding.pane, PANE);
    assert_eq!(binding.session, S1);
    assert_eq!(binding.generation, "proc:4242:777/filed:1797177400.5");
    sent(&world.enter(&binding));
    assert_eq!(world.writes(), vec!["send \"\\r\" enter=false"]);
    world.pty.lock().unwrap().screen = CLEAR.into();
    sent(&world.line(&binding));
    assert_eq!(world.writes(), vec!["send \"\\r\" enter=false".to_owned(), "line \"[fleet] continue\" enter=true".to_owned()]);
    // A sent write is spent: asked again under the same binding and attempt, nothing more is typed.
    refused(&world.line(&binding), FENCE_SPENT);
    world.pty.lock().unwrap().screen = DIALOG_ON_1.into();
    refused(&world.enter(&binding), FENCE_SPENT);
    assert_eq!(world.writes().len(), 2);
}

#[test]
fn a_changed_session_types_nothing() {
    let world = World::new();
    let binding = world.sight();
    world.process(4242, 777, S2, 1_797_177_401.0);
    refused(&world.enter(&binding), "changed since the look");
    assert!(world.writes().is_empty());
}

#[test]
fn a_changed_generation_types_nothing_even_under_the_same_session_name() {
    let world = World::new();
    let binding = world.sight();
    // /clear then /resume of the same conversation inside the same process: the hook word is filed again.
    world.process(4242, 777, S1, 1_797_177_460.25);
    refused(&world.enter(&binding), "changed since the look");
    // A relaunch into the same handle resuming the same session: a new process birth.
    world.process(4243, 901, S1, 1_797_177_400.5);
    refused(&world.enter(&binding), "changed since the look");
    assert!(world.writes().is_empty());
}

#[test]
fn a_hold_types_nothing() {
    let world = World::new();
    let binding = world.sight();
    world.edit(|r| { r.insert("desired_down".into(), json!({"by": "owner"})); });
    refused(&world.enter(&binding), "held");
    world.edit(|r| { r.remove("desired_down"); r.insert("frozen".into(), json!(true)); });
    refused(&world.enter(&binding), "held");
    assert!(world.writes().is_empty());
}

#[test]
fn option_2_selected_types_nothing() {
    let world = World::new();
    let binding = world.sight();
    world.pty.lock().unwrap().screen = DIALOG_ON_2.into();
    refused(&world.enter(&binding), "no longer shows");
    assert!(world.writes().is_empty());
}

#[test]
fn a_non_empty_composer_types_no_line() {
    let world = World::new();
    world.pty.lock().unwrap().screen = CLEAR.into();
    let binding = world.sight();
    world.pty.lock().unwrap().draft = "half a sentence the owner is typing".into();
    refused(&world.line(&binding), HOLDS_TEXT);
    // The dialog still showing refuses the line too.
    world.pty.lock().unwrap().draft = String::new();
    world.pty.lock().unwrap().screen = DIALOG_ON_1.into();
    refused(&world.line(&binding), "no longer shows");
    assert!(world.writes().is_empty());
}

#[test]
fn a_second_send_after_an_unknown_outcome_types_nothing() {
    let world = World::new();
    let binding = world.sight();
    world.pty.lock().unwrap().fail = true;
    assert!(matches!(world.enter(&binding), Fenced::Unknown(..)));
    world.pty.lock().unwrap().fail = false;
    refused(&world.enter(&binding), "(unknown)");
    assert_eq!(world.writes().len(), 1, "the unknown send was attempted once and never replayed");
    // The same for a line.
    world.pty.lock().unwrap().screen = CLEAR.into();
    world.pty.lock().unwrap().fail = true;
    assert!(matches!(world.line(&binding), Fenced::Unknown(..)));
    world.pty.lock().unwrap().fail = false;
    refused(&world.line(&binding), "(unknown)");
    assert_eq!(world.writes().len(), 2);
}

#[test]
fn a_sight_whose_owner_moved_while_the_screen_was_read_binds_nothing() {
    let world = World::new();
    let census = Arc::clone(&world.census);
    let walks = Arc::clone(&world.walks);
    let start = walks.load(Ordering::SeqCst);
    // The first identity read sees S1; the relaunch lands before the second.
    let host = FakeHost(Arc::clone(&world.pty));
    let state_root = world.duty.state_root.clone();
    let mut duty = SeatsDuty::new(&world.duty.global_dir, &state_root, None).with_runtime(world.root.join("proc"), Arc::new(move |_| {
        let mut c = census.lock().unwrap().clone();
        if walks.fetch_add(1, Ordering::SeqCst) > start {
            c.rows[0].starttime = 999;
        }
        c
    }), Arc::new(|| Ok(vec![])));
    duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(host.clone()) as Box<dyn PaneHost>)));
    let sight = duty.pane_sight(SEAT, ROWS).unwrap().unwrap();
    assert!(sight.binding.is_none(), "{sight:?}");
    assert!(sight.why.is_some());
}

#[test]
fn an_owner_at_the_pane_refuses_the_enter_and_the_line_and_claims_nothing() {
    let world = World::new();
    let binding = world.sight();
    // The box changes between the presence gate's two reads: a person is typing in the pane.
    world.pty.lock().unwrap().drafts.extend(["".to_owned(), "h".to_owned()]);
    refused(&world.enter(&binding), FENCE_PRESENT);
    world.pty.lock().unwrap().screen = CLEAR.into();
    world.pty.lock().unwrap().drafts.extend(["".to_owned(), "he".to_owned()]);
    refused(&world.line(&binding), FENCE_PRESENT);
    assert!(world.writes().is_empty());
    // Nothing was claimed: once the owner leaves the pane alone, the same binding and attempt type once each.
    world.pty.lock().unwrap().screen = DIALOG_ON_1.into();
    sent(&world.enter(&binding));
    world.pty.lock().unwrap().screen = CLEAR.into();
    sent(&world.line(&binding));
    assert_eq!(world.writes().len(), 2);
}

#[test]
fn a_screen_that_moved_at_the_last_read_gives_its_claim_back() {
    let world = World::new();
    let binding = world.sight();
    world.pty.lock().unwrap().screen = DIALOG_ON_2.into();
    refused(&world.enter(&binding), "no longer shows");
    world.pty.lock().unwrap().screen = DIALOG_ON_1.into();
    sent(&world.enter(&binding));
    assert_eq!(world.writes().len(), 1);
}

#[test]
fn a_relaunch_started_during_the_presence_settle_refuses_to_type() {
    let world = World::new();
    let binding = world.sight();
    let relaunching = Arc::clone(&world.duty.relaunching);
    world.pty.lock().unwrap().on_draft = Some(Arc::new(move |n| {
        if n == 1 {
            relaunching.lock().unwrap().insert(SEAT.into(), "relaunch".into());
        }
    }));
    refused(&world.enter(&binding), "relaunch");
    assert!(world.writes().is_empty());
    // When a relaunch is already underway before the call, fast-fail without entering the presence settle wait.
    world.pty.lock().unwrap().on_draft = None;
    world.pty.lock().unwrap().draft_calls = 0;
    refused(&world.enter(&binding), "relaunch");
    assert_eq!(world.pty.lock().unwrap().draft_calls, 0);
}

#[test]
fn a_pane_owner_change_during_the_presence_settle_refuses_to_type() {
    let world = World::new();
    let binding = world.sight();
    let census = Arc::clone(&world.census);
    let hook_path = world.duty.state_root.join("harness-sessions").join("4242.json");
    world.pty.lock().unwrap().on_draft = Some(Arc::new(move |n| {
        if n == 1 {
            census.lock().unwrap().rows[0].session = Some(S2.into());
            let hook = json!({"at": 1_797_177_499.0, "pid": 4242, "seat": SEAT, "session": S2, "start": "777"});
            fs::write(&hook_path, hook.to_string()).unwrap();
        }
    }));
    refused(&world.enter(&binding), "changed since the look");
    assert!(world.writes().is_empty());
}

#[test]
fn a_pane_leader_change_during_the_presence_settle_refuses_to_type() {
    let world = World::new();
    let binding = world.sight();
    let pty = Arc::clone(&world.pty);
    world.pty.lock().unwrap().on_draft = Some(Arc::new(move |n| {
        if n == 1 {
            pty.lock().unwrap().leader = Some(9999);
        }
    }));
    refused(&world.enter(&binding), "led by another process");
    assert!(world.writes().is_empty());
}

#[test]
fn owner_read_window_follows_the_presence_settle_and_extreme_settle_does_not_panic() {
    let world = World::new();
    let binding = world.sight();
    let answer = world.enter(&binding);
    sent(&answer);
    let Fenced::Sent(w) = answer else { unreachable!() };
    let last_draft_at = world.pty.lock().unwrap().last_draft_at;
    assert!(w.owner_read >= last_draft_at, "owner_read ({}) must be recorded after presence settle's last draft read ({last_draft_at})", w.owner_read);
    // An extreme settle setting must not panic Duration::from_secs_f64.
    fs::write(world.duty.global_dir.join("settings.json"), r#"{"seats.presence_settle_s": 1e308}"#).unwrap();
    world.pty.lock().unwrap().screen = CLEAR.into();
    sent(&world.line(&binding));
}

/// A pane at its CLI's own question gets no fenced write, and the refusal spends no claim: once the question is
/// gone the same binding and attempt still type the line.
#[test]
fn a_pane_at_its_clis_question_types_nothing_and_keeps_the_line_owed() {
    let world = World::guarded();
    world.pty.lock().unwrap().screen = crate::cliprompt::tests::CLAUDE_ACCOUNT.into();
    let binding = world.sight();
    refused(&world.line(&binding), "This session belongs to another account");
    assert_eq!(world.writes(), Vec::<String>::new());
    world.pty.lock().unwrap().screen = CLEAR.into();
    sent(&world.line(&binding));
    assert_eq!(world.writes().len(), 1);
}

#[test]
fn a_rename_goes_once_between_turns_with_the_title_a_start_gives() {
    let world = World::guarded();
    world.pty.lock().unwrap().screen = CLEAR.into();
    let turn = |opened: f64, ended: f64| {
        let dir = world.root.join("_global/.state/reflex-state").join(S1);
        fs::create_dir_all(&dir).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        fs::write(dir.join("counters.json"), json!({"call-at": now - opened, "turn-opened-at": now - opened, "turn-ended-at": now - ended}).to_string()).unwrap();
    };
    let binding = world.sight();
    let rename = || world.duty.rename_session(SEAT, &binding, ROWS, &cleared);
    turn(5.0, 60.0);
    assert!(rename().is_err(), "a running turn is never typed into");
    assert_eq!(world.writes(), Vec::<String>::new());
    turn(60.0, 20.0);
    world.pty.lock().unwrap().screen = crate::cliprompt::tests::CLAUDE_ACCOUNT.into();
    refused(&rename().unwrap().unwrap(), "This session belongs to another account");
    world.pty.lock().unwrap().screen = CLEAR.into();
    let settings = world.duty.global_dir.join("settings.json");
    let shipped = fs::read_to_string(&settings).unwrap();
    fs::write(&settings, shipped.replace('{', "{\"seats.session_rename\": false, ")).unwrap();
    assert_eq!(rename(), Ok(None));
    fs::write(&settings, shipped).unwrap();
    assert_eq!(world.writes(), Vec::<String>::new());
    sent(&rename().unwrap().unwrap());
    let writes = world.writes();
    assert!(writes.len() == 1 && writes[0].contains(&format!("\"/rename {SEAT}\"")), "{writes:?}");
    refused(&rename().unwrap().unwrap(), FENCE_SPENT);
    world.edit(|record| { record.insert("launch_args".into(), json!(["--name", "its own"])); });
    let record = world.duty.register().get_map(SEAT).unwrap().unwrap();
    assert_eq!(start::session_title(&world.duty.global_dir, SEAT, &record), Ok(Some("its own".into())), "a name the seat's own line gives stands");
    world.edit(|record| { record.insert("harness".into(), json!("vendor-cli")); });
    assert_eq!(rename(), Ok(None), "no vendor CLI is sent a Claude command");
}

/// A SEAT WITH HELPERS GETS ITS NAME: its own turn has ended and its box is free, whatever its helpers do.
#[test]
fn a_rename_goes_to_a_seat_whose_helpers_work_on_after_its_turn() {
    let world = World::guarded();
    world.pty.lock().unwrap().screen = CLEAR.into();
    let home = world.root.join("copied-home");
    fs::create_dir_all(home.join("projects/p")).unwrap();
    world.edit(|record| { record.insert("config_home".into(), json!(home)); });
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let dir = world.root.join("_global/.state/reflex-state").join(S1);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("counters.json"), json!({"call-at": now - 60.0, "turn-opened-at": now - 90.0, "turn-ended-at": now - 20.0, "helper-call-at": now - 2.0}).to_string()).unwrap();
    let binding = world.sight();
    let rename = |stop: &str| {
        let row = json!({"type": "assistant", "timestamp": crate::pytext::epoch_ts(now - 20.0), "message": {"role": "assistant", "stop_reason": stop, "content": [{"type": "text", "text": "x"}]}});
        fs::write(home.join(format!("projects/p/{S1}.jsonl")), format!("{row}\n")).unwrap();
        world.duty.rename_session(SEAT, &binding, ROWS, &cleared)
    };
    assert!(rename("tool_use").is_err(), "its own turn is not over");
    assert_eq!(world.writes(), Vec::<String>::new());
    sent(&rename("end_turn").unwrap().unwrap());
    assert_eq!(world.writes().len(), 1);
}

/// The account question's page with its cursor on `row`, as the caller reads it.
fn cursor_on(row: &'static str) -> impl Fn(&str) -> bool { move |screen| screen.contains(&format!("\u{276f} {row}")) }

/// THE ANSWER'S KEYS: an arrow and the Enter after it go into the very page every line and bare Enter is refused
/// at, each step once per conversation generation.
#[test]
fn an_answers_keys_go_into_the_question_and_each_step_goes_once() {
    let world = World::guarded();
    world.pty.lock().unwrap().screen = crate::cliprompt::tests::CLAUDE_ACCOUNT.into();
    let binding = world.sight();
    let (first, second) = (cursor_on("Exit Claude Code"), cursor_on("Change login"));
    let key = |step: &str, key, expect: &dyn Fn(&str) -> bool| world.duty.type_if(SEAT, &binding, step, FenceWrite::Answer(key), ROWS, expect);
    sent(&key("step-1", AnswerKey::Down, &first));
    assert_eq!(world.writes(), vec!["send \"\\u{1b}[B\" enter=false"]);
    // The step is spent, whichever key is asked for it.
    refused(&key("step-1", AnswerKey::Down, &first), FENCE_SPENT);
    refused(&key("step-1", AnswerKey::Enter, &first), FENCE_SPENT);
    // The next step waits for its own screen: the cursor has not moved, so no Enter goes and the step is still free.
    refused(&key("step-2", AnswerKey::Enter, &second), "no longer shows");
    world.pty.lock().unwrap().screen = crate::cliprompt::tests::CLAUDE_ACCOUNT.replace("\u{276f} Exit", "  Exit").replace("  Change", "\u{276f} Change");
    sent(&key("step-2", AnswerKey::Up, &second));
    sent(&key("step-3", AnswerKey::Enter, &second));
    assert_eq!(world.writes()[1..], ["send \"\\u{1b}[A\" enter=false".to_owned(), "send \"\\r\" enter=false".to_owned()]);
    // A line and the limit dialog's Enter stay refused on the same page, and spend nothing.
    for write in [FenceWrite::Line("[fleet] continue"), FenceWrite::Enter] {
        refused(&world.duty.type_if(SEAT, &binding, "switch-1", write, ROWS, &second), "This session belongs to another account");
    }
    assert_eq!(world.writes().len(), 3);
}

/// The answer's keys keep the fence `Enter` keeps: a person at the pane, a hold, another conversation in it and a page that
/// moved each press nothing and claim nothing; a press the host did not confirm is never pressed again.
#[test]
fn an_answers_key_keeps_every_gate_of_the_fence() {
    let world = World::guarded();
    world.pty.lock().unwrap().screen = crate::cliprompt::tests::CLAUDE_ACCOUNT.into();
    let binding = world.sight();
    let on_exit = cursor_on("Exit Claude Code");
    let down = || world.duty.type_if(SEAT, &binding, "step-1", FenceWrite::Answer(AnswerKey::Down), ROWS, &on_exit);
    world.pty.lock().unwrap().drafts.extend(["".to_owned(), "h".to_owned()]);
    refused(&down(), FENCE_PRESENT);
    world.edit(|r| { r.insert("frozen".into(), json!(true)); });
    refused(&down(), "held");
    world.edit(|r| { r.remove("frozen"); });
    world.process(4242, 777, S2, 1_797_177_401.0);
    refused(&down(), "changed since the look");
    world.process(4242, 777, S1, 1_797_177_400.5);
    world.pty.lock().unwrap().screen = CLEAR.into();
    refused(&down(), "no longer shows");
    assert!(world.writes().is_empty());
    world.pty.lock().unwrap().screen = crate::cliprompt::tests::CLAUDE_ACCOUNT.into();
    world.pty.lock().unwrap().fail = true;
    assert!(matches!(down(), Fenced::Unknown(..)));
    world.pty.lock().unwrap().fail = false;
    refused(&down(), "(unknown)");
    assert_eq!(world.writes().len(), 1);
}

/// danger: stuck: a read-only pane screen peek must never trigger a /proc census walk, while pane_sight keeps its two-read owner fence.
#[test]
fn pane_screen_reads_tail_with_zero_census_walks() {
    let world = World::new();
    world.pty.lock().unwrap().screen = CLEAR.into();
    let before = world.walks.load(Ordering::SeqCst);
    assert_eq!(world.duty.pane_screen(SEAT, ROWS).unwrap().as_deref(), Some(CLEAR));
    assert_eq!(world.walks.load(Ordering::SeqCst) - before, 0, "pane_screen must take 0 census walks");
    let sight_before = world.walks.load(Ordering::SeqCst);
    let _ = world.sight();
    assert_eq!(world.walks.load(Ordering::SeqCst) - sight_before, 2, "pane_sight must keep its before+after census fence");
}
