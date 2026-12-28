//! Teeth for `fleet seat key <seat> up|down`. Every case runs the real verb through the duty's `cli.run` door, over
//! the guarded host every production typer gets, on a fake pane. No live pane is touched.
use super::*;
use crate::cliprompt::tests::{Menu, CLAUDE_BOX};
use crate::host::{HostError, Pane, PaneHost, Start};
use fleetd_infra::duty::Duty;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const SEAT: &str = "seat-x";
const PANE: &str = "term_1";
const ACCOUNT: &str = "This session belongs to another account";

/// A fake pane: `menu` as its CLI draws it, or `page` of the menu's cursor. The first `lag` reads after a key still show the
/// screen from before it, and `blind` fails every read.
#[derive(Default)]
struct Screen { menu: Menu, page: Option<fn(usize) -> String>, then: Option<fn(usize) -> String>, lag: usize, stale: Vec<String>, blind: bool, reads: usize, on_down: Option<Box<dyn Fn() + Send>>, other_keys: Vec<String> }

impl Screen {
    fn draw(&self) -> String { self.then.filter(|_| self.menu.chose.is_some()).or(self.page).map_or_else(|| self.menu.draw(), |page| page(self.menu.cursor)) }
}

#[derive(Clone)]
struct FakeHost(Arc<Mutex<Screen>>);
impl PaneHost for FakeHost {
    fn name(&self) -> &str { "orca" }
    fn present(&self) -> bool { true }
    fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(vec![]) }
    fn start(&self, _: &Start) -> Result<String, HostError> { panic!("no start") }
    fn stop(&self, _: &str) -> Result<(), HostError> { panic!("no stop") }
    fn tail(&self, handle: &str, _: usize) -> Result<String, HostError> {
        if handle != PANE { return Ok(CLAUDE_BOX.into()); }
        let mut screen = self.0.lock().unwrap();
        screen.reads += 1;
        if screen.blind { return Err(HostError::unreadable("no screen")); }
        Ok(screen.stale.pop().unwrap_or_else(|| screen.draw()))
    }
    fn send(&self, handle: &str, text: &str, enter: bool) -> Result<(), HostError> {
        assert!(!enter, "a key is never a line");
        let mut screen = self.0.lock().unwrap();
        if handle != PANE { screen.other_keys.push(text.to_owned()); return Ok(()); }
        screen.stale = vec![screen.draw(); screen.lag];
        screen.menu.press(text);
        if text == DOWN { if let Some(hook) = screen.on_down.take() { drop(screen); hook(); } }
        Ok(())
    }
}

struct World { root: PathBuf, duty: SeatsDuty, screen: Arc<Mutex<Screen>> }

impl World {
    fn new(screen: Screen) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!("fleetd-seat-key-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let global = root.join("_global");
        let state = global.join("front");
        std::fs::create_dir_all(state.join("seats")).unwrap();
        std::fs::write(global.join("settings.json"), r#"{"seats.submit_settle_s": 0.8, "switchrule.fallback_order": ["seat-x@example.com"]}"#).unwrap();
        let mut duty = SeatsDuty::new(&global, &state, None);
        let screen = Arc::new(Mutex::new(screen));
        let (host, at) = (FakeHost(Arc::clone(&screen)), global);
        duty.host_fn = Some(Arc::new(move |_| {
            let settings = DutyHostSettings { global: &at, state_root: &at };
            Ok(Box::new(crate::host::Typing::over(Box::new(host.clone()), at.clone(), &settings)) as Box<dyn PaneHost>)
        }));
        let mut record = json!({"seat": SEAT, "harness": "claude-native", "pane_host": "orca", "handle": PANE});
        record::put_map(&duty.register(), SEAT, record.as_object_mut().unwrap()).unwrap();
        World { root, duty, screen }
    }

    /// The account question over its three options, the cursor on `cursor`.
    fn account(cursor: usize) -> Self {
        World::new(Screen { menu: Menu { text: ACCOUNT.into(), options: vec!["Exit Claude Code", "Change login", "Copy to seat-x@example.com (Seat X) and continue"], cursor, ..Menu::default() }, ..Screen::default() })
    }

    fn run(&self, words: &[&str], capabilities: Value) -> (i64, String) {
        struct Nobody;
        impl fleetd_infra::duty::Roster for Nobody { fn known(&self, _: &str) -> Option<bool> { None } }
        let request = json!({"words": words});
        let caller = json!({"name": "lead-x", "capabilities": capabilities});
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let answer = self.duty.call(&Call { op: WORDS_OP, request: request.as_object().unwrap(), caller: Some(&caller), roster: &Nobody, deadline }).expect("answered");
        let said = ["lines", "notes"].iter().filter_map(|k| answer[*k].as_array()).flatten().filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
        (answer["rc"].as_i64().unwrap(), said)
    }
    fn key(&self, name: &str) -> (i64, String) { self.run(&["seat", "key", SEAT, name], json!(["seats.manage"])) }
    fn pressed(&self) -> Vec<String> { self.screen.lock().unwrap().menu.keys.clone() }
}
impl Drop for World {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.root); }
}

