//! Red-first behavioral tests for `chat-delivery` quiet proof and fast path:
//! - On a quiet seat, `chat_delivery.ts` takes the fast path without deferring into `boundary::pass`
//!   or rewriting `<global>/.state/rulehost/chat-delivery/<hash>.json` on every `PostToolUse` / `PostToolUseFailure`.
//! - Any new row in ANY watched room (DM, primary, home, main, standing, or rotated room) immediately
//!   breaks `quiet` and delivers the row.
//! - Partial room rotation NEVER false-quiets while an unread rotated room has not yet been swept.
//! - Coalesce-held FYI rows bound `quiet.valid_until` to the ripen instant so delivery is never delayed by QUIET_TTL_S.

use super::*;
use crate::duty::{HooksDuty, HooksDutyConfig};
use fleetd_chat::boundary::{self, Ask, Outcome};
use fleetd_chat::cursor::{self, Anchor};
use fleetd_infra::duty::{Call as DutyCall, Duty, Refusal, Roster, SETTLE};
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicU64 = AtomicU64::new(1);

const SEAT: &str = "alice";
const SESSION: &str = "sess-d6-quiet-1";

struct NoRoster;
impl Roster for NoRoster {
    fn known(&self, _name: &str) -> Option<bool> {
        None
    }
}

struct Estate {
    root: PathBuf,
    store: ChatStore,
}

impl Drop for Estate {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct CountingChatSeam {
    store: ChatStore,
    pass_calls: Arc<AtomicUsize>,
}

impl ChatBoundary for CountingChatSeam {
    fn chat_dir(&self) -> &Path {
        &self.store.chat_dir
    }

    fn state_root(&self) -> Option<&Path> {
        Some(&self.store.global_dir)
    }

    fn seen(&self, seat: &str) -> PathBuf {
        boundary::seen_path(&self.store, seat)
    }

    fn pass(&self, ask: &BoundaryAsk<'_>) -> BoundaryPass {
        self.pass_calls.fetch_add(1, Ordering::SeqCst);
        let primary = ask
            .cwd
            .and_then(|cwd| fleetd_chat::readop::room_of(&self.store.global_dir, cwd))
            .unwrap_or_else(|| "main".to_string());
        let pass = boundary::pass_on(
            &self.store,
            None,
            None,
            &Ask {
                seat: ask.seat,
                session: ask.session,
                primary: &primary,
                sidechain: ask.sidechain,
                helper_to: ask.helper_to,
             owner_opened: false},
            ask.resting,
            ask.stamps,
        );
        BoundaryPass {
            outcome: match pass.outcome {
                Outcome::Said(line) => BoundaryOutcome::Said(line),
                Outcome::Quiet => BoundaryOutcome::Quiet,
                Outcome::Defer(cause) => BoundaryOutcome::Defer(cause),
            },
            seen: pass.seen,
            moves: pass.moves,
            quiet_until: pass.quiet_until,
        }
    }

    fn spend(&self, moves: &[Value]) -> Result<(), String> {
        boundary::spend(&self.store, moves)
    }
}

fn shipped_rules_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("rules")
        .canonicalize()
        .expect("shipped rules/ directory")
}

fn estate(label: &str, settings: Value) -> Estate {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("g5-d6-quiet-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let chat_dir = root.join("chat");
    let store = ChatStore::new(&chat_dir, &root);
    store.ensure_dirs().unwrap();
    fs::create_dir_all(chat_dir.join("dm")).unwrap();
    fs::write(
        chat_dir.join(".roster.json"),
        json!({
            SEAT: { "session": SESSION, "home_room": "ops" },
            "bob": {},
        })
        .to_string(),
    )
    .unwrap();
    fs::write(root.join("settings.json"), settings.to_string()).unwrap();
    Estate { root, store }
}

fn open_duty(e: &Estate) -> (HooksDuty, Arc<AtomicUsize>) {
    let rules_dir = e.root.join("_rules");
    fs::create_dir_all(&rules_dir).unwrap();
    fs::copy(shipped_rules_dir().join("chat_delivery.ts"), rules_dir.join("chat_delivery.ts")).unwrap();
    let pass_calls = Arc::new(AtomicUsize::new(0));
    let mut chain = crate::rulewall::chain(&e.root);
    chain.rules_dir = Some(rules_dir);
    chain.rungs = vec!["chat-delivery".into()];
    // Antigravity's census: the conversation "helper" was spawned by one, every other was opened in a pane.
    chain.external_facts.push((
        crate::helper::PARENT_FACT.into(),
        Arc::new(|_, call| Ok(json!({"parent": (call["session_id"] == "helper").then_some("main")}))),
    ));
    chain.environ.insert("HOME".into(), e.root.to_string_lossy().into_owned());
    chain.environ.insert("FLEET_CHAT_NAME".into(), SEAT.into());
    chain.environ.insert("FLEET_CHAT_DIR".into(), e.store.chat_dir.to_string_lossy().into_owned());
    chain.chat = Some(ChatSeam(Arc::new(CountingChatSeam {
        store: e.store.clone(),
        pass_calls: Arc::clone(&pass_calls),
    })));
    (HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap(), pass_calls)
}

fn hook_post(duty: &HooksDuty, e: &Estate, event: &str, tool_use_id: &str) -> Result<Value, Refusal> {
    hook_post_of(duty, e, event, tool_use_id, "")
}

/// [`hook_post`] from a CLI whose environment names it as `harness`.
fn hook_post_of(duty: &HooksDuty, e: &Estate, event: &str, tool_use_id: &str, harness: &str) -> Result<Value, Refusal> {
    let mut req = Map::new();
    req.insert("event".into(), json!(event));
    req.insert(
        "payload".into(),
        json!({
            "hook_event_name": event,
            "session_id": SESSION,
            "cwd": e.root.to_string_lossy(),
            "tool_name": "Bash",
            "tool_use_id": tool_use_id,
            "tool_input": { "command": "true" },
            "tool_response": { "stdout": "", "stderr": "" },
        }),
    );
    if tool_use_id.is_empty() {
        req["payload"].as_object_mut().unwrap().remove("tool_use_id");
    }
    req.insert(
        "env".into(),
        json!({
            "HOME": e.root.to_string_lossy(),
            "FLEET_CHAT_NAME": SEAT,
            "FLEET_CHAT_DIR": e.store.chat_dir.to_string_lossy(),
            "FLEET_AGENT_HARNESS": harness,
        }),
    );
    duty.call(&DutyCall {
        op: "hook.policy",
        request: &req,
        caller: None,
        roster: &NoRoster,
        deadline: Instant::now() + Duration::from_secs(10),
    })
}

fn settle(duty: &HooksDuty, ans: &Value) {
    if let Some(tok) = ans.get(SETTLE).and_then(Value::as_str) {
        duty.settled(tok, true);
    }
}

fn additional_context(ans: &Value) -> Option<String> {
    let action = ans.get("action").and_then(Value::as_str)?;
    if action.is_empty() {
        return None;
    }
    let doc: Value = serde_json::from_str(action).ok()?;
    doc.get("hookSpecificOutput")?
        .get("additionalContext")?
        .as_str()
        .map(str::to_string)
}

fn append_row(store: &ChatStore, room: &str, from: &str, text: &str, id: &str, dm: Option<&str>) {
    let path = store.room_path(room);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let ts = fleetd_infra::time::UtcTimestamp::now().unwrap().format_utc_seconds();
    let mut row = Map::new();
    row.insert("ts".into(), json!(ts));
    row.insert("from".into(), json!(from));
    row.insert("text".into(), json!(text));
    row.insert("id".into(), json!(id));
    if let Some(target) = dm {
        row.insert("dm".into(), json!(target));
    }
    let mut line = serde_json::to_vec(&Value::Object(row)).unwrap();
    line.push(b'\n');
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&line)
        .unwrap();
}

