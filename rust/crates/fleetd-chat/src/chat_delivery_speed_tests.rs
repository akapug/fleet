//! Regression teeth for the live `chat-delivery` 80-90 ms / 5.3 s worst bottleneck.
//!
//! Live measurements on `$FLEET_HOME/_global/fleetd-front/chat` (`hot20`, 27,700 calls):
//! 1. `.roster.json` (157 KB) was read & JSON-parsed uncached on every `roster_checked` / `load_roster_doc` /
//!    `roster_seat` call — 23-60x per single `chat-delivery` boundary pass (~60+ ms).
//! 2. `readop::room_of` -> `minted_projects` read & parsed `registry.json` (84 KB) and ran 291 `canonicalize`
//!    syscalls on every deferred boundary pass (~11 ms).
//! 3. `wake::born_after_join` read a full 512 KB `delivery::window` from offset 0 just to inspect line 1's `ts`.
//! 4. `boundary::pending_rows` (via `held_back`) ignored `wake::carried_position` on uncursored harness sessions,
//!    reading a full 512 KB `delivery::window` from offset 0 instead of from the seat's carried offset near EOF.
//! 5. `wake::furthest` eagerly called `wake::mark(store, room)` (full-file `fs::read` of multi-MB room logs)
//!    even when the cursor already matched the current `(dev, ino)` and never needed a reboot restore marker.

use crate::boundary::{self, Ask};
use crate::cursor::{self, Anchor};
use crate::readop;
use crate::roster;
use crate::store::ChatStore;
use crate::wake;
use serde_json::{json, Map, Value};
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

struct Scratch(PathBuf);
impl Scratch {
    fn new(tag: &str) -> Self {
        let rand = fleetd_infra::crypto::hex_encode(
            &fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0u8; 6]),
        );
        let dir = std::env::temp_dir().join(format!("fleetd-chat-delivery-speed-{tag}-{rand}"));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rchar() -> u64 {
    let io = fs::read_to_string("/proc/thread-self/io").expect("/proc/thread-self/io");
    io.lines()
        .find_map(|l| l.strip_prefix("rchar:"))
        .and_then(|v| v.trim().parse().ok())
        .expect("rchar line")
}

/// Build a ~160 KB roster matching the live 58-seat `.roster.json` shape.
fn big_roster(extra_seat: Option<(&str, &str)>) -> String {
    let mut map = Map::new();
    let pad = "p".repeat(1_800);
    for i in 0..60 {
        let name = if i == 0 {
            "alice".to_string()
        } else {
            format!("seat-{i:02}")
        };
        let sid = format!("native-sess-{i:04}");
        map.insert(
            name,
            json!({
                "joined": "2026-11-15T20:25:05Z",
                "home_room": "proj",
                "session": sid,
                "sessions": [sid],
                "runtime_sessions": {
                    sid: {
                        "joined_at": 1794774305.0,
                        "binding": { "pad": pad }
                    }
                }
            }),
        );
    }
    if let Some((seat, sid)) = extra_seat {
        map.insert(
            seat.to_string(),
            json!({
                "joined": "2026-12-01T00:00:00Z",
                "home_room": "proj",
                "session": sid,
                "sessions": [sid],
            }),
        );
    }
    serde_json::to_string_pretty(&Value::Object(map)).unwrap()
}

fn write_at_eof_cursor(store: &ChatStore, room: &str, seat: &str, session: Option<&str>) {
    let path = store.room_path(room);
    let st = fs::metadata(&path).unwrap();
    let ct = st.ctime() * 1_000_000_000 + st.ctime_nsec();
    let cur = cursor::state(st.dev(), st.ino(), st.size(), None, Some(ct), true, 0, Anchor::Start);
    let _lock = cursor::minting(store, room, seat, session).unwrap();
    cursor::commit(store, room, seat, session, Some(cur.clone()), Some(cur)).unwrap();
}

fn append_rows(path: &Path, count: usize, ts: &str, body_bytes: usize) {
    let mut fh = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    let pad = "x".repeat(body_bytes);
    for i in 0..count {
        let row = json!({
            "id": format!("{:012x}", 0x2000_0000u64 + i as u64),
            "ts": ts,
            "from": "bob",
            "text": format!("msg-{i} {pad}"),
        });
        writeln!(fh, "{row}").unwrap();
    }
}

