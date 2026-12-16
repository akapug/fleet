//! Guard tests for Duty 9 live defect (`446c6036`):
//! `fleet chat post --room <S>` previously passed any raw string straight to `store::slug`,
//! silently mangling an 8.7 KB room-read dump into a 60-char junk room and exiting 0.
//!
//! These teeth verify:
//! 1. Clobbered 8.7 KB dumps, newlines, spaces, tabs, control chars, path/punctuation garbage,
//!    and overly long room names (>64 chars) are refused fail-closed in `chat.post_prepare`
//!    (both `--room` argv and request `room`, keyed and unkeyed) AND in direct `chat.post`,
//!    with non-zero `rc`, concise single-line error output, and zero junk `.jsonl` files created.
//! 2. All legitimate room shapes (`ops`, `my-room`, `#fleet-rebuild`, 60-char `meld-0-standing-*`,
//!    64-char ASCII names, underscores/dots/mixed case, and DMs) continue to prepare and commit.

use crate::ChatDuty;
use fleetd_infra::crypto::{ed25519_public_key, ed25519_sign, hex_decode_lower, hex_encode, random_bytes};
use fleetd_infra::duty::{Call, Duty, Roster};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct Nobody;
impl Roster for Nobody {
    fn known(&self, _name: &str) -> Option<bool> {
        None
    }
}