fn init_empty_room_at_eof(store: &ChatStore, room: &str) {
    let path = store.room_path(room);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    if !path.exists() {
        fs::write(&path, b"").unwrap();
    }
    let st = fs::metadata(&path).unwrap();
    let at = cursor::state(st.dev(), st.ino(), st.size(), None, None, true, 0, Anchor::Start);
    let _held = cursor::moving(store, room, SEAT, Some(SESSION)).unwrap();
    cursor::commit(store, room, SEAT, Some(SESSION), Some(at.clone()), Some(at)).unwrap();
}

fn set_cursors_at(store: &ChatStore, room: &str, off: u64) {
    let st = fs::metadata(store.room_path(room)).unwrap();
    let at = cursor::state(st.dev(), st.ino(), off, None, None, true, 0, Anchor::Start);
    let _held = cursor::moving(store, room, SEAT, Some(SESSION)).unwrap();
    cursor::commit(store, room, SEAT, Some(SESSION), Some(at.clone()), Some(at)).unwrap();
}

fn read_entry(root: &Path) -> Value {
    let path = entry_path(root, SESSION);
    serde_json::from_str(&fs::read_to_string(path).expect("chat-delivery entry must exist")).unwrap()
}

/// The seat's Devin record and session store: `call-main` on the main chain, `call-sub` a subagent's, `call-first` another's first.
fn devin_store(e: &Estate) {
    let mut record = json!({"seat": SEAT, "harness": "vendor-cli", "cli": "devin", "agent_cmd": format!("env XDG_DATA_HOME={} devin", e.root.display())})
        .as_object().cloned().unwrap();
    let seats = crate::hubcost::trap_root(&e.root).join("seats"); // the front's register, where the hooks read a record
    fs::create_dir_all(&seats).unwrap();
    fleetd_seats::record::put_map(&fleetd_seats::record::Register::new(seats, e.root.join("seats")), SEAT, &mut record).unwrap();
    fs::create_dir_all(e.root.join("devin/cli")).unwrap();
    let con = rusqlite::Connection::open(e.root.join(fleetd_seats::devinstore::STORE)).unwrap();
    con.execute_batch(&format!(r#"create table sessions (id text, main_chain_id integer);
            create table message_nodes (session_id text, node_id integer, parent_node_id integer, chat_message text, unique (session_id, node_id));
            create table subagent_heads (session_id text, agent_id text, chain_node_id integer, updated_at integer);
            insert into sessions values ('{SESSION}', 1);
            insert into message_nodes values ('{SESSION}', 1, null, '{{}}'), ('{SESSION}', 2, null, '{{}}'),
              ('{SESSION}', 3, 2, '{{"tool_calls":[{{"id":"call-sub"}}]}}'), ('{SESSION}', 4, 1, '{{"tool_calls":[{{"id":"call-main"}}]}}'),
              ('{SESSION}', 5, null, '{{}}'), ('{SESSION}', 6, 5, '{{"tool_calls":[{{"id":"call-first"}}]}}');
            insert into subagent_heads values ('{SESSION}', 'ag1', 2, 100);"#)).unwrap();
}

/// Its rows were said at the subagent's tool calls ("that's for my parent seat") and spent there.
// danger: reached-people: a message to a Devin seat is spent at a helper, and the seat never hears it
#[test]
fn a_devin_subagents_call_leaves_the_seats_rows_for_the_main_agent() {
    for (tag, event) in [("devin-subagent", "devin:PostToolUse"), ("devin-subagent-copy", "PostToolUse")] {
        let e = estate(tag, json!({"chat.wake_coalesce_s": 0}));
        for r in ["main", "ops", &dm_room(SEAT)] {
            init_empty_room_at_eof(&e.store, r);
        }
        devin_store(&e);
        append_row(&e.store, &dm_room(SEAT), "bob", "are you there", "aaaabbbbcccc", Some(SEAT));
        let (duty, _) = open_duty(&e);
        let call = |id: &str| {
            let answer = hook_post_of(&duty, &e, event, id, "devin").unwrap();
            settle(&duty, &answer);
            additional_context(&answer).unwrap_or_default()
        };
        // A subagent's first call, before its head is written, then a later one's.
        assert_eq!(call("call-first"), "", "{event}: a subagent's first call is told none of the seat's rows");
        assert_eq!(call("call-sub"), "", "{event}: the subagent is told none of the seat's rows");
        let said = call("call-main");
        assert!(said.contains("are you there"), "{event}: the main agent's next call says the row: {said:?}");
    }
}

// danger: reached-people: a message to an Antigravity seat is spent at a helper, and the seat never hears it
#[test]
fn an_agy_subagents_later_call_leaves_the_seats_rows_for_the_seat() {
    let e = estate("agy-subagent", json!({"chat.wake_coalesce_s": 0}));
    for r in ["main", "ops", &dm_room(SEAT)] {
        init_empty_room_at_eof(&e.store, r);
    }
    append_row(&e.store, &dm_room(SEAT), "bob", "are you there", "aaaabbbbcccc", Some(SEAT));
    let (duty, _) = open_duty(&e);
    let env = json!({"HOME": e.root.to_string_lossy(), "FLEET_CHAT_NAME": SEAT, "FLEET_CHAT_SESSION": SESSION,
                     "FLEET_CHAT_DIR": e.store.chat_dir.to_string_lossy()});
    let call = |conversation: &str, event: &str, mut payload: Value| {
        payload["conversationId"] = json!(conversation);
        payload["workspacePaths"] = json!([e.root.to_string_lossy()]);
        let req = json!({"event": event, "payload": payload, "env": env});
        let call = DutyCall { op: "hook.policy", request: req.as_object().unwrap(), caller: None,
                              roster: &NoRoster, deadline: Instant::now() + Duration::from_secs(10) };
        let answer = duty.call(&call).unwrap();
        settle(&duty, &answer);
        answer["action"].to_string()
    };
    let tool = json!({"toolCall": {"name": "run_command", "args": {"CommandLine": "true", "WaitMsBeforeAsync": 500}}});
    let invoke = |conversation: &str, n: u32| call(conversation, "agy:PreInvocation", json!({"invocationNum": n}));
    call("helper", "agy:PreToolUse", tool.clone());
    assert!(!invoke("helper", 1).contains("are you there"));
    call(SESSION, "agy:PreToolUse", tool.clone());
    assert!(invoke(SESSION, 1).contains("are you there"), "missing before command completion");
    append_row(&e.store, &dm_room(SEAT), "bob", "during async", "aaaabbbbcccd", Some(SEAT));
    call("helper", "agy:PostToolUse", tool.clone());
    assert!(!invoke("helper", 2).contains("during async"));
    call(SESSION, "agy:PostToolUse", tool);
    let said = invoke(SESSION, 2);
    assert!(said.contains("during async") && !said.contains("are you there"), "{said}");
}

/// Were every call of a Devin seat unplaced (its store or its ids changed shape), its main agent would never be told a
/// row at a call. Past `hooks.devin_unplaced_max_s` an unplaced call is the seat's own again, and it is said once.
#[test]
fn a_devin_seat_whose_calls_are_never_placed_hears_its_rows_past_the_bound() {
    let e = estate("devin-unplaced", json!({"chat.wake_coalesce_s": 0}));
    for r in ["main", "ops", &dm_room(SEAT)] {
        init_empty_room_at_eof(&e.store, r);
    }
    devin_store(&e);
    let (duty, _) = open_duty(&e);
    let bound = |s: u64| duty.set_devin_unplaced_max_s(s);
    let row = |text: &str, id: &str| append_row(&e.store, &dm_room(SEAT), "bob", text, id, Some(SEAT));
    let call = |id: &str| {
        let answer = hook_post(&duty, &e, "devin:PostToolUse", id).unwrap();
        settle(&duty, &answer);
        additional_context(&answer).unwrap_or_default()
    };
    row("are you there", "aaaabbbbcccc");
    bound(3600);
    assert_eq!(call("other-shape-1"), "", "inside the bound the row stays owed");
    bound(0);
    let late = call("other-shape-2");
    assert!(late.contains("are you there"), "past the bound the next call says the row: {late:?}");
    // A named subagent's call is held whatever the bound, and ends no spell: it proves nothing of the main agent.
    row("a second row", "ddddeeeeffff");
    assert_eq!(call("call-sub"), "");
    assert!(call("other-shape-3").contains("a second row"));
    let said = || duty.call(&DutyCall {
        op: "hook.stats",
        request: &Map::new(),
        caller: None,
        roster: &NoRoster,
        deadline: Instant::now() + Duration::from_secs(10),
    }).unwrap()["devin_unplaced"].clone();
    assert_eq!(said(), json!(1), "said once a spell");
    // The main agent's own call, placed, ends it: the next unplaced call begins another.
    call("call-main");
    bound(3600);
    row("a third row", "111122223333");
    assert_eq!(call("other-shape-4"), "", "a new spell starts its own clock");
    bound(0);
    assert!(call("other-shape-5").contains("a third row"));
    assert_eq!(said(), json!(2));
}

/// A Devin call that names no id cannot be placed, so it is an unplaced one: its rows stay owed inside
/// `hooks.devin_unplaced_max_s` and are said past it.
#[test]
fn a_devin_call_that_names_no_id_is_an_unplaced_one() {
    let e = estate("devin-no-id", json!({"chat.wake_coalesce_s": 0}));
    for r in ["main", "ops", &dm_room(SEAT)] {
        init_empty_room_at_eof(&e.store, r);
    }
    devin_store(&e);
    append_row(&e.store, &dm_room(SEAT), "bob", "are you there", "aaaabbbbcccc", Some(SEAT));
    let (duty, _) = open_duty(&e);
    for (bound, says) in [(3600, false), (0, true)] {
        duty.set_devin_unplaced_max_s(bound);
        let answer = hook_post(&duty, &e, "devin:PostToolUse", "").unwrap();
        settle(&duty, &answer);
        let said = additional_context(&answer).unwrap_or_default();
        assert_eq!(said.contains("are you there"), says, "bound {bound}: {said:?}");
    }
}

#[test]
fn quiet_seat_takes_fast_path_without_deferral_or_state_rewrite() {
    let e = estate("fast-path", json!({"chat.wake_coalesce_s": 0}));
    for r in ["main", "ops", "extra", "meld-0-standing-alice-bob", &dm_room(SEAT)] {
        init_empty_room_at_eof(&e.store, r);
    }
    let (duty, pass_calls) = open_duty(&e);

    // First PostToolUse defers (unpublished), runs boundary::pass once, and publishes a quiet proof.
    let ans1 = hook_post(&duty, &e, "PostToolUse", "toolu_q1").expect("first call must succeed");
    assert_eq!(additional_context(&ans1), None);
    settle(&duty, &ans1);
    assert_eq!(pass_calls.load(Ordering::SeqCst), 1, "first unpublished boundary runs pass once");

    let entry_path = entry_path(&e.root, SESSION);
    let entry = read_entry(&e.root);
    let quiet = entry.get("quiet").and_then(Value::as_object).expect(
        "quiet seat must publish non-null quiet proof {heads, valid_until}, not quiet: null",
    );
    assert!(
        quiet.get("heads").and_then(Value::as_str).is_some_and(|h| h.len() == 64),
        "quiet.heads must be a 64-hex sha256 digest: {quiet:?}"
    );
    let pub_at = entry["published_at"].as_f64().unwrap();
    let valid_until = quiet["valid_until"].as_f64().unwrap();
    assert!(valid_until > pub_at, "quiet.valid_until must be in the future: {quiet:?}");

    let ino_before = fs::metadata(&entry_path).unwrap().ino();

    // Subsequent PostToolUse and PostToolUseFailure calls must take the quiet fast path:
    // zero boundary::pass deferrals AND zero atomic state-file rewrites.
    for (ev, id) in [
        ("PostToolUse", "toolu_q2"),
        ("PostToolUse", "toolu_q3"),
        ("PostToolUseFailure", "toolu_q4"),
    ] {
        let ans = hook_post(&duty, &e, ev, id).expect("quiet fast-path call must succeed");
        assert_eq!(additional_context(&ans), None);
        settle(&duty, &ans);
    }
    assert_eq!(
        pass_calls.load(Ordering::SeqCst),
        1,
        "quiet seat must NOT defer into boundary::pass on subsequent PostToolUse / PostToolUseFailure calls"
    );
    assert_eq!(
        fs::metadata(&entry_path).unwrap().ino(),
        ino_before,
        "quiet fast path must NOT atomically rewrite the chat-delivery entry file"
    );
}

#[test]
fn new_message_in_any_watched_room_breaks_quiet_and_delivers() {
    let e = estate("break-all-rooms", json!({"chat.wake_coalesce_s": 0}));
    let dm = dm_room(SEAT);
    let standing = "meld-0-standing-alice-bob";
    let all_rooms = [dm.as_str(), "main", "ops", standing, "extra"];
    for r in all_rooms {
        init_empty_room_at_eof(&e.store, r);
    }
    let (duty, pass_calls) = open_duty(&e);

    // Establish quiet proof.
    let warm = hook_post(&duty, &e, "PostToolUse", "toolu_w0").unwrap();
    settle(&duty, &warm);
    assert!(read_entry(&e.root)["quiet"].is_object(), "must start quiet");

    let cases: [(&str, &str, &str, Option<&str>); 5] = [
        (dm.as_str(), "dm wakeup payload", "aa0000000001", Some(SEAT)),
        ("main", "@alice [ACT] main room wakeup", "aa0000000002", None),
        ("ops", "@alice [ACT] home room wakeup", "aa0000000003", None),
        (standing, "@alice [ACT] standing room wakeup", "aa0000000004", None),
        ("extra", "@alice [ACT] rotated room wakeup", "aa0000000005", None),
    ];

    for (idx, (room, text, rid, dm_target)) in cases.iter().enumerate() {
        let calls_before = pass_calls.load(Ordering::SeqCst);
        let fast = hook_post(&duty, &e, "PostToolUse", &format!("toolu_fast_{idx}")).unwrap();
        assert_eq!(additional_context(&fast), None);
        settle(&duty, &fast);
        assert_eq!(
            pass_calls.load(Ordering::SeqCst),
            calls_before,
            "must be on quiet fast path before message arrives in {room}"
        );

        append_row(&e.store, room, "bob", text, rid, *dm_target);
        let wake = hook_post(&duty, &e, "PostToolUse", &format!("toolu_wake_{idx}")).unwrap();
        let ctx = additional_context(&wake)
            .unwrap_or_else(|| panic!("message in {room} must break quiet and deliver immediately"));
        assert!(ctx.contains(text), "delivered context for {room} must contain {text:?}: {ctx}");
        settle(&duty, &wake);

        let reprove = hook_post(&duty, &e, "PostToolUse", &format!("toolu_reprove_{idx}")).unwrap();
        assert_eq!(additional_context(&reprove), None);
        settle(&duty, &reprove);
        assert!(
            read_entry(&e.root)["quiet"].is_object(),
            "seat must return to quiet proof after {room} delivery settled"
        );
    }
}

#[test]
fn partial_rotation_never_false_quiets_while_unread_room_unscanned() {
    let mut e = estate(
        "partial-rotation",
        json!({"chat.wake_coalesce_s": 0}),
    );
    e.store.boundary_rotate_rooms = 2;
    init_empty_room_at_eof(&e.store, "main");
    init_empty_room_at_eof(&e.store, "ops");
    for name in ["rot-01", "rot-02", "rot-03", "rot-04"] {
        init_empty_room_at_eof(&e.store, name);
    }
    append_row(&e.store, "rot-05", "bob", "@alice [ACT] late rotation message", "bb0000000001", None);
    set_cursors_at(&e.store, "rot-05", 0);

    let (duty, pass_calls) = open_duty(&e);

    let mut delivered = false;
    for i in 0..6 {
        let ans = hook_post(&duty, &e, "PostToolUse", &format!("toolu_rot_{i}")).unwrap();
        if let Some(ctx) = additional_context(&ans) {
            if ctx.contains("late rotation message") {
                delivered = true;
            }
        }
        settle(&duty, &ans);
        if !delivered {
            assert!(
                read_entry(&e.root)["quiet"].is_null(),
                "must NEVER publish quiet proof before unscanned unread room rot-05 is reached (step {i})"
            );
        }
    }
    assert!(delivered, "unread message in rot-05 must be delivered across rotation");

    for i in 0..6 {
        let ans = hook_post(&duty, &e, "PostToolUse", &format!("toolu_sweep_{i}")).unwrap();
        settle(&duty, &ans);
        if read_entry(&e.root)["quiet"].is_object() {
            break;
        }
    }
    assert!(read_entry(&e.root)["quiet"].is_object(), "seat must become quiet once all rooms are swept");

    let calls_at_quiet = pass_calls.load(Ordering::SeqCst);
    let fast = hook_post(&duty, &e, "PostToolUse", "toolu_rot_fast").unwrap();
    settle(&duty, &fast);
    assert_eq!(pass_calls.load(Ordering::SeqCst), calls_at_quiet, "quiet fast path must avoid deferral");

    append_row(&e.store, "rot-05", "bob", "@alice [ACT] post-quiet rotated msg", "bb0000000002", None);
    let wake = hook_post(&duty, &e, "PostToolUse", "toolu_rot_wake").unwrap();
    let ctx = additional_context(&wake).expect("new message in rotated room rot-05 must deliver immediately");
    assert!(ctx.contains("post-quiet rotated msg"), "{ctx}");
    settle(&duty, &wake);
}

#[test]
fn coalesce_held_fyi_bounds_quiet_valid_until_and_delivers_when_ripe() {
    // append_row dates the row by the real clock and the pass judges its age by it, so a look a busy box holds back past
    // the window asks about a row that is ripe by then, and delivers it (land-gate reds job_b9edfc73a97334c231475dda,
    // job_e96b49dafbfa9b4fd04fca51). The look below counts only when it ended while the row was still young. The tight
    // window bound is pinned against the test's OWN clock through boundary::hold_until; the e2e window stays well under
    // QUIET_TTL_S (30 s), so valid_until still names the ripen instant and never the TTL.
    const WINDOW_S: i64 = 10;
    let young_look = || {
        let e = estate("coalesce-ripe", json!({"chat.wake_coalesce_s": WINDOW_S}));
        init_empty_room_at_eof(&e.store, "main");
        init_empty_room_at_eof(&e.store, "ops");
        // Whole seconds, truncated, as the row's ts is: read before the append, so the row is never older than this.
        let dated = fleetd_infra::time::UtcTimestamp::now().unwrap().unix_parts().0;
        append_row(&e.store, "ops", "bob", "@alice [FYI] deploy finished smoothly", "cc0000000001", None);
        set_cursors_at(&e.store, "ops", 0);
        let (duty, _pass_calls) = open_duty(&e);
        let ans = hook_post(&duty, &e, "PostToolUse", "toolu_coal_1").unwrap();
        let young = fleetd_infra::time::UtcTimestamp::now().unwrap().unix_parts().0 < dated + WINDOW_S;
        young.then_some((e, duty, ans))
    };
    let (e, duty, ans1) = (0..10).find_map(|_| young_look()).expect("one look in ten ends while its row is young");

    // The window itself, no real-clock race: a row 1 s old is held until it leaves the window; a row past the window
    // is not held. `hold_until` is the predicate the pass judges with (fleetd-chat boundary.rs).
    let settings = e.store.settings();
    let names = fleetd_chat::deliverable::seat_names(SEAT, &fleetd_chat::delivery::seat_scope(&e.store, SEAT));
    let now_i = fleetd_infra::time::UtcTimestamp::now().unwrap().unix_parts().0;
    let now = fleetd_infra::time::UtcTimestamp::from_unix_parts(now_i, 0).unwrap().as_unix_f64();
    let ts_of = |unix_s: i64| fleetd_infra::time::UtcTimestamp::from_unix_parts(unix_s, 0).unwrap().format_utc_seconds();
    let row_at = |unix_s: i64| -> fleetd_chat::render::Row {
        json!({"ts": ts_of(unix_s), "from": "bob", "text": "@alice [FYI] deploy finished smoothly", "id": "cc0000000001"})
            .as_object()
            .unwrap()
            .clone()
    };
    assert_eq!(
        fleetd_chat::boundary::hold_until(&settings, &[row_at(now_i - 1)], &names, now),
        Some(now + WINDOW_S as f64 - 1.0),
        "a 1 s old FYI row is held until it leaves the window"
    );
    assert_eq!(
        fleetd_chat::boundary::hold_until(&settings, &[row_at(now_i - WINDOW_S - 1)], &names, now),
        None,
        "a row past chat.wake_coalesce_s is not held"
    );

    assert_eq!(additional_context(&ans1), None, "young FYI row should be coalesce-held");
    settle(&duty, &ans1);

    let entry = read_entry(&e.root);
    let quiet = entry
        .get("quiet")
        .and_then(Value::as_object)
        .expect("coalesce-held FYI boundary must publish bounded quiet proof");
    let pub_at = entry["published_at"].as_f64().unwrap();
    let valid_until = quiet["valid_until"].as_f64().unwrap();
    assert!(
        valid_until > pub_at && valid_until <= pub_at + WINDOW_S as f64 + 0.5,
        "coalesce-held quiet valid_until must be bounded by ripen time (~{WINDOW_S}s), not QUIET_TTL_S 30s: {entry}"
    );

    // Backdate the FYI row's `ts` in ops.jsonl past the window and expire `quiet.valid_until` with it, so the next
    // hook call exercises the exact `defer("ripe")` -> ripe FYI delivery path without sleeping.
    let now_s = fleetd_infra::time::UtcTimestamp::now().unwrap().unix_parts().0;
    let ripe_ts = ts_of(now_s - WINDOW_S - 1);
    let ops_path = e.store.room_path("ops");
    let mut row: Value = serde_json::from_str(fs::read_to_string(&ops_path).unwrap().trim()).unwrap();
    row["ts"] = json!(ripe_ts);
    let mut line = serde_json::to_vec(&row).unwrap();
    line.push(b'\n');
    fs::write(&ops_path, &line).unwrap();
    let mut aged_entry = entry.clone();
    aged_entry["quiet"]["valid_until"] = json!(valid_until - (WINDOW_S as f64 + 1.0));
    fs::write(entry_path(&e.root, SESSION), serde_json::to_vec(&aged_entry).unwrap()).unwrap();

    let ans2 = hook_post(&duty, &e, "PostToolUse", "toolu_coal_2").unwrap();
    let ctx = additional_context(&ans2).expect("FYI row must deliver once coalesce window ripens");
    assert!(ctx.contains("deploy finished smoothly"), "{ctx}");
    settle(&duty, &ans2);
}

#[test]
fn heads_watches_rooms_and_dm_logs_and_matches_expected_digest() {
    let chat = std::env::temp_dir().join(format!("fleetd-hooks-heads-{}", std::process::id()));
    let _ = fs::remove_dir_all(&chat);
    fs::create_dir_all(chat.join("dm")).unwrap();
    fs::write(chat.join("main.jsonl"), b"{}\n").unwrap();
    fs::write(chat.join("notes.txt"), b"ignored").unwrap();
    fs::write(chat.join("Odd.Name.jsonl"), b"").unwrap();
    let st = |name: &str| {
        let m = fs::metadata(chat.join(name)).unwrap();
        format!("{} {} {}", m.dev(), m.ino(), m.size())
    };
    let want_main = format!("F main.jsonl {}\n", st("main.jsonl"));
    assert_eq!(heads(&chat), Some(fleetd_infra::crypto::sha256_hex(want_main.as_bytes())));
    let before = heads(&chat);
    fs::write(chat.join("dm").join("k1.jsonl"), b"x\n").unwrap();
    let after_dm = heads(&chat);
    assert_ne!(after_dm, before, "new dm log must move heads");
    let want_both = format!("F dm/k1.jsonl {}\nF main.jsonl {}\n", st("dm/k1.jsonl"), st("main.jsonl"));
    assert_eq!(after_dm, Some(fleetd_infra::crypto::sha256_hex(want_both.as_bytes())));
    fs::OpenOptions::new().append(true).open(chat.join("dm").join("k1.jsonl")).unwrap().write_all(b"y\n").unwrap();
    assert_ne!(heads(&chat), after_dm, "appending to an existing dm log must move heads");
    forget_watch(&chat);
    let _ = fs::remove_dir_all(&chat);
}

fn thread_rchar_bytes() -> u64 {
    let text = fs::read_to_string("/proc/thread-self/io").unwrap_or_default();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("rchar:") {
            if let Ok(v) = rest.trim().parse::<u64>() {
                return v;
            }
        }
    }
    0
}

fn hook_subagent_post(
    duty: &HooksDuty,
    e: &Estate,
    tool_use_id: &str,
    agent_id: &str,
    transcript: &Path,
) -> Result<Value, Refusal> {
    let mut req = Map::new();
    req.insert("event".into(), json!("PostToolUse"));
    req.insert(
        "payload".into(),
        json!({
            "hook_event_name": "PostToolUse",
            "session_id": SESSION,
            "agent_id": agent_id,
            "agent_transcript_path": transcript.to_string_lossy(),
            "cwd": e.root.to_string_lossy(),
            "tool_name": "Bash",
            "tool_use_id": tool_use_id,
            "tool_input": { "command": "true" },
            "tool_response": { "stdout": "", "stderr": "" },
        }),
    );
    req.insert(
        "env".into(),
        json!({
            "HOME": e.root.to_string_lossy(),
            "FLEET_CHAT_NAME": SEAT,
            "FLEET_CHAT_DIR": e.store.chat_dir.to_string_lossy(),
        }),
    );
    duty.call(&DutyCall {
        op: "hook.policy",
        request: &req,
        caller: None,
        roster: &NoRoster,
        deadline: Instant::now() + Duration::from_secs(10),
    })
}

#[test]
fn saecho_post_tool_use_advances_cursor_and_second_call_reads_under_4kb() {
    let e = estate("saecho-cursor", json!({}));
    let (duty, _) = open_duty(&e);

    // Seed chat-delivery publication for the seat so chat_delivery.ts enters the sidechain saecho arm.
    let seed = hook_post(&duty, &e, "PostToolUse", "toolu_seed").unwrap();
    settle(&duty, &seed);

    // Build a ~1 MiB subagent transcript containing a direct human owner message.
    let transcript = e.root.join("agent-ag1.jsonl");
    let typed_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().format_utc_seconds();
    let mut raw = format!(
        "{}\n",
        json!({
            "type": "user",
            "timestamp": typed_ts,
            "origin": { "kind": "human" },
            "message": {
                "role": "user",
                "content": "The user sent a new message while you were working:\nplease check gate 2",
            },
        })
    );
    let pad_line = format!("{}\n", json!({ "type": "assistant", "text": "x".repeat(4000) }));
    while raw.len() < 1_048_576 {
        raw.push_str(&pad_line);
    }
    fs::write(&transcript, &raw).unwrap();
    let meta = fs::metadata(&transcript).unwrap();
    let tlen = meta.len();
    let tino = meta.ino();

    // Call 1: echoes the fresh owner message to the parent seat's DM lane and advances cursor.
    let ans1 = hook_subagent_post(&duty, &e, "toolu_sa_1", "ag1", &transcript).unwrap();
    settle(&duty, &ans1);

    // Call 2 with nothing new appended: must NOT re-scan the 1 MiB transcript (< 4 KiB rchar).
    let r0 = thread_rchar_bytes();
    let ans2 = hook_subagent_post(&duty, &e, "toolu_sa_2", "ag1", &transcript).unwrap();
    settle(&duty, &ans2);
    let delta = thread_rchar_bytes().saturating_sub(r0);
    eprintln!("MEASURE saecho_second_post_tool_use_rchar={delta} B (transcript_len={tlen} B)");

    assert!(
        delta < 4_096,
        "second PostToolUse with nothing new must read < 4 KiB, got {delta} B (transcript_len={tlen} B)"
    );
    assert_eq!(
        crate::settle::lifecycle::echo_cursor(&e.store.chat_dir, "ag1", SESSION),
        (tlen, tino),
        "saecho cursor must advance to EOF after echoing owner text"
    );
    let dm_room = fleetd_chat::store::dm_room(SEAT);
    let dm_path = e.store.room_path(&dm_room);
    let dm_body = fs::read_to_string(&dm_path).expect("DM lane must receive sa-echo row");
    let rows: Vec<Value> = dm_body
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 1, "owner text must be echoed once, not duplicated: {rows:?}");
    assert_eq!(rows[0]["from"], json!("sa-echo"));
    let dm_text = rows[0]["text"].as_str().unwrap_or("");
    assert!(
        dm_text.contains(&format!("typed {typed_ts}")) && dm_text.contains("please check gate 2"),
        "DM body must carry typed timestamp and owner text: {}",
        rows[0]
    );
}