/// Consolidated live-shape tooth so the 2.1s `statkey::settled` wait runs only once:
/// 1) `boundary::pass_on` over 24 carried-quiet rooms does not re-read the settled 160 KB `.roster.json`.
/// 2) `readop::room_of` does not re-read a settled 85 KB symlinked `registry.json` across repeat calls.
/// 3) `wake::born_after_join` reads only the first line of a 600 KB room log (not 512 KB).
/// 4) `boundary::pass_on` (`held_back` -> `pending_rows`) starts from `carried_position` near EOF, not byte 0.
/// 5) Mutating `.roster.json` or `registry.json` invalidates caches immediately.
#[test]
fn chat_delivery_hot_reads_stay_bounded_and_invalidate() {
    let scratch = Scratch::new("all");
    let chat_dir = scratch.0.join("chat");
    let global_dir = scratch.0.join("global");
    let repo_dir = scratch.0.join("repo-alpha");
    fs::create_dir_all(&chat_dir).unwrap();
    fs::create_dir_all(&global_dir).unwrap();
    fs::create_dir_all(repo_dir.join(".git")).unwrap();
    fs::write(global_dir.join("settings.json"), "{}").unwrap();

    // 1. 160 KB roster
    let roster_path = chat_dir.join(".roster.json");
    let roster_json = big_roster(None);
    assert!(roster_json.len() > 120_000, "fixture roster should match live ~157 KB");
    fs::write(&roster_path, &roster_json).unwrap();

    // 2. 85 KB registry.json behind a symlink (matching live fleetd-front/registry.json)
    let real_reg = scratch.0.join("real-registry.json");
    let mut projects = Map::new();
    projects.insert("alpha-proj".into(), json!({ "path": repo_dir.to_string_lossy() }));
    let rpad = "r".repeat(250);
    for i in 0..250 {
        projects.insert(
            format!("proj-{i:03}"),
            json!({ "path": format!("/nonexistent/repo-{i:03}/{rpad}") }),
        );
    }
    let reg_json = serde_json::to_string_pretty(&json!({ "projects": projects })).unwrap();
    assert!(reg_json.len() > 70_000, "fixture registry should match live ~84 KB");
    fs::write(&real_reg, &reg_json).unwrap();
    std::os::unix::fs::symlink(&real_reg, global_dir.join("registry.json")).unwrap();

    let store = ChatStore::new(&chat_dir, &global_dir);

    // 3. 24 carried-quiet rooms (alice's seat cursor is at EOF; harness session has no cursor)
    for i in 0..24 {
        let name = format!("room-{i:02}");
        append_rows(&store.room_path(&name), 1, "2026-12-06T00:00:00Z", 32);
        write_at_eof_cursor(&store, &name, "alice", None);
    }

    // Shift thread-local clock past statkey's 2s racy window without sleeping.
    let clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));

    // --- Check 1: boundary::pass_on over 24 carried-quiet rooms must not re-read the 160 KB roster per room ---
    let ask_quiet = Ask {
        seat: "alice",
        session: Some("harness-sess-quiet"),
        primary: "room-00",
        sidechain: false, helper_to: None , owner_opened: false};
    let warm = boundary::pass_on(&store, None, None, &ask_quiet, false, None); // warm caches
    assert!(warm.moves.is_empty(), "all 24 rooms are carried-quiet, so no move hold is armed");
    let b0 = rchar();
    let pass = boundary::pass_on(&store, None, None, &ask_quiet, false, None);
    let delta_pass = rchar() - b0;
    assert!(pass.moves.is_empty());
    assert!(
        delta_pass < 64_000,
        "boundary::pass_on over settled carried-quiet rooms read {delta_pass} bytes (expected < 64 KB; uncached roster re-reads > 2.5 MB)"
    );

    // 4. One 600 KB room ("big") whose first row predates alice's join, with alice's seat cursor near EOF
    let big_path = store.room_path("big");
    append_rows(&big_path, 400, "2026-11-01T00:00:00Z", 1_500);
    assert!(fs::metadata(&big_path).unwrap().size() > 600_000);
    write_at_eof_cursor(&store, "big", "alice", None);
    // Append one fresh non-addressing row past alice's seat cursor so `big` is owed for a new harness session.
    append_rows(&big_path, 1, "2026-12-07T00:00:00Z", 64);

    // --- Check 2: readop::room_of must not re-read the 85 KB registry.json across repeat calls ---
    let cwd = repo_dir.to_string_lossy().into_owned();
    assert_eq!(readop::room_of(&global_dir, &cwd).as_deref(), Some("alpha-proj")); // warm cache
    let b0 = rchar();
    for _ in 0..10 {
        assert_eq!(readop::room_of(&global_dir, &cwd).as_deref(), Some("alpha-proj"));
    }
    let delta_reg = rchar() - b0;
    assert!(
        delta_reg < 32_000,
        "10x readop::room_of on settled registry.json read {delta_reg} bytes (expected < 32 KB; uncached reads > 800 KB)"
    );

    // --- Check 3: wake::born_after_join must read only the first line of a 600 KB room, not 512 KB ---
    let b0 = rchar();
    assert!(!wake::born_after_join(&store, "big", "alice"));
    let delta_born = rchar() - b0;
    assert!(
        delta_born < 32_000,
        "wake::born_after_join on a 600 KB room read {delta_born} bytes (expected < 32 KB; 512 KB window reads > 524 KB)"
    );
    // Positive case: a room whose first row is after alice's join still returns true.
    append_rows(&store.room_path("fresh"), 1, "2026-12-07T00:00:00Z", 32);
    assert!(wake::born_after_join(&store, "fresh", "alice"));

    // --- Check 4: pending_rows (via boundary::held_back) must start from carried_position near EOF, not byte 0 ---
    let sc = crate::delivery::seat_scope(&store, "alice");
    let settings = store.settings();
    let b0 = rchar();
    let (_rows, whole) = boundary::pending_rows(&store, &settings, "big", "alice", "harness-sess-big", &sc, None, None);
    let delta_pending = rchar() - b0;
    assert!(whole, "reading 1 row past carried_position must not truncate");
    assert!(
        delta_pending < 64_000,
        "boundary::pending_rows on uncursored harness session with carried_position near EOF read {delta_pending} bytes (expected < 64 KB; offset-0 scan reads > 524 KB)"
    );

    // --- Check 5: Cache invalidation on write ---
    // Restore real clock so the atomic rename is tested inside the racy window.
    drop(clk);
    // Roster write invalidates immediately (even before 2s settle)
    let roster_v2 = big_roster(Some(("zoe", "zoe-sess-99")));
    let tmp = chat_dir.join(".roster.json.tmp");
    fs::write(&tmp, &roster_v2).unwrap();
    fs::rename(&tmp, &roster_path).unwrap();
    let (rows, failed) = roster::roster_checked(&store);
    assert!(!failed);
    assert!(rows.contains_key("zoe"), "roster cache must invalidate immediately after atomic rename");

    // Registry write invalidates immediately
    projects.insert("beta-proj".into(), json!({ "path": repo_dir.to_string_lossy() }));
    projects.remove("alpha-proj");
    let reg_tmp = scratch.0.join("real-registry.json.tmp");
    fs::write(&reg_tmp, serde_json::to_string_pretty(&json!({ "projects": projects })).unwrap()).unwrap();
    fs::rename(&reg_tmp, &real_reg).unwrap();
    assert_eq!(
        readop::room_of(&global_dir, &cwd).as_deref(),
        Some("beta-proj"),
        "registry cache must invalidate immediately after target file update"
    );
}

