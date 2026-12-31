use super::*;
use crate::cliprompt::tests::{CLAUDE_BOX, CLAUDE_CHOICE};
use crate::host::{DraftState, HostError, Pane, PaneHost, Start};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const SEAT: &str = "seat-x";
const PANE: &str = "term_1";

#[derive(Default)]
struct Screen { screen: String, held: String, shell: bool, closed: bool, unlisted: bool, unnamed: bool, names_typed: bool, agent: Option<String>, command: Option<String>, sent: Vec<(String, bool)> }

/// The session that leads the fake pane's terminal.
const LEADER: i64 = 4100;

#[derive(Clone)]
struct Fake(Arc<Mutex<Screen>>);
impl PaneHost for Fake {
    fn name(&self) -> &str { "orca" }
    fn present(&self) -> bool { true }
    fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> {
        let s = self.0.lock().unwrap();
        if s.unlisted { return Err(HostError::unreadable("list timed out")); }
        Ok(if s.closed { vec![] } else { vec![Pane { handle: PANE.into(), alive: true, shell: s.shell, agent: s.agent.clone().or_else(|| Some("opencode".into())), command: s.command.clone(), leader: Some(LEADER), ..Pane::default() }] })
    }
    fn start(&self, _: &Start) -> Result<String, HostError> { panic!("no start") }
    fn stop(&self, _: &str) -> Result<(), HostError> { panic!("no stop") }
    fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok(self.0.lock().unwrap().screen.clone()) }
    fn draft(&self, _: &str) -> Option<crate::host::Draft> {
        let s = self.0.lock().unwrap();
        if !s.unnamed { return Some(Ok((s.held.clone(), DraftState::String))); }
        // Orca's way with Claude Code: a draft is named once something is typed, and the grey suggestion is gone by then.
        let typed = s.names_typed && s.sent.last().is_some_and(|(text, enter)| !enter && text == "x");
        Some(Ok(if typed { ("x".to_owned(), DraftState::String) } else { (String::new(), DraftState::Missing) }))
    }
    fn reads_composer(&self) -> bool { true }
    fn send(&self, _: &str, text: &str, enter: bool) -> Result<(), HostError> {
        let mut s = self.0.lock().unwrap();
        s.sent.push((text.to_owned(), enter));
        // The cursor of the question moves as its program draws it.
        if text == "\x1b[B" { s.screen = s.screen.replace("\u{276f} 1.", "  1.").replace("  2. Friday", "\u{276f} 2. Friday"); }
        Ok(())
    }
}

struct World { root: PathBuf, duty: SeatsDuty, at: Arc<Mutex<Screen>> }