struct Scratch(PathBuf);
impl Scratch {
    fn new(tag: &str) -> Self {
        let rand = hex_encode(&random_bytes::<6>().unwrap_or([0u8; 6]));
        let dir = std::env::temp_dir().join(format!("fleetd-chat-room-guard-{tag}-{rand}"));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Seat {
    seed: [u8; 32],
    caller: Value,
}

fn make_seat(name: &str, seed_byte: u8) -> Seat {
    let seed = [seed_byte; 32];
    let pk = hex_encode(&ed25519_public_key(&seed));
    Seat {
        seed,
        caller: json!({
            "name": name,
            "public_key_hex": pk,
            "principal_id": format!("p-{name}"),
            "project_id": "proj-room-guard",
        }),
    }
}

fn call_op(
    duty: &ChatDuty,
    op: &str,
    req: Value,
    caller: &Value,
) -> Result<Value, fleetd_infra::duty::Refusal> {
    let map = req.as_object().cloned().unwrap_or_default();
    duty.call(&Call {
        op,
        request: &map,
        caller: Some(caller),
        deadline: Instant::now() + Duration::from_secs(30),
        roster: &Nobody,
    })
}

fn sign_and_post(duty: &ChatDuty, seat: &Seat, prep: &Value) -> Value {
    let sign_bytes = hex_decode_lower(prep["sign_hex"].as_str().expect("sign_hex")).unwrap();
    let sig = hex_encode(&ed25519_sign(&seat.seed, &sign_bytes));
    call_op(
        duty,
        "chat.post",
        json!({"room": prep["room"], "row": prep["row"], "sig": sig}),
        &seat.caller,
    )
    .unwrap()
}

fn jsonl_files(chat_dir: &std::path::Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(chat_dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".jsonl"))
        .collect();
    out.sort();
    out
}

fn clobbered_8700b_dump() -> String {
    let head = "[4449] 98d23666 Dec 02 17:05Z example-platform-neon -> example-platform-codex: status check\n";
    let mut dump = String::from(head);
    while dump.len() < 8700 {
        dump.push_str("[4450] abcd1234 Dec 02 17:06Z example-platform-claude: still reading room dump line\n");
    }
    dump
}

#[test]
fn refuses_clobbered_8700b_room_dump_in_flag_request_and_direct_commit() {
    let scratch = Scratch::new("dump");
    let chat_dir = scratch.0.join("chat");
    std::fs::create_dir_all(chat_dir.join("dm")).unwrap();
    std::fs::write(
        chat_dir.join(".roster.json"),
        json!({"alice": {"home_room": "ops"}, "bob": {"home_room": "ops"}}).to_string(),
    )
    .unwrap();
    let duty = ChatDuty::new(&chat_dir, &scratch.0);
    let alice = make_seat("alice", 0x11);
    let dump = clobbered_8700b_dump();
    assert!(dump.len() >= 8700);

    // 1. CLI `--room <8.7 KB dump>` via chat.post_prepare must refuse with rc == 2.
    let prep_flag = call_op(
        &duty,
        "chat.post_prepare",
        json!({
            "verb": "post",
            "args": ["--room", &dump, "hello from clobbered REPL"],
            "id": "aa1100000001",
        }),
        &alice.caller,
    )
    .unwrap();
    assert_eq!(prep_flag["rc"], 2, "clobbered --room dump must refuse: {prep_flag}");
    let note = prep_flag["notes"][0].as_str().unwrap_or("");
    assert!(
        note.len() < 512 && !note.contains('\n'),
        "refusal note must stay concise and single-line, got len={}: {note:?}",
        note.len()
    );
    assert!(
        jsonl_files(&chat_dir).is_empty(),
        "no junk room file may be created: {:?}",
        jsonl_files(&chat_dir)
    );

    // 2. Request-level `room: <8.7 KB dump>` (without --room flag) must also refuse.
    let prep_req = call_op(
        &duty,
        "chat.post_prepare",
        json!({
            "verb": "post",
            "args": ["hello from clobbered req room"],
            "room": &dump,
            "id": "aa1100000002",
        }),
        &alice.caller,
    )
    .unwrap();
    assert_eq!(prep_req["rc"], 2, "clobbered req.room dump must refuse: {prep_req}");

    // 3. Keyed post_prepare must refuse and write no post-key custody file.
    let prep_keyed = call_op(
        &duty,
        "chat.post_prepare",
        json!({
            "verb": "post",
            "args": ["--room", &dump, "hello keyed"],
            "id": "aa1100000003",
            "key": "idem-bad-room-1",
        }),
        &alice.caller,
    )
    .unwrap();
    assert_eq!(prep_keyed["rc"], 2, "keyed clobbered --room must refuse: {prep_keyed}");
    let key_dir = scratch.0.join("chat-post-keys");
    assert!(
        !key_dir.exists() || std::fs::read_dir(&key_dir).unwrap().next().is_none(),
        "refused keyed prepare must not persist operation key custody"
    );

    // 4. Direct `chat.post` commit with a legitimately signed row targeting the clobbered dump room must refuse.
    let good_prep = call_op(
        &duty,
        "chat.post_prepare",
        json!({
            "verb": "post",
            "args": ["--room", "ops", "signed body"],
            "id": "aa1100000004",
        }),
        &alice.caller,
    )
    .unwrap();
    assert!(good_prep.get("sign_hex").is_some(), "valid prep failed: {good_prep}");
    let sign_bytes = hex_decode_lower(good_prep["sign_hex"].as_str().unwrap()).unwrap();
    let sig = hex_encode(&ed25519_sign(&alice.seed, &sign_bytes));
    let bad_commit = call_op(
        &duty,
        "chat.post",
        json!({"room": &dump, "row": good_prep["row"], "sig": sig}),
        &alice.caller,
    )
    .unwrap();
    assert_eq!(bad_commit["rc"], 2, "direct chat.post to clobbered dump room must refuse: {bad_commit}");
    assert!(
        jsonl_files(&chat_dir).is_empty(),
        "no junk room log may exist after refused direct commit: {:?}",
        jsonl_files(&chat_dir)
    );
}

#[test]
fn refuses_whitespace_control_chars_punctuation_and_overlong_room_names() {
    let scratch = Scratch::new("malformed");
    let chat_dir = scratch.0.join("chat");
    std::fs::create_dir_all(chat_dir.join("dm")).unwrap();
    let duty = ChatDuty::new(&chat_dir, &scratch.0);
    let alice = make_seat("alice", 0x22);

    let overlong = "a".repeat(65);
    let overlong_hash = format!("#{}", "b".repeat(65));
    let bad_rooms: Vec<(&str, &str)> = vec![
        ("space inside", "ops room"),
        ("leading space", " ops"),
        ("trailing space", "ops "),
        ("newline", "ops\nhello"),
        ("carriage return", "ops\rhello"),
        ("tab", "ops\thello"),
        ("ansi escape", "ops\x1b[31m"),
        ("bell control", "ops\x07"),
        ("path traversal", "../etc/passwd"),
        ("slash", "ops/sub"),
        ("double hash", "##fleet-rebuild"),
        ("bare hash", "#"),
        ("dot", "."),
        ("dotdot", ".."),
        ("leading underscore", "_ops"),
        ("hash then dash", "#-ops"),
        ("hash then dot", "#.ops"),
        ("brackets", "[4449]"),
        ("at sign", "@bob"),
        ("colon", "ops:1"),
        ("65 chars", &overlong),
        ("# + 65 chars", &overlong_hash),
    ];

    for (idx, (label, raw)) in bad_rooms.iter().enumerate() {
        let id = format!("bb22{:08x}", idx + 1);
        let prep = call_op(
            &duty,
            "chat.post_prepare",
            json!({
                "verb": "post",
                "args": ["--room", raw, "test body"],
                "id": id,
            }),
            &alice.caller,
        )
        .unwrap();
        assert_eq!(
            prep["rc"], 2,
            "case {label:?} ({raw:?}) must be refused, got: {prep}"
        );
    }

    assert!(
        jsonl_files(&chat_dir).is_empty(),
        "no room logs may be created for malformed rooms: {:?}",
        jsonl_files(&chat_dir)
    );
}

#[test]
fn preserves_legitimate_rooms_hash_prefix_melds_and_dms() {
    let scratch = Scratch::new("valid");
    let chat_dir = scratch.0.join("chat");
    std::fs::create_dir_all(chat_dir.join("dm")).unwrap();
    std::fs::write(
        chat_dir.join(".roster.json"),
        json!({"alice": {"home_room": "ops"}, "bob": {"home_room": "ops"}}).to_string(),
    )
    .unwrap();
    let duty = ChatDuty::new(&chat_dir, &scratch.0);
    let alice = make_seat("alice", 0x33);

    let max64 = "a".repeat(64);
    let max64_hash = format!("#{}", "c".repeat(64));
    let slug60_a = "a".repeat(60);
    let slug60_c = "c".repeat(60);
    let valid_cases: Vec<(&str, &str)> = vec![
        ("my-room", "my-room"),
        ("#fleet-rebuild", "fleet-rebuild"),
        (
            "meld-0-standing-example-alpha-claude-example-beta-seat-ds41f",
            "meld-0-standing-example-alpha-claude-example-beta-seat-ds41f",
        ),
        ("chan-example_mo59mo32_1_uruc7", "chan-example_mo59mo32_1_uruc7"),
        ("v1.2-ops", "v1-2-ops"),
        ("MyRoom", "myroom"),
        (&max64, &slug60_a),
        (&max64_hash, &slug60_c),
    ];

    for (idx, (input, expected_slug)) in valid_cases.iter().enumerate() {
        let id = format!("cc33{:08x}", idx + 1);
        let prep = call_op(
            &duty,
            "chat.post_prepare",
            json!({
                "verb": "post",
                "args": ["--room", input, "legitimate post"],
                "id": id,
            }),
            &alice.caller,
        )
        .unwrap();
        assert!(
            prep.get("sign_hex").is_some(),
            "valid room {input:?} was unexpectedly refused: {prep}"
        );
        let posted = sign_and_post(&duty, &alice, &prep);
        assert_eq!(posted["rc"], 0, "commit failed for {input:?}: {posted}");
        assert_eq!(posted["wrote"], true, "commit did not write for {input:?}: {posted}");
        assert!(
            chat_dir.join(format!("{expected_slug}.jsonl")).is_file(),
            "expected room file {expected_slug}.jsonl for input {input:?}"
        );
    }

    // DMs continue to work cleanly without interference from room validation.
    let dm_prep = call_op(
        &duty,
        "chat.post_prepare",
        json!({
            "verb": "dm",
            "args": ["bob", "private hello"],
            "id": "cc33000000ff",
        }),
        &alice.caller,
    )
    .unwrap();
    assert!(dm_prep.get("sign_hex").is_some(), "DM prepare failed: {dm_prep}");
    let dm_posted = sign_and_post(&duty, &alice, &dm_prep);
    assert_eq!(dm_posted["rc"], 0, "DM commit failed: {dm_posted}");
    assert_eq!(dm_posted["wrote"], true);
}