/// Round 5 tooth (chat-delivery #1 rung by wall time):
/// Under default `chat.wake_coalesce_s = 300`, a dirty room with non-reaching chatter must be read ONCE
/// by `boundary::pass_on` (never twice via `held_back -> pending_rows` + `room_event -> delivery::window`),
/// while preserving exact coalesce behavior for young FYI rows, urgent `[ACT]` rows, and cursorless rooms.
#[test]
fn boundary_pass_dirty_room_reads_window_once_and_preserves_coalesce() {
    let scratch = Scratch::new("r5-dirty-once");
    let chat_dir = scratch.0.join("chat");
    let global_dir = scratch.0.join("global");
    fs::create_dir_all(&chat_dir).unwrap();
    fs::create_dir_all(&global_dir).unwrap();
    fs::write(global_dir.join("settings.json"), r#"{"chat.wake_coalesce_s": 300}"#).unwrap();
    fs::write(chat_dir.join(".roster.json"), big_roster(None)).unwrap();

    let store = ChatStore::new(&chat_dir, &global_dir);
    let room = "proj";
    let rpath = store.room_path(room);
    // Start alice's session cursors after 1 seed row.
    append_rows(&rpath, 1, "2026-12-06T00:00:00Z", 32);
    write_at_eof_cursor(&store, room, "alice", Some("sess-r5"));

    // Append ~340 KB of non-reaching chatter (self-posted rows never reach alice).
    let mut fh = fs::OpenOptions::new().append(true).open(&rpath).unwrap();
    let pad = "q".repeat(1_400);
    for i in 0..220 {
        let row = json!({
            "id": format!("{:012x}", 0x3000_0000u64 + i as u64),
            "ts": "2026-12-07T12:00:00Z",
            "from": "alice",
            "text": format!("self chatter-{i} {pad}"),
        });
        writeln!(fh, "{row}").unwrap();
    }
    drop(fh);
    let appended_bytes = fs::metadata(&rpath).unwrap().size();
    assert!(appended_bytes > 300_000, "fixture must be > 300 KB (got {appended_bytes})");

    let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));

    // Warm roster/settings caches via a cheap call on another quiet session.
    let _ = crate::delivery::seat_scope(&store, "alice");
    let _ = store.settings().int("chat.wake_coalesce_s");

    let ask = Ask { seat: "alice", session: Some("sess-r5"), primary: room, sidechain: false, helper_to: None , owner_opened: false};
    let b0 = rchar();
    let pass = boundary::pass_on(&store, None, None, &ask, false, None);
    let delta = rchar() - b0;
    assert_eq!(pass.outcome, boundary::Outcome::Quiet, "chatter addressed to charlie says nothing to alice");
    assert!(!pass.moves.is_empty(), "pass must stage cursor advance past non-reaching chatter");
    // A single window read reads ~appended_bytes (~330 KB); double-reading (held_back + room_event) reads > 660 KB.
    println!("R5_BOUNDARY_DIRTY_RCHAR: appended={appended_bytes} delta={delta}");
    let limit = appended_bytes + 128_000;
    assert!(
        delta < limit,
        "boundary::pass_on on {appended_bytes} B dirty room read {delta} bytes (expected < {limit}, single window read)"
    );
    boundary::spend(&store, &pass.moves).expect("spend advance");

    // Behavioral parity: a young FYI row addressed to alice MUST still be held back (Quiet, no cursor move).
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let recent_ts = crate::store::format_unix_ts((now_s - 5) as u64);
    {
        let mut fh = fs::OpenOptions::new().append(true).open(&rpath).unwrap();
        let row = json!({
            "id": "abcdef012345",
            "ts": recent_ts,
            "from": "bob",
            "text": "@alice [FYI] quick status update",
        });
        writeln!(fh, "{row}").unwrap();
    }
    let held = boundary::pass_on(&store, None, None, &ask, false, None);
    assert_eq!(held.outcome, boundary::Outcome::Quiet, "young FYI row must be held back by wake_coalesce_s");
    assert!(held.moves.is_empty(), "held-back FYI row must not advance cursor");

    // Behavioral parity: appending a young [ACT] row breaks coalesce immediately and delivers.
    {
        let mut fh = fs::OpenOptions::new().append(true).open(&rpath).unwrap();
        let row = json!({
            "id": "abcdef012346",
            "ts": recent_ts,
            "from": "bob",
            "text": "@alice [ACT] please review now",
        });
        writeln!(fh, "{row}").unwrap();
    }
    let said = boundary::pass_on(&store, None, None, &ask, false, None);
    assert!(
        matches!(said.outcome, boundary::Outcome::Said(ref s) if s.contains("please review now") || s.contains("quick status update")),
        "ACT row must break coalesce immediately: got {:?}",
        said.outcome
    );
    assert!(!said.moves.is_empty(), "delivered row must stage cursor move");
}

