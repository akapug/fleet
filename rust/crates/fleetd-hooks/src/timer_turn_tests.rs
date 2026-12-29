//! `StopTurn::read` is private, so the readers are reached through their own code: `away_ending::stop_ending`
//! (`missed_marker` stands on the same read), the `stop.turn_owner` fact, and `StopTurn::restartable` through the
//! PostToolUse chain (tests/restart_door_holds_new_helpers.rs).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::facts::{FactCaps, LiveFactContext, Scalars};
use crate::Event;
use crate::Object;

const SESSION: &str = "sess-timer-turn";
const NOW: i64 = 1_797_530_400;

/// The records of one of these turns: he types at 10:00 and is answered; at 10:30 the seat's timer opens another.
fn rows(his: Value, timer: Value, answer: Value) -> Vec<Value> {
    vec![his, answer.clone(), timer, answer]
}

fn transcript_rows(dir: &Path, name: &str, rows: &[Value]) -> PathBuf {
    let path = dir.join(format!("{name}.jsonl"));
    std::fs::write(&path, rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
    path
}

/// The message he typed at 10:00: a native pane prompt the send ledgers explain as no fleet send.
fn his_typed() -> Value {
    json!({
        "type": "user", "sessionId": SESSION, "isSidechain": false, "uuid": "u-his", "promptId": "p-his",
        "timestamp": "2026-12-28T10:00:00.000Z", "origin": {"kind": "human"}, "turnOrigin": "human", "promptSource": "typed",
        "message": {"role": "user", "content": "read this for me"}
    })
}

/// The prompt the seat's own timer opens a turn with at 10:30. `own_prompt_id` makes it a record of the turn already
/// running (a skill's body carries the turn's own promptId), not a prompt that opens a turn of its own.
fn timer_prompt(own_prompt_id: bool) -> Value {
    json!({
        "type": "user", "sessionId": SESSION, "isSidechain": false, "uuid": "u-timer",
        "promptId": if own_prompt_id { "p-his" } else { "p-timer" },
        "timestamp": "2026-12-28T10:30:00.000Z", "isMeta": true, "origin": {"kind": "scheduled"}, "turnOrigin": "scheduled",
        "promptSource": "system", "message": {"role": "user", "content": "the timer's own prompt"}
    })
}

fn assistant(text: &str) -> Value {
    json!({"type": "assistant", "sessionId": SESSION, "isSidechain": false,
           "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}})
}

/// Three paragraphs of prose to nobody, which a turn a machine opened is sent back for.
fn prose() -> &'static str {
    "I have not checked the log.\n\nIt may matter.\n\nI will look later."
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("timer-turn-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// danger: refusal: a seat is told it told the owner something it never told him, and a machine's turn is left to its own end
/// while the seat's restart waits.
#[test]
fn a_timer_turn_answers_as_a_machine_turn_not_as_his() {
    let dir = scratch("timer-turn");
    let (his, timer, answer) = (his_typed(), timer_prompt(false), assistant(prose()));

    // 1. away_ending::stop_ending (and missed_marker beside it): the turn a timer opened is sent back for the ending.
    let transcript = transcript_rows(&dir, SESSION, &rows(his.clone(), timer.clone(), answer.clone()));
    let mut payload: Object = Map::new();
    payload.insert("session_id".into(), json!(SESSION));
    payload.insert("transcript_path".into(), json!(transcript.to_string_lossy()));
    payload.insert("last_assistant_message".into(), json!(prose()));
    let settings = BTreeMap::from([
        ("away.ending_mode".into(), json!("headline")),
        ("away.ending_enforced".into(), json!(true)),
        ("away.ending_max_chars".into(), json!(160)),
    ]);
    let ending = |payload: &Object| crate::away_ending::stop_ending(&dir, &settings, &BTreeMap::new(), payload, None, NOW);
    let got = ending(&payload);
    assert!(
        got.as_deref().is_some_and(|r| r.contains("AWAY(ownerwords)")),
        "the timer's turn passed as his: {got:?}"
    );
    // A control on the other arm, on its own transcript: the turn his own typed prompt opened ends as today.
    let own_dir = scratch("timer-turn-own");
    transcript_rows(&own_dir, SESSION, &[his.clone(), answer.clone(), assistant(prose())]);
    let mut own_payload: Object = Map::new();
    own_payload.insert("session_id".into(), json!(SESSION));
    own_payload.insert("transcript_path".into(), json!(own_dir.join(format!("{SESSION}.jsonl")).to_string_lossy()));
    own_payload.insert("last_assistant_message".into(), json!("ACL82 // timer turn ended with the headline"));
    assert!(
        crate::away_ending::stop_ending(&own_dir, &settings, &BTreeMap::new(), &own_payload, None, NOW).is_none(),
        "his own typed turn is met with the marker"
    );
    let _ = std::fs::remove_dir_all(&own_dir);

    // 2. facts/lane_stop/chat_stop.rs read_stop_turn_owner, the `stop.turn_owner` rules/state_claim.ts reads.
    let read_turn_owner = |rows: &[Value]| {
        let path = transcript_rows(&dir, SESSION, rows);
        let mut payload: Object = Map::new();
        payload.insert("session_id".to_owned(), json!(SESSION));
        payload.insert("transcript_path".to_owned(), json!(path.to_string_lossy()));
        let scalars = Scalars::from_payload_with_seat(Event::Stop, &payload, None);
        let ctx = LiveFactContext::new(
            dir.clone(),
            dir.clone(),
            scalars,
            payload,
            BTreeMap::new(),
            BTreeMap::new(),
            FactCaps::default(),
            None,
        );
        crate::facts::lane_stop::READERS
            .iter()
            .find(|(name, _)| *name == "stop.turn_owner")
            .expect("the lane_stop table holds stop.turn_owner")
            .1(&ctx, &Value::Null)
            .expect("stop.turn_owner answers")
    };
    assert_eq!(
        read_turn_owner(&rows(his.clone(), timer.clone(), answer.clone())),
        json!(false),
        "the timer's turn reads as his"
    );
    assert_eq!(
        read_turn_owner(&rows(his.clone(), timer_prompt(true), answer.clone())),
        json!(false),
        "a record of his own turn is no new prompt: the turn closes as the machine's turn it was"
    );
    // And his own typed turn, whose prompt stands alone, answers true as today.
    assert_eq!(read_turn_owner(&[his.clone(), answer.clone()]), json!(true), "his own typed turn is his");

    // 3. StopTurn::restartable, read by chains/evaluate.rs at PostToolUse: the seat's restart ends a machine's turn
    // between two tool calls, and lets his own go on.
    let restartable = |rows: &[Value]| {
        let path = transcript_rows(&dir, SESSION, rows);
        let mut payload: Object = Map::new();
        payload.insert("session_id".to_owned(), json!(SESSION));
        payload.insert("transcript_path".to_owned(), json!(path.to_string_lossy()));
        let turn = crate::settle::owner_provenance::StopTurn::read(&payload, &BTreeMap::new()).expect("the turn reads");
        turn.restartable(&dir, &BTreeMap::new())
    };
    assert!(
        restartable(&rows(his.clone(), timer.clone(), answer.clone())),
        "the timer's turn is not ended between two tool calls"
    );
    assert!(
        !restartable(&[his.clone(), answer.clone()]),
        "his own typed turn is ended between two tool calls"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// danger: refusal: an earlier queued delivery must neither stop a timer restart nor make the timer owner-present.
#[test]
fn timer_turn_scopes_queued_deliveries_to_its_opener() {
    use crate::settle::owner_provenance::{StopTurn, StopTurnProvenance};
    let dir = scratch("timer-turn-scope");
    let delivery = |minute: &str| json!({
        "type": "attachment", "sessionId": SESSION, "uuid": "delivery-1", "isSidechain": false,
        "timestamp": format!("2026-12-28T10:{minute}:00.000Z"),
        "attachment": {"type": "queued_command", "commandMode": "prompt", "humanTurn": true,
            "origin": {"kind": "human"}, "prompt": "synthetic follow-up"}
    });
    let read = |rows: &[Value]| {
        let path = transcript_rows(&dir, SESSION, rows);
        let payload = json!({"session_id": SESSION, "transcript_path": path});
        StopTurn::read(payload.as_object().unwrap(), &BTreeMap::new()).unwrap()
    };
    let settings = BTreeMap::new();
    let current = read(&[his_typed(), assistant("done"), timer_prompt(false), delivery("31")]);
    assert!(!current.restartable(&dir, &settings));
    assert_eq!(current.provenance(&dir, &settings, true), StopTurnProvenance::Owner);
    assert_eq!(current.provenance(&dir, &settings, false), StopTurnProvenance::Machine);
    let past = read(&[his_typed(), delivery("01"), assistant("done"), timer_prompt(false), assistant("waiting")]);
    assert_eq!(past.provenance(&dir, &settings, true), StopTurnProvenance::Machine);
    assert!(past.restartable(&dir, &settings));
    let _ = std::fs::remove_dir_all(&dir);
}