#[test]
fn heads_ignores_non_jsonl_churn_and_updates_single_room_incrementally() {
    let chat = std::env::temp_dir().join(format!("fleetd-hooks-heads-incr-{}", std::process::id()));
    let _ = fs::remove_dir_all(&chat);
    fs::create_dir_all(chat.join("dm")).unwrap();
    for i in 0..20 {
        fs::write(chat.join(format!("r{i:02}.jsonl")), format!("{}\n", serde_json::json!({"n": i}))).unwrap();
    }
    fs::write(chat.join("dm.jsonl"), b"{\"root\":true}\n").unwrap();
    fs::write(chat.join("dm").join("seat-a.jsonl"), b"{\"dm\":1}\n").unwrap();

    let counts = |dir: &Path| -> (usize, usize) {
        let slot = watches()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(p, _)| p == dir)
            .map(|(_, s)| Arc::clone(s))
            .expect("watch registered");
        let w = slot.lock().unwrap_or_else(|e| e.into_inner());
        (w.full_scans, w.incremental_updates)
    };
    let assert_matches_full = |dir: &Path, label: &str| {
        let (got_h, got_stamps) = heads_snapshot(dir).expect("heads_snapshot");
        let (want_h, want_stamps, _) = scan_heads(dir).expect("scan_heads");
        assert_eq!(got_h, want_h, "digest mismatch at {label}");
        assert_eq!(*got_stamps, want_stamps, "stamps mismatch at {label}");
    };

    // 1. Cold scan registers watch and matches full scan_heads.
    assert_matches_full(&chat, "cold");
    #[cfg(target_os = "linux")]
    assert_eq!(counts(&chat), (1, 0), "cold scan must run exactly 1 full scan");

    // 2. Non-.jsonl churn (stopbeacons, locks, roster, invalid room names) must NOT trigger any rescan.
    let before_churn = heads(&chat);
    fs::write(chat.join("demo-proj.stopbeacon.seat-a.1234"), b"arm\n").unwrap();
    fs::write(chat.join("demo-proj.stopbeacon.seat-a.1234.arm"), b"1\n").unwrap();
    fs::write(chat.join(".roster.json"), b"{}\n").unwrap();
    fs::write(chat.join("r00.jsonl.lock"), b"").unwrap();
    fs::write(chat.join("Odd.Room.jsonl"), b"ignored\n").unwrap();
    fs::remove_file(chat.join("r00.jsonl.lock")).unwrap();
    let after_churn = heads(&chat);
    assert_eq!(after_churn, before_churn, "non-room churn must keep heads identical");
    #[cfg(target_os = "linux")]
    assert_eq!(counts(&chat), (1, 0), "non-room churn must trigger 0 full scans and 0 incremental updates");

    // 3. Single-room append updates incrementally without a full directory rescan.
    fs::OpenOptions::new()
        .append(true)
        .open(chat.join("r07.jsonl"))
        .unwrap()
        .write_all(b"{\"n\":700}\n")
        .unwrap();
    assert_matches_full(&chat, "single-room-append");
    #[cfg(target_os = "linux")]
    assert_eq!(counts(&chat), (1, 1), "single room append must take incremental path");

    // 4. Create, dm append, rename, and delete in one batch stay exact via incremental path.
    fs::write(chat.join("z_new.jsonl"), b"{\"fresh\":1}\n").unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(chat.join("dm").join("seat-a.jsonl"))
        .unwrap()
        .write_all(b"{\"dm\":2}\n")
        .unwrap();
    fs::rename(chat.join("r01.jsonl"), chat.join("r99.jsonl")).unwrap();
    fs::remove_file(chat.join("r02.jsonl")).unwrap();
    assert_matches_full(&chat, "create-dm-rename-delete");
    #[cfg(target_os = "linux")]
    assert_eq!(counts(&chat), (1, 2), "room create/dm/rename/delete must stay incremental");

    // 5. Introducing a symlink falls back to full uncached scan so target-file changes remain visible.
    fs::remove_file(chat.join("r03.jsonl")).unwrap();
    std::os::unix::fs::symlink(chat.join("r04.jsonl"), chat.join("r03.jsonl")).unwrap();
    assert_matches_full(&chat, "symlink-fallback");
    #[cfg(target_os = "linux")]
    assert_eq!(counts(&chat), (2, 2), "symlink must fall back to full uncached scan");

    forget_watch(&chat);
    let _ = fs::remove_dir_all(&chat);
}