/// One `down` is one step down, one `up` one step up, each answered with the row the cursor is on now, and no Enter goes with it.
#[test]
fn down_and_up_each_move_the_cursor_one_row_and_name_the_row_it_is_on() {
    let world = World::account(0);
    for (name, row) in [("down", "Change login"), ("up", "Exit Claude Code"), ("down", "Change login"), ("down", "Copy to seat-x@example.com (Seat X) and continue"), ("UP", "Change login")] {
        let (rc, said) = world.key(name);
        assert_eq!(rc, 0, "{said}");
        assert!(said.contains(&format!("typed {name} (3 bytes) into {PANE}")), "{said}");
        assert!(said.contains(ACCOUNT) && said.contains(&format!("the cursor is on {row:?}")), "{name}: {said}");
    }
    assert_eq!(world.pressed(), ["\x1b[B", "\x1b[A", "\x1b[B", "\x1b[B", "\x1b[A"]);
    assert_eq!(world.screen.lock().unwrap().menu.chose, None);
}

#[test]
fn a_key_the_table_does_not_hold_is_refused_and_the_refusal_lists_the_arrows() {
    let world = World::account(0);
    for name in ["left", "down down", "\x1b[B"] {
        let (rc, said) = world.key(name);
        assert_eq!(rc, 2, "{said}");
        assert!(said.contains("is not a key this verb types (ctrl+b, esc, esc-esc, enter, up, down)"), "{said}");
    }
    assert!(world.pressed().is_empty());
}

/// The arrows keep the verb's own gate: a caller that may not manage the seat types nothing.
#[test]
fn an_arrow_from_a_caller_without_seats_manage_types_nothing() {
    let world = World::account(0);
    let (rc, said) = world.run(&["seat", "key", SEAT, "down"], json!([]));
    assert_eq!(rc, 2, "{said}");
    assert!(said.contains("holds no seats.manage"), "{said}");
    assert!(world.pressed().is_empty());
}

/// A screen that has not drawn the key yet is not the answer: it is read again. A cursor that never moves is said to stand.
#[test]
fn the_row_is_read_after_the_redraw_and_a_cursor_that_stands_still_is_said_so() {
    let world = World::account(0);
    world.screen.lock().unwrap().lag = 1;
    let (_, said) = world.key("down");
    assert!(said.contains("the cursor is on \"Change login\"") && !said.contains("before the key"), "{said}");
    world.screen.lock().unwrap().menu.stuck = true;
    let (rc, said) = world.key("down");
    assert_eq!(rc, 0, "{said}");
    assert!(said.contains("the cursor is on \"Change login\", the row it was on before the key"), "{said}");
}