impl World {
    fn new(screen: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!("fleetd-pane-press-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let global = root.join("_global");
        let state = global.join("front");
        std::fs::create_dir_all(state.join("seats")).unwrap();
        let mut duty = SeatsDuty::new(&global, &state, None);
        duty.timings.submit_settle_s = Some(0.0);
        duty.proc_root = root.join("proc");
        std::fs::create_dir_all(&duty.proc_root).unwrap();
        let at = Arc::new(Mutex::new(Screen { screen: screen.to_owned(), ..Screen::default() }));
        let (host, dir) = (Fake(Arc::clone(&at)), global);
        duty.host_fn = Some(Arc::new(move |_| {
            let settings = DutyHostSettings { global: &dir, state_root: &dir };
            Ok(Box::new(crate::host::Typing::over(Box::new(host.clone()), dir.clone(), &settings)) as Box<dyn PaneHost>)
        }));
        let mut record = json!({"seat": SEAT, "harness": "vendor-cli", "pane_host": "orca", "handle": PANE});
        record::put_map(&duty.register(), SEAT, record.as_object_mut().unwrap()).unwrap();
        World { root, duty, at }
    }

    fn by(&self, capabilities: Value, mark: &str, press: Press<'_>) -> Result<PressDone, PressRefused> {
        struct Nobody;
        impl fleetd_infra::duty::Roster for Nobody { fn known(&self, _: &str) -> Option<bool> { None } }
        let caller = json!({"name": "sam", "capabilities": capabilities});
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        self.duty.press_in_pane(&Call { op: WORDS_OP, request: &Map::new(), caller: Some(&caller), roster: &Nobody, deadline }, SEAT, mark, press)
    }
    fn press(&self, mark: &str, press: Press<'_>) -> Result<PressDone, PressRefused> { self.by(json!(["seats.manage"]), mark, press) }
    fn code(&self, mark: &str, press: Press<'_>) -> &'static str { self.press(mark, press).map_or_else(|no| no.code, |_| "went") }
    fn mark(&self) -> String { screen_mark(&self.at.lock().unwrap().screen).mark }
    fn sent(&self) -> Vec<(String, bool)> { self.at.lock().unwrap().sent.clone() }
    fn set(&self, change: impl FnOnce(&mut Screen)) { change(&mut self.at.lock().unwrap()) }
}
impl Drop for World {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.root); }
}

fn key(text: &str) -> (String, bool) { (text.to_owned(), false) }
fn line(text: &str) -> (String, bool) { (text.to_owned(), true) }

/// The mark stands through a spinner and more lines, and turns with the question, the list, its chosen line and the kind.
#[test]
fn a_mark_is_of_what_stands_and_not_of_what_scrolls() {
    let mark = |screen: &str| screen_mark(screen).mark;
    let boxed = |above: &str| format!("{above}\n{CLAUDE_BOX}");
    assert_eq!(mark(&boxed("\u{2733} Working (3s)")), mark(&boxed("one line\nanother\n\u{2736} Working (9s)")));
    assert!(screen_mark(&boxed("x")).plain_box);
    let asked = mark(CLAUDE_CHOICE);
    assert!(!screen_mark(CLAUDE_CHOICE).plain_box);
    assert_eq!(asked, mark(&format!("an older line\n\u{2736} a spinner\n{CLAUDE_CHOICE}")));
    for (why, other) in [
        ("other words", CLAUDE_CHOICE.replace("machines", "servers")),
        ("another option", CLAUDE_CHOICE.replace("2. Friday", "2. Sunday")),
        ("the cursor moved", CLAUDE_CHOICE.replace("\u{276f} 1.", "  1.").replace("  2. Friday", "\u{276f} 2. Friday")),
        ("a box", boxed("answered")),
    ] {
        assert_ne!(asked, mark(&other), "{why}");
    }
    // A list the table does not know, numbered and not.
    let list = "Pick a model\n\n\u{276f} 1. small\n  2. large\n";
    assert_eq!(mark(list), mark(&format!("noise\n\n{list}")));
    assert_ne!(mark(list), mark(&list.replace("\u{276f} 1.", "  1.").replace("  2.", "\u{276f} 2.")));
    let plain = "Pick one\n\n\u{276f} stay\n  leave\n";
    assert!(!screen_mark(plain).plain_box);
    assert_ne!(mark(plain), mark(&plain.replace("\u{276f} stay", "  stay").replace("  leave", "\u{276f} leave")));
}

// danger: refusal: his Enter answers a question he never saw.
#[test]
fn enter_up_and_down_under_an_old_mark_do_nothing_and_under_the_right_one_choose() {
    let world = World::new(CLAUDE_CHOICE);
    let old = world.mark();
    world.set(|s| s.screen = s.screen.replace("machines", "servers"));
    for name in ["enter", "up", "down"] { assert_eq!(world.code(&old, Press::Key(name)), "changed", "{name}"); }
    assert_eq!(world.sent(), []);
    let seen = world.mark();
    let moved = world.press(&seen, Press::Key("down")).expect("down goes");
    assert_eq!(moved.mark, world.mark());
    assert_ne!(moved.mark, seen);
    assert_eq!(moved.said, "Down went into the window of seat-x.");
    assert_eq!(["esc-esc", "ctrl+b"].map(crate::host::keys::word), ["Esc Esc", "Ctrl+B"]);
    // A second device that pressed on the first screen.
    assert_eq!(world.code(&seen, Press::Key("enter")), "changed");
    world.press(&moved.mark, Press::Key("enter")).expect("enter goes");
    // The program has drawn nothing yet, and a second Enter finds the same screen.
    assert_eq!(world.code(&moved.mark, Press::Key("enter")), "changed");
    assert_eq!(world.sent(), [key("\x1b[B"), key("\r")]);
}

// danger: refusal: an agent presses keys or types as a person.
#[test]
fn whoever_may_not_manage_the_agent_presses_nothing_and_a_key_off_the_list_is_refused() {
    let world = World::new(CLAUDE_BOX);
    let mark = world.mark();
    for press in [Press::Key("enter"), Press::Line("hello")] {
        assert_eq!(world.by(json!([]), &mark, press).unwrap_err().code, "refused");
    }
    let no = world.press(&mark, Press::Key("left")).unwrap_err();
    assert!(no.code == "bad_key" && no.why.contains("ctrl+b, esc, esc-esc, enter, up, down"), "{no:?}");
    assert_eq!(world.sent(), []);
    // Esc ends a turn: a person may, as in the pane; the verb every agent runs may not.
    world.press("an old mark", Press::Key("esc")).expect("his Esc goes");
    assert_eq!(world.sent(), [key("\x1b")]);
}

// danger: refusal: a line joins a person's half-typed words, or runs as two commands.
#[test]
fn a_line_is_one_line_in_his_own_words_and_never_joins_half_typed_ones() {
    let world = World::new(CLAUDE_BOX);
    let done = world.press("an old mark", Press::Line("  go\u{1b}[2J on\ttoday\u{7} ")).expect("a plain box takes it");
    assert_eq!(done.line.as_deref(), Some("go[2J on today"));
    assert_eq!(world.sent(), [line("go[2J on today")]);
    for broken in ["one\ntwo", "one\rtwo", "one\u{2028}two"] { assert_eq!(world.code(&world.mark(), Press::Line(broken)), "newline", "{broken:?}"); }
    assert_eq!(world.code(&world.mark(), Press::Line(" \u{3} ")), "empty");
    world.set(|s| s.held = "half a thou".to_owned());
    assert_eq!(world.code(&world.mark(), Press::Line("go")), "half_typed");
    assert_eq!(world.sent().len(), 1);
    world.set(|s| s.held.clear());
    let long = "word ".repeat(800);
    for words in [long.trim(), "/compact", "!ls"] {
        assert_eq!(world.press("", Press::Line(words)).map(|done| done.line), Ok(Some(words.to_owned())), "{words:.20}");
    }
}

// danger: refusal: a line typed into a question picks an answer, or into a bare shell runs as a command.
#[test]
fn a_line_waits_for_the_screen_he_saw_and_for_a_window_that_still_holds_the_agent() {
    let world = World::new(CLAUDE_CHOICE);
    assert_eq!(world.code("an old mark", Press::Line("Friday")), "changed");
    // Under the right mark the one typer still holds it at its own program's question.
    assert_ne!(world.code(&world.mark(), Press::Line("Friday")), "went");
    world.set(|s| s.shell = true);
    assert_eq!(world.code(&world.mark(), Press::Line("Friday")), "gone");
    world.set(|s| { s.shell = false; s.closed = true; });
    assert_eq!(world.code(&world.mark(), Press::Key("enter")), "gone");
    assert_eq!(world.sent(), []);
    let mut away = json!({"seat": SEAT, "harness": "vendor-cli", "pane_host": "orca@node-b", "handle": PANE});
    record::put_map(&world.duty.register(), SEAT, away.as_object_mut().unwrap()).unwrap();
    assert_eq!(world.code(&world.mark(), Press::Line("Friday")), "elsewhere");
}

impl World {
    /// A process of the pane's terminal session, in process group `group` while group `front` has the terminal.
    fn process(&self, pid: i32, comm: &str, group: i32, front: i32) {
        let dir = self.root.join("proc").join(pid.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("stat"), format!("{pid} ({comm}) S 1 {group} {LEADER} 34816 {front} {}100 0\n", "0 ".repeat(13))).unwrap();
        std::os::unix::fs::symlink(format!("/usr/bin/{comm}"), dir.join("exe")).unwrap();
    }
}

// danger: refusal: a sentence reaches a shell, which runs it.
/// The window list did not read, or a shell is in front with no program of the agent: the old frame with its box still
/// stands on the screen, and nothing goes in.
#[test]
fn a_list_that_does_not_read_or_a_shell_the_agent_left_takes_nothing() {
    let world = World::new(CLAUDE_BOX);
    let mark = world.mark();
    let both = |world: &World| [world.code(&mark, Press::Line("rm the notes")), world.code(&mark, Press::Key("enter"))];
    world.set(|s| s.unlisted = true);
    let no = world.press(&mark, Press::Line("hello")).unwrap_err();
    assert!(no.why.starts_with("The window list did not read, nothing was typed"), "{no:?}");
    assert_eq!(both(&world), ["refused", "refused"]);
    world.set(|s| { s.unlisted = false; s.command = Some("bash".into()); });
    world.process(4100, "bash", 4100, 4100);
    assert_eq!(both(&world), ["gone", "gone"]);
    // Stopped or in the background while the shell has the terminal.
    world.process(4101, "claude", 4101, 4100);
    assert_eq!(both(&world), ["gone", "gone"]);
    assert_eq!(world.sent(), []);
    // A wrapper runs it: the shell's name is in front, and so is the agent.
    world.process(4102, "claude", 4100, 4100);
    world.press(&mark, Press::Line("hello")).expect("the agent runs under its wrapper");
    assert_eq!(world.sent(), [line("hello")]);
}

// danger: refusal: a person's half line that the host does not name is joined to a press and submitted.
#[test]
fn text_on_the_screen_that_the_host_names_no_draft_for_takes_no_line() {
    let boxed = |held: &str| format!("\u{25cf} Ready.\n\n{rule}\n\u{276f} {held}\n{rule}\n  ? for shortcuts", rule = "\u{2500}".repeat(40));
    let world = World::new(&boxed("half a thou"));
    world.set(|s| (s.unnamed, s.agent) = (true, Some("claude".into())));
    let no = world.press(&world.mark(), Press::Line("my own words")).unwrap_err();
    assert!(no.code == "refused" && no.why.ends_with(crate::host::UNTOLD_BOX), "{no:?}");
    assert!(world.sent().iter().all(|(text, enter)| !enter && text != "my own words"), "{:?}", world.sent());
    // An empty box takes a line, and no key is tried first.
    world.set(|s| { s.screen = boxed(""); s.sent.clear(); });
    world.press(&world.mark(), Press::Line("my own words")).expect("an empty box");
    assert_eq!(world.sent(), [line("my own words")]);
    // A grey suggestion: the host names the one key typed over it, so the line goes.
    world.set(|s| { s.screen = boxed("run the tests again"); s.sent.clear(); s.names_typed = true; });
    world.press(&world.mark(), Press::Line("my own words")).expect("a suggestion is nobody's line");
    assert_eq!(world.sent().last(), Some(&line("my own words")));
}