// danger: reached-people: rows sent to a pace-rested seat while it works are lost and every tool call logs cant-tell
#[test]
fn a_pace_rested_seat_receives_rows_and_emits_no_cant_tell_friction() {
    let e = estate("pace-rest", json!({"chat.wake_coalesce_s": 0}));
    for r in ["main", "ops", &dm_room(SEAT)] { init_empty_room_at_eof(&e.store, r); }
    let (duty, pass_calls) = open_duty(&e);

    let warm = hook_post(&duty, &e, "PostToolUse", "toolu_pace_0").unwrap();
    settle(&duty, &warm);
    let mut stale = read_entry(&e.root);
    stale["seat_until"] = json!(1.0);
    fs::write(entry_path(&e.root, SESSION), serde_json::to_vec(&stale).unwrap()).unwrap();

    let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
    let rest_file = fleetd_seats::lifecycle::rest_path(&e.root, SEAT);
    fs::create_dir_all(rest_file.parent().unwrap()).unwrap();
    fs::write(&rest_file, json!({"v": 1, "seat": SEAT, "by": "fleet-autoswitch", "role": "derived", "because": "codex pace", "answers_only": true, "at": now - 60.0, "until": now + 3600.0, "ended": null}).to_string()).unwrap();

    let ans1 = hook_post(&duty, &e, "PostToolUse", "toolu_pace_1").unwrap();
    assert_eq!(additional_context(&ans1), None, "pace-rested quiet call must emit no deferral note: {ans1}");
    settle(&duty, &ans1);
    let entry = read_entry(&e.root);
    assert_eq!(entry["held"], json!(false), "answers_only pace rest is not a whole delivery hold: {entry}");
    assert!(entry["quiet"].is_object(), "pace-rested quiet call must publish a quiet proof: {entry}");

    let calls = pass_calls.load(Ordering::SeqCst);
    let ans2 = hook_post(&duty, &e, "PostToolUse", "toolu_pace_2").unwrap();
    assert_eq!(additional_context(&ans2), None);
    settle(&duty, &ans2);
    assert_eq!(pass_calls.load(Ordering::SeqCst), calls, "quiet pace-rested call must take fast path");

    append_row(&e.store, &dm_room(SEAT), "bob", "check commit deadbeef1 before landing", "ee1478700001", Some(SEAT));
    let ans3 = hook_post(&duty, &e, "PostToolUse", "toolu_pace_3").unwrap();
    let ctx = additional_context(&ans3).expect("row sent while pace-rested seat works must deliver");
    assert!(ctx.contains("check commit deadbeef1 before landing"), "{ctx}");
    settle(&duty, &ans3);

    let friction = fs::read_to_string(e.root.join(".state/friction.jsonl")).unwrap_or_default();
    assert!(!friction.contains("cant-tell.chat-delivery"), "must record zero cant-tell friction: {friction}");
}