/// Enter's answer names the page it opened, whose cursor is the next thing to choose by.
#[test]
fn an_enter_that_opens_another_page_names_that_pages_row() {
    let world = World::account(2);
    world.screen.lock().unwrap().page = Some(|_| " Copy this session to seat-x@example.com?\n\n   Continue\n \u{276f} Go Back\n\n enter to confirm\n".into());
    let (rc, said) = world.key("enter");
    assert_eq!((rc, world.pressed()), (0, vec!["\r".to_owned()]), "{said}");
    assert!(said.contains("the cursor is on \"Go Back\""), "{said}");
}

/// AN ENTER ON THE COPY ASKS THE RULE: a lead's Enter copied a conversation into an account the owner named nowhere as surely as fleet's own.
// danger: login: a conversation is copied into an account its owner never shared it with, and no undo takes it back.
#[test]
fn enter_on_the_copy_goes_only_between_accounts_the_owner_named() {
    let confirm = |cursor| Menu { text: "Copy this session to seat-x@example.com?".into(), options: vec!["Continue", "Go Back"], cursor, ..Menu::default() };
    let drifted: fn(usize) -> String = |_| format!(" {ACCOUNT}\n\n   Exit Claude Code\n \u{276f} Share with seat-x@example.com\n\n enter to confirm\n");
    for (case, went) in [("copy", true), ("copy-unnamed", false), ("exit-unnamed", true), ("continue", true), ("continue-unnamed", false), ("back-unnamed", true), ("left-unnamed", false),
                         ("never", false), ("order-unread", false), ("drifted", false), ("blind", false), ("no-rows", false)] {
        let world = match case {
            "continue" | "continue-unnamed" => World::new(Screen { menu: confirm(0), ..Screen::default() }),
            "back-unnamed" => World::new(Screen { menu: confirm(1), ..Screen::default() }),
            "exit-unnamed" => World::account(0),
            _ => World::account(2),
        };
        let footer: fn(usize) -> String = |at| {
            let row = |i: usize, text: &str| format!(" {} {text}\n", if i == at { '\u{276f}' } else { ' ' });
            format!(" {ACCOUNT}\n Logged in as seat-x@example.com (Seat X)\n\n{}{}{}\n enter to confirm \u{b7} esc to exit\n", row(0, "Exit Claude Code"), row(1, "Change login"), row(2, "Copy to seat-x@example.com (Seat X) and continue"))
        };
        let again: fn(usize) -> String = |at| {
            let row = |i: usize, text: &str| format!(" {} {text}\n", if i == at { '\u{276f}' } else { ' ' });
            format!(" Copy this session to seat-x@example.com (Seat X)?\n\n{}{}\n enter to confirm \u{b7} esc to cancel\n", row(0, "Continue"), row(1, "Go Back"))
        };
        { let mut screen = world.screen.lock().unwrap(); screen.page = Some(match case { "drifted" => drifted, "continue" | "continue-unnamed" | "back-unnamed" => again, _ => footer }); screen.blind = case == "blind"; }
        let set = |more: Value| std::fs::write(world.root.join("_global/settings.json"), {
            let mut all = json!({"seats.submit_settle_s": 0.8, "switchrule.fallback_order": ["seat-x@example.com"]});
            all.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            all.to_string()
        }).unwrap();
        match case {
            "never" => set(json!({"autoswitch.account_copy_never": ["Seat-X@example.com"]})),
            "order-unread" => set(json!({"switchrule.fallback_order": "seat-x@example.com"})),
            "no-rows" => set(json!({"switchrule.fallback_order": [], "seats.blocking_prompts": []})),
            "left-unnamed" => {
                let left = world.root.join("left");
                std::fs::create_dir_all(&left).unwrap();
                std::fs::write(left.join(".claude.json"), json!({"oauthAccount": {"emailAddress": "left@example.com"}}).to_string()).unwrap();
                let mut record = json!({"seat": SEAT, "harness": "claude-native", "pane_host": "orca", "handle": PANE, "config_home": "/homes/x", "rehomed_from": left});
                record::put_map(&world.duty.register(), SEAT, record.as_object_mut().unwrap()).unwrap();
            }
            _ if case.ends_with("unnamed") => set(json!({"switchrule.fallback_order": []})),
            _ => {}
        }
        let (rc, said) = world.key("enter");
        assert_eq!((rc, world.pressed()), if went { (0, vec!["\r".to_owned()]) } else { (1, vec![]) }, "{case}: {said}");
        assert!(went || said.contains("nothing was typed"), "{case}: {said}");
    }
}