/// Round 5 tooth (stop-clean #2 rung by wall time):
/// `stopread::pending` must reuse cached roster + settled per-room `_SEEN` memo on unchanged dirty rooms
/// (cutting repeat read bytes by >95%), and immediately invalidate on new rows, acks, or cursor/settings updates.
#[test]
fn stopread_pending_uses_settled_seen_memo_and_invalidates() {
    let scratch = Scratch::new("r5-stopread-memo");
    let chat_dir = scratch.0.join("chat");
    let global_dir = scratch.0.join("global");
    fs::create_dir_all(&chat_dir).unwrap();
    fs::create_dir_all(&global_dir).unwrap();
    fs::write(global_dir.join("settings.json"), "{}").unwrap();
    fs::write(chat_dir.join(".roster.json"), big_roster(None)).unwrap();

    let store = ChatStore::new(&chat_dir, &global_dir);
    // Two large dirty rooms with non-holding chatter past alice's cursor, plus one holding room.
    for room in ["dirty-a", "dirty-b"] {
        let p = store.room_path(room);
        append_rows(&p, 1, "2026-12-06T00:00:00Z", 32);
        write_at_eof_cursor(&store, room, "alice", Some("sess-stop"));
        let mut fh = fs::OpenOptions::new().append(true).open(&p).unwrap();
        let pad = "z".repeat(1_400);
        for i in 0..160 {
            let row = json!({
                "id": format!("{:012x}", 0x4000_0000u64 + i as u64),
                "ts": "2026-12-07T10:00:00Z",
                "from": "bob",
                "text": format!("@charlie noise-{room}-{i} {pad}"),
            });
            writeln!(fh, "{row}").unwrap();
        }
    }
    let hold_path = store.room_path("hold-room");
    append_rows(&hold_path, 1, "2026-12-06T00:00:00Z", 32);
    write_at_eof_cursor(&store, "hold-room", "alice", Some("sess-stop"));
    {
        let mut fh = fs::OpenOptions::new().append(true).open(&hold_path).unwrap();
        let row = json!({
            "id": "deadbeef0001",
            "ts": "2026-12-07T10:05:00Z",
            "from": "bob",
            "text": "@alice [ACT] hold stop until acked",
        });
        writeln!(fh, "{row}").unwrap();
    }

    // Shift thread-local clock past statkey::RACY_NS (2s) without sleeping.
    let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));

    let first = crate::stopread::pending(&store, "alice", Some("sess-stop"), "dirty-a");
    assert_eq!(first.rows.len(), 1, "must find the one holding row");
    assert_eq!(first.rows[0].0, "hold-room");
    assert_eq!(first.rows[0].1.get("id").and_then(Value::as_str), Some("deadbeef0001"));

    // Repeat 5x with nothing changed: must NOT re-read ~160 KB roster or ~480 KB of dirty rooms per call.
    let b0 = rchar();
    for _ in 0..5 {
        let again = crate::stopread::pending(&store, "alice", Some("sess-stop"), "dirty-a");
        assert_eq!(again.rows.len(), 1);
        assert_eq!(again.rows[0].1.get("id").and_then(Value::as_str), Some("deadbeef0001"));
    }
    let delta = rchar() - b0;
    println!("R5_STOPREAD_5X_RCHAR: delta={delta}");
    assert!(
        delta < 128_000,
        "5x stopread::pending on settled unchanged rooms read {delta} bytes (expected < 128 KB; uncached reads > 3 MB)"
    );

    // Invalidation 1: appending a new [ACT] row to previously quiet `dirty-a` is seen immediately.
    {
        let mut fh = fs::OpenOptions::new().append(true).open(store.room_path("dirty-a")).unwrap();
        let row = json!({
            "id": "deadbeef0002",
            "ts": "2026-12-07T10:06:00Z",
            "from": "bob",
            "text": "@alice [ACT] urgent new task in dirty-a",
        });
        writeln!(fh, "{row}").unwrap();
    }
    let after_append = crate::stopread::pending(&store, "alice", Some("sess-stop"), "dirty-a");
    let ids: Vec<&str> = after_append
        .rows
        .iter()
        .filter_map(|(_, r)| r.get("id").and_then(Value::as_str))
        .collect();
    assert_eq!(ids, vec!["deadbeef0002", "deadbeef0001"], "new row in dirty-a must invalidate memo immediately");

    let ack_path = store.ack_path("hold-room");
    if let Some(p) = ack_path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    {
        let mut fh = fs::OpenOptions::new().create(true).append(true).open(&ack_path).unwrap();
        let ack = json!({
            "row": "deadbeef0001",
            "seat": "alice",
            "state": "done",
            "ts": "2026-12-07T10:07:00Z",
            "note": "handled",
        });
        writeln!(fh, "{ack}").unwrap();
    }
    let after_ack = crate::stopread::pending(&store, "alice", Some("sess-stop"), "dirty-a");
    let ids_after_ack: Vec<&str> = after_ack
        .rows
        .iter()
        .filter_map(|(_, r)| r.get("id").and_then(Value::as_str))
        .collect();
    assert_eq!(ids_after_ack, vec!["deadbeef0002"], "ack ledger write must invalidate stopread memo immediately");
}