// danger: reached-people: a lead's STOP never reaches a resting seat and every tool call logs cant-tell friction
#[test]
fn a_whole_rested_seat_holds_peer_rows_delivers_lead_control_and_emits_no_cant_tell() {
    let e = estate("whole-rest", json!({"chat.wake_coalesce_s": 0, "seats.integrator_seat": "lead"}));
    for r in ["main", "ops", &dm_room(SEAT)] { init_empty_room_at_eof(&e.store, r); }
    let (duty, pass_calls) = open_duty(&e);

    let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
    let rest_file = fleetd_seats::lifecycle::rest_path(&e.root, SEAT);
    fs::create_dir_all(rest_file.parent().unwrap()).unwrap();
    let write_rest = |ended: Value| {
        fs::write(&rest_file, json!({"v": 1, "seat": SEAT, "by": "lead", "role": "integrator", "because": "whole rest", "at": now - 60.0, "until": now + 3600.0, "ended": ended}).to_string()).unwrap();
    };
    write_rest(Value::Null);

    append_row(&e.store, "ops", "bob", "@alice [ACT] ordinary work held by rest", "ee1478700010", None);
    let ans1 = hook_post(&duty, &e, "PostToolUse", "toolu_rest_1").unwrap();
    assert_eq!(additional_context(&ans1), None, "whole rest must hold peer row with no deferral note: {ans1}");
    settle(&duty, &ans1);
    let entry = read_entry(&e.root);
    assert_eq!(entry["held"], json!(true), "whole rest publishes held=true: {entry}");
    assert!(entry["quiet"].is_object(), "whole rest must publish resting quiet proof: {entry}");

    let calls = pass_calls.load(Ordering::SeqCst);
    let ans2 = hook_post(&duty, &e, "PostToolUse", "toolu_rest_2").unwrap();
    assert_eq!(additional_context(&ans2), None);
    settle(&duty, &ans2);
    assert_eq!(pass_calls.load(Ordering::SeqCst), calls, "whole-rested quiet call must take restingQuiet fast path");

    append_row(&e.store, "ops", "lead", "@alice STOP hold your push", "ee1478700011", None);
    let ans3 = hook_post(&duty, &e, "PostToolUse", "toolu_rest_3").unwrap();
    let ctx3 = additional_context(&ans3).expect("lead STOP must deliver through a whole rest");
    assert!(ctx3.contains("STOP hold your push") && !ctx3.contains("ordinary work held by rest"), "{ctx3}");
    settle(&duty, &ans3);

    let ans4 = hook_post(&duty, &e, "PostToolUse", "toolu_rest_4").unwrap();
    assert_eq!(additional_context(&ans4), None, "STOP must not repeat and held peer row must stay held: {ans4}");
    settle(&duty, &ans4);

    write_rest(json!({"at": now, "by": "lead", "role": "integrator", "because": "resumed"}));
    let ans5 = hook_post(&duty, &e, "PostToolUse", "toolu_rest_5").unwrap();
    let ctx5 = additional_context(&ans5).expect("held peer row must deliver once rest ends");
    assert!(ctx5.contains("ordinary work held by rest") && !ctx5.contains("STOP hold your push"), "{ctx5}");
    settle(&duty, &ans5);

    let friction = fs::read_to_string(e.root.join(".state/friction.jsonl")).unwrap_or_default();
    assert!(!friction.contains("cant-tell.chat-delivery"), "must record zero cant-tell friction: {friction}");
}