/// TOOTH: a drifted account page whose cursor `seats.blocking_prompts` does not read (a confirm page whose "Go Back" became "Cancel" under shipped defaults, or a drifted choose page while `seats.blocking_prompts` is empty) still fails closed on Enter.
// danger: login: a drifted account page fails open when cliprompt returns no row, letting Enter copy the session into an unnamed account.
#[test]
fn enter_refuses_a_drifted_account_page_even_when_blocking_prompts_returns_no_row() {
    let drifted_confirm: fn(usize) -> String = |_| {
        " Copy this session to secret@example.org?\n\n \u{276f} Continue\n   Cancel\n\n enter to confirm \u{b7} esc to cancel\n".into()
    };
    let drifted_choose: fn(usize) -> String = |_| {
        format!(" {ACCOUNT}\n\n   Exit Claude Code\n \u{276f} Share with secret@example.org\n\n enter to confirm\n")
    };
    let quoted_above_box: fn(usize) -> String = |_| {
        format!(" {ACCOUNT}\n Copy this session to secret@example.org?\n\n{CLAUDE_BOX}")
    };

    // 1. Shipped seats.blocking_prompts does not name "Copy this session to", so cliprompt::cursor returns None.
    let world = World::new(Screen { page: Some(drifted_confirm), ..Screen::default() });
    let (rc, said) = world.key("enter");
    assert_eq!((rc, world.pressed()), (1, Vec::<String>::new()), "drifted confirm must fail closed: {said}");
    assert!(said.contains("nothing was typed"), "drifted confirm: {said}");

    // 2. With seats.blocking_prompts set to [] (documented rollback), a drifted choose page has row=None too.
    let world = World::new(Screen { page: Some(drifted_choose), ..Screen::default() });
    std::fs::write(
        world.root.join("_global/settings.json"),
        json!({"seats.submit_settle_s": 0.8, "switchrule.fallback_order": [], "seats.blocking_prompts": []}).to_string(),
    ).unwrap();
    let (rc, said) = world.key("enter");
    assert_eq!((rc, world.pressed()), (1, Vec::<String>::new()), "drifted choose with empty blocking_prompts must fail closed: {said}");
    assert!(said.contains("nothing was typed"), "drifted choose: {said}");

    // 3. A heading quoted earlier in scrollback above Claude's live input box is not an active account page.
    let world = World::new(Screen { page: Some(quoted_above_box), ..Screen::default() });
    let (rc, said) = world.key("enter");
    assert_eq!((rc, world.pressed()), (0, vec!["\r".to_owned()]), "quoted heading above live input box must allow enter: {said}");
}