#[test]
fn a_row_addressed_to_a_native_helper_by_its_short_form_reaches_it_at_its_own_call() {
    let e = estate("helper-native-short", json!({"chat.wake_coalesce_s": 0}));
    let (duty, _passes) = open_duty(&e);
    let seed = hook_post(&duty, &e, "PostToolUse", "toolu_seed").unwrap();
    settle(&duty, &seed);

    let to = "agent-runner-of-the-long-night";
    let short = fleetd_chat::render::helper_short_id(SEAT, to);
    assert_eq!(short, "agent-runner", "the label a read prints is the first 12 characters: {short}");
    let ts = fleetd_infra::time::UtcTimestamp::now().unwrap().format_utc_seconds();
    let lane = e.store.room_path(&fleetd_chat::store::dm_room(SEAT));
    let row = json!({"ts": ts, "from": "bob/helper/caller", "helper": "caller", "helper_to": short, "text": "come look", "id": "ff5500000001"});
    let mut line = serde_json::to_vec(&row).unwrap();
    line.push(b'\n');
    std::io::Write::write_all(&mut fs::OpenOptions::new().create(true).append(true).open(&lane).unwrap(), &line).unwrap();

    // The helper's own call: a native subagent, so the payload carries `agent_id` and no `FLEET_HELPER_AGENT`.
    let transcript = e.root.join("agent-agent-runner-of-the-long-night.jsonl");
    let ans = hook_subagent_post(&duty, &e, "toolu_helper_1", to, &transcript).unwrap();
    let ctx = additional_context(&ans).unwrap_or_default();
    assert!(ctx.contains("ff5500000001"), "a row addressed to this helper by its short form reaches it: {ans}");
    settle(&duty, &ans);

    // Its next call has no row waiting, so it is said nothing again.
    let again = hook_subagent_post(&duty, &e, "toolu_helper_2", to, &transcript).unwrap();
    let ctx2 = additional_context(&again).unwrap_or_default();
    assert!(!ctx2.contains("ff5500000001"), "a row is said once: {again}");
    settle(&duty, &again);
}