/// A row of the table may name an option, not a heading (Claude Code's "Go Back", grok's "Yes, proceed"): the cursor may stand
/// on that very row or above it.
#[test]
fn a_question_that_is_itself_an_option_reads_the_cursor_anywhere_in_its_menu() {
    let copy = Menu { text: "Copy this session to seat-x@example.com?".into(), options: vec!["Continue", "Go Back"], cursor: 1, ..Menu::default() };
    let world = World::new(Screen { menu: copy, ..Screen::default() });
    assert!(world.key("up").1.contains("the cursor is on \"Continue\""));
    assert!(world.key("down").1.contains("the cursor is on \"Go Back\""));

    fn grok(cursor: usize) -> String {
        let mark = |at| if at == cursor { '\u{25cf}' } else { '\u{25cb}' };
        format!(" \u{2503} \u{203a} Run a command\u{2026}\n \u{2503} 1 ({}) Yes, always\n \u{2503} 2 ({}) Yes, proceed\n \u{2503} 3 ({}) No\n 1/4:select\n", mark(0), mark(1), mark(2))
    }
    let menu = Menu { options: vec!["Yes, always", "Yes, proceed", "No"], cursor: 1, ..Menu::default() };
    let world = World::new(Screen { menu, page: Some(grok), ..Screen::default() });
    for (name, row) in [("up", "Yes, always"), ("down", "Yes, proceed"), ("down", "No")] {
        let (_, said) = world.key(name);
        assert!(said.contains(&format!("the cursor is on {row:?}")), "{name}: {said}");
    }
}

/// A cursor that cannot be read is UNKNOWN with why, never a guessed row; the key itself went.
#[test]
fn a_cursor_that_cannot_be_read_is_unknown() {
    let two: fn(usize) -> String = |_| format!(" {ACCOUNT}\n\n \u{276f} Exit Claude Code\n \u{276f} Change login\n");
    let clear: fn(usize) -> String = |_| CLAUDE_BOX.into();
    for (page, blind, why) in [(Some(two), false, "2 cursors"), (None, true, "did not read"), (Some(clear), false, "no seats.blocking_prompts question")] {
        let world = World::account(0);
        { let mut screen = world.screen.lock().unwrap(); screen.page = page; screen.blind = blind; }
        let (rc, said) = world.key("down");
        assert_eq!((rc, world.pressed()), (0, vec!["\x1b[B".to_owned()]), "{said}");
        assert!(said.contains("UNKNOWN") && said.contains(why), "{why}: {said}");
    }
    // A key with no menu to choose from says no more than that it was typed.
    let world = World::new(Screen { page: Some(clear), ..Screen::default() });
    let (rc, said) = world.key("ctrl+b");
    assert_eq!((rc, said.lines().count()), (0, 1), "{said}");
}

/// TOOTH: grok's weekly-limit page sells credits, its Enter submits, and no option is marked until an arrow is
/// pressed. Enter went in while the verb's own answer said the cursor's row was UNKNOWN. It is typed only once the
/// row reads.
#[test]
fn enter_is_not_typed_while_where_it_would_land_is_unknown() {
    fn limit(cursor: usize) -> String {
        let mark = |at: usize| if at + 1 == cursor { '\u{25cf}' } else { '\u{25cb}' };
        format!(" \u{2503}  Weekly usage limit reached. It resets in 2 days.\n \u{2503}\n \u{2503}  Buy credits to keep going now, or upgrade your plan\n \u{2503}  for more weekly usage.\n \u{2503}\n \u{2503}  1 ({}) Buy Credits   example.com/billing\n \u{2503}  2 ({}) Upgrade Plan\n \u{2503}\n \u{2503}  Enter:submit\n", mark(0), mark(1))
    }
    let menu = Menu { options: vec!["none marked", "Buy Credits", "Upgrade Plan"], ..Menu::default() };
    let world = World::new(Screen { menu, page: Some(limit), ..Screen::default() });
    let (rc, said) = world.key("enter");
    assert_eq!((rc, world.pressed()), (1, Vec::<String>::new()), "{said}");
    assert!(said.contains("Buy credits to keep going now") && said.contains("UNKNOWN") && said.contains("nothing was typed"), "{said}");
    assert!(world.key("down").1.contains("the cursor is on \"Buy Credits"), "an arrow still goes, and names the row");
    let (rc, said) = world.key("enter");
    assert_eq!((rc, world.pressed()), (0, vec!["\x1b[B".to_owned(), "\r".to_owned()]), "{said}");
}

/// RED: `fleet seat key --help` lists esc, and the verb refused it on the one page where it is the way back: Claude
/// Code's exit dialog, a seats.blocking_prompts question, where no turn runs. One esc goes in there (the
/// turn-ending rule, crate::host::keys::refused_here); off a question, and esc-esc anywhere, the rule refuses it
/// and says which, with nothing typed.
#[test]
fn esc_dismisses_a_clis_own_question_and_the_turn_ending_rule_refuses_it_elsewhere() {
    let dialog = Menu { text: "Background work is running\n\n The following will stop when you exit:\n   \u{b7} 1 shell".into(), options: vec!["Exit and stop tasks", "Move to background and exit"], ..Menu::default() };
    let world = World::new(Screen { menu: dialog, ..Screen::default() });
    let (rc, said) = world.key("esc-esc");
    assert_eq!((rc, world.pressed()), (1, Vec::<String>::new()), "{said}");
    assert!(said.contains("interrupt note door") && said.contains("Background work is running"), "{said}");
    let (rc, said) = world.key("ESC");
    assert_eq!((rc, world.pressed()), (0, vec!["\x1b".to_owned()]), "{said}");
    assert!(said.contains("typed ESC (1 byte) into term_1"), "{said}");
    let world = World::new(Screen { page: Some(|_| CLAUDE_BOX.into()), ..Screen::default() });
    let (rc, said) = world.key("esc");
    assert_eq!((rc, world.pressed()), (1, Vec::<String>::new()), "{said}");
    assert!(said.contains("interrupt note door") && said.contains("no such question shows"), "{said}");
    // One esc goes in; esc-esc and Enter do not.
    use crate::cliprompt::tests::HelperPane;
    for page in [(|_| HelperPane::finished()) as fn(usize) -> String, |_| HelperPane::running(), |_| HelperPane::list()] {
        let world = World::new(Screen { page: Some(page), ..Screen::default() });
        for key in ["esc-esc", "enter", "x"] { assert_ne!(world.key(key).0, 0, "{key}"); }
        assert_eq!(world.pressed(), Vec::<String>::new());
        let (rc, said) = world.key("esc");
        assert_eq!((rc, world.pressed()), (0, vec!["\x1b".to_owned()]), "{said}");
        assert!(said.contains("stands in a helper's page"), "{said}");
    }
}

/// One table: the verb's usage names every key it holds, and the seat help every key the verb types.
#[test]
fn the_help_texts_name_every_key_of_the_table() {
    let world = World::account(0);
    let names: Vec<&str> = crate::host::keys::KEYS.iter().map(|(name, _)| *name).collect();
    assert!(names.contains(&"up") && names.contains(&"down"), "{names:?}");
    let (_, usage) = world.run(&["seat", "key", "--help"], json!([]));
    assert_eq!(usage.matches(&names.join("|")).count(), 2, "{usage}");
    let (_, help) = world.run(&["seat", "--help"], json!([]));
    let typed: Vec<&str> = names.into_iter().filter(|name| !crate::host::keys::is_turn_ending(name)).collect();
    assert!(help.contains(&format!("key <seat> [{}]", typed.join("|"))), "{help}");
}

/// Claude Code's question as it is drawn with the cursor on option `at`.
fn day(at: usize) -> String {
    let screen = crate::cliprompt::tests::CLAUDE_CHOICE.replace('\u{276f}', " ");
    let row = ["  1. ", "  2. ", "  3. ", "  4. "][at];
    screen.replacen(row, &row.replacen("  ", "\u{276f} ", 1), 1)
}
fn permission(at: usize) -> String {
    let screen = crate::cliprompt::tests::CLAUDE_PERMISSION.to_owned();
    if at == 0 { screen } else { screen.replace("\u{276f} 1.", "  1.").replace("   2. No", " \u{276f} 2. No") }
}
fn boxed(_: usize) -> String { CLAUDE_BOX.into() }

impl World {
    /// `page` stands in the pane, the sensor has read it, and the console drew it: the id its buttons carry.
    fn asks(page: fn(usize) -> String) -> (World, String) {
        let world = World::new(Screen { menu: Menu { options: vec!["1", "2", "3", "4"], ..Menu::default() }, page: Some(page), then: Some(boxed), ..Screen::default() });
        let rows = crate::cliprompt::guarding(&DutyHostSettings { global: &world.duty.global_dir, state_root: &world.duty.state_root });
        let screen = page(0);
        let prompt = crate::cliprompt::asking(&screen, &rows).expect("a question");
        let question = crate::healthtick::PaneQuestion { seat: SEAT.into(), words: crate::cliprompt::asks(&screen, prompt), since: 1.0, choices: crate::cliprompt::choices(&screen, prompt) };
        let id = question.id();
        world.duty.hold_health(crate::healthtick::Held::asking(question));
        (world, id)
    }
    fn choose(&self, id: &str, choice: &str, capabilities: Value) -> Result<String, String> {
        struct Nobody;
        impl fleetd_infra::duty::Roster for Nobody { fn known(&self, _: &str) -> Option<bool> { None } }
        let caller = json!({"name": "sam", "capabilities": capabilities});
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        self.duty.choose_in_pane(&Call { op: WORDS_OP, request: &Map::new(), caller: Some(&caller), roster: &Nobody, deadline }, SEAT, id, choice)
    }
}

const DOWN: &str = "\x1b[B";
const ENTER: &str = "\r";

// danger: refusal: a second press answers the agent's next question for him.
#[test]
fn his_choice_in_a_pane_takes_one_enter_whoever_else_presses() {
    let manage = || json!(["seats.manage"]);
    let (world, id) = World::asks(permission);
    assert_eq!(world.choose(&id, "No", manage()), Ok("seat-x has your answer: No.".to_owned()));
    assert_eq!(world.pressed(), [DOWN, ENTER]);

    let (world, id) = World::asks(day);
    // The CLI draws nothing new for a while, so the second finds the same screen.
    world.screen.lock().unwrap().then = Some(|_| day(1));
    let said: Vec<_> = std::thread::scope(|s| { let two = [0, 1].map(|_| s.spawn(|| world.choose(&id, "Friday", manage()))); two.map(|t| t.join().unwrap()).into() });
    assert_eq!(world.pressed(), [DOWN, ENTER], "{said:?}");
    assert_eq!(said.iter().filter(|s| **s == Err("This was answered already. Nothing more was typed.".to_owned())).count(), 1, "{said:?}");
    assert!(world.duty.pane_questions().unwrap().waiting.is_empty(), "it leaves the page at once");
}

// danger: refusal: his press answers a question he never saw.
/// The pane is read again at the press and at every key: unless it still asks the same words over the same options, Enter
/// never goes in. An option the page did not offer, another id and a caller who may not type there press nothing.
#[test]
fn a_choice_for_a_question_that_changed_or_from_no_one_who_may_is_not_made() {
    let manage = || json!(["seats.manage"]);
    let changed = Err("The question has changed. Nothing was chosen.".to_owned());
    for (why, now, keys) in [
        ("other words", (|at| day(at).replace("machines", "servers")) as fn(usize) -> String, &[][..]),
        ("another option", |at| day(at).replace("  3. Type", "  3. Sunday\n  4. Type").replace("  4. Chat", "  5. Chat"), &[]),
        ("the same options in another order", |at| day(at).replace("Thursday", "X").replace("Friday", "Thursday").replace("X", "Friday"), &[]),
        ("what an option says of itself", |at| day(at).replace("One more day", "No more days"), &[]),
        ("answered in the window", boxed, &[]),
        ("another question while the cursor was moving", |at| if at == 0 { day(0) } else { day(at).replace("machines", "servers") }, &[DOWN]),
    ] {
        let (world, id) = World::asks(day);
        world.screen.lock().unwrap().page = Some(now);
        assert_eq!(world.choose(&id, "Friday", manage()), changed, "{why}");
        assert_eq!(world.pressed(), keys, "{why}");
    }
    let (world, id) = World::asks(day);
    assert_eq!(world.choose(&id, "Type something.", manage()), changed);
    assert_eq!(world.choose("0", "Friday", manage()), changed);
    let said = world.choose(&id, "Thursday (Recommended)", json!([])).unwrap_err();
    assert!(said.contains("holds no seats.manage") && !said.contains("It is not known"), "{said}");
    assert_eq!(world.duty.pane_questions().unwrap().waiting.len(), 1, "denied press on option 1 must not hide or poison the question");
    assert_eq!(world.choose(&id, "Thursday (Recommended)", manage()), Ok("seat-x has your answer: Thursday (Recommended).".to_owned()));
    assert_eq!(world.pressed(), [ENTER]);

    // A handle rebind while the cursor moves must stop before Enter and never type into the new pane.
    let (world, id) = World::asks(day);
    let reg = world.duty.register();
    world.screen.lock().unwrap().on_down = Some(Box::new(move || {
        let mut rec = json!({"seat": SEAT, "harness": "claude-native", "pane_host": "orca", "handle": "term_2"});
        record::put_map(&reg, SEAT, rec.as_object_mut().unwrap()).unwrap();
    }));
    assert_eq!(world.choose(&id, "Friday", manage()), changed);
    assert!(world.screen.lock().unwrap().other_keys.is_empty(), "Enter must not land in rebound pane");

    let (world, id) = World::asks(day);
    world.screen.lock().unwrap().blind = true;
    assert_eq!(world.choose(&id, "Friday", manage()), Err("Its window did not read. Nothing was chosen.".to_owned()));
    assert_eq!(world.pressed(), Vec::<String>::new());
}

// danger: money: agy's quota limit page opens with the cursor on "> Add AI credits", so typing or pressing ANY key on it can buy credits.
#[test]
fn agy_limit_page_refuses_typing_and_every_key_with_zero_keys_pressed() {
    let agy_page: fn(usize) -> String = |_| crate::cliprompt::tests::AGY_LIMIT_PAGE.to_owned();
    for empty_table in [false, true] {
        let world = World::new(Screen { page: Some(agy_page), ..Screen::default() });
        if empty_table {
            std::fs::write(
                world.root.join("_global/settings.json"),
                json!({"seats.submit_settle_s": 0.8, "seats.blocking_prompts": []}).to_string(),
            ).unwrap();
        }
        // Typing into the pane via the guarded host (Typing::send) is refused with zero keys sent.
        let host = (world.duty.host_fn.as_ref().unwrap())(Some("orca")).unwrap();
        let typed = host.send(PANE, "continue", true);
        assert!(typed.as_ref().is_err_and(|e| e.code() == Some(crate::cliprompt::ASKING)), "empty_table={empty_table}: send must refuse with ASKING: {typed:?}");
        assert!(world.pressed().is_empty(), "empty_table={empty_table}: send pressed keys: {:?}", world.pressed());
        // Direct host.answer is also refused with zero keys sent.
        let answered = host.answer(PANE, "\r");
        assert!(answered.is_err(), "empty_table={empty_table}: host.answer must refuse on agy limit page");
        assert!(world.pressed().is_empty(), "empty_table={empty_table}: answer pressed keys: {:?}", world.pressed());
        // `fleet seat key` refuses every key (enter, esc, down, up) with zero keys sent.
        for key in ["enter", "esc", "down", "up"] {
            let (rc, said) = world.key(key);
            assert_eq!(rc, 1, "empty_table={empty_table} key={key}: must be refused: {said}");
            assert!(world.pressed().is_empty(), "empty_table={empty_table} key={key}: pressed {:?}", world.pressed());
        }
    }
}
