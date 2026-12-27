//! The rooms are a RAM bus: a reboot empties the roster, every seat's read positions, its acks and the redaction ledgers,
//! and the journal carries none of them. At the front's start, while the boot restore is still owed (the bus's
//! `.restored-this-boot` sentinel absent), the roster and the kept families come back from `chat.durable_dir` before
//! the clock runs any pass. A cursor comes back as it was kept, naming the room file the reboot took; the journal restore
//! that follows (`rotate_flush::restore_journal`) writes each room's new file and, in the same cursor transaction, puts
//! each of the room's cursors after its row there (`rotate::reanchor_plan`), so no seat is left on a dead inode. Then
//! `timer:pass:chat-positions` keeps the copy every `chat.positions_keep_every_s`.

use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_chat::store::ChatStore;
use std::path::Path;
use std::time::Duration;

/// What the start put back: (roster rows, {family: files}); returns `Err` loudly if either
/// durable copy fails to restore so startup never stamps `.restored-this-boot` over a lost roster
/// or wiped cursors/acks.
pub fn put_back_at_start(store: &ChatStore) -> Result<Option<String>, String> {
    if store.restored_sentinel().exists() {
        return Ok(None);
    }
    let roster = fleetd_chat::positionkeep::put_back_roster(store)
        .map_err(|e| format!("roster put-back failed: {e}"))?;
    let positions = fleetd_chat::positionkeep::put_back(store)
        .map_err(|e| format!("positions put-back failed: {e}"))?;
    Ok(Some(format!("roster {roster} rows; positions {positions:?}")))
}

struct KeepPass {
    store: ChatStore,
    keeper: fleetd_chat::positionkeep::Keeper,
}

/// Upper bound on safe relative keep intervals (100 years): prevents `Duration::from_secs_f64` panic on huge floats.
const MAX_KEEP_EVERY_S: f64 = 3_153_600_000.0;

fn keep_duration(s: f64) -> Option<Duration> {
    if !s.is_finite() || s <= 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(s.min(MAX_KEEP_EVERY_S)).ok()
}

fn every(store: &ChatStore) -> Option<Duration> {
    keep_duration(store.settings().number("chat.positions_keep_every_s"))
}

fn off_recheck() -> Duration {
    Duration::from_secs_f64(fleetd_chat::flushwatch::FLOOR_S) // duration-secs-f64-allow: compile-time constant FLOOR_S
}

impl Body for KeepPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let Some(next) = every(&self.store) else {
            ctx.wake_in(off_recheck());
            return Outcome::Unchanged;
        };
        ctx.wake_in(next);
        match fleetd_bones::clock::note_spent("positions_keep", || self.keeper.keep(&self.store)) {
            Ok(0) => Outcome::Unchanged,
            Ok(_) => Outcome::Changed,
            Err(e) => Outcome::Failed(format!("positions not kept: {e}")),
        }
    }
}

struct Tagged(ChatStore);

impl Body for Tagged {
    fn run(&mut self, _: &mut Ctx) -> Outcome { Outcome::Unchanged }
    fn query(&self, _: &[String]) -> Option<Vec<String>> { Some(fleetd_chat::tags::lines(&self.0)) }
}

struct RapidMelds(ChatStore);

impl Body for RapidMelds {
    fn run(&mut self, _: &mut Ctx) -> Outcome { Outcome::Unchanged }
    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        Some(fleetd_chat::meld::rapid_melds_lines(&self.0, args))
    }
}

struct Dissent(ChatStore);

impl Body for Dissent {
    fn run(&mut self, _: &mut Ctx) -> Outcome { Outcome::Unchanged }
    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        Some(fleetd_chat::meld::dissent_lines(&self.0, args))
    }
}

/// Put back what a reboot took (synchronously, before the clock starts), then mount the keeper.
pub fn mount(bones: &fleetd_bones::Bones, global: &Path, chat_dir: &Path, state_root: &Path) -> Result<(), String> {
    let store = ChatStore::new(chat_dir, state_root).with_settings_root(global);
    if let Some(said) = put_back_at_start(&store).map_err(|e| format!("duty 9 chat-durable: {e}"))? {
        eprintln!("fleetd chat-durable: put back at start: {said}");
    }
    bones.project("tagged", 9, Mount {
        inputs: Vec::new(), due_in: None, at_start: false,
        doc: "rows sealed by their tag and rows that went as speech, by sender".into(),
        body: Box::new(Tagged(store.clone())),
    }).map_err(|e| format!("duty 9 tagged: {e}"))?;
    bones.project("rapid-melds", 9, Mount {
        inputs: Vec::new(), due_in: None, at_start: false,
        doc: "each rapid meld's end: outcome, seconds first line to end, lines and families per party, and whether a meld chunk followed [--last N] [--json]".into(),
        body: Box::new(RapidMelds(store.clone())),
    }).map_err(|e| format!("duty 9 rapid-melds: {e}"))?;
    bones.project("dissent", 9, Mount {
        inputs: Vec::new(), due_in: None, at_start: false,
        doc: "melds that closed without AGREED or judged SPLIT, each open until a later meld on the same topic AGREES [--days N] [--all] [--json]".into(),
        body: Box::new(Dissent(store.clone())),
    }).map_err(|e| format!("duty 9 dissent: {e}"))?;
    let due_in = Some(every(&store).unwrap_or_else(off_recheck));
    bones
        .mount("timer:pass:chat-positions", Mount {
            inputs: Vec::new(),
            due_in,
            at_start: false,
            doc: "keeps every seat's read positions, acks and redaction ledgers in chat.durable_dir, beside the roster's copy".into(),
            body: Box::new(KeepPass { store, keeper: fleetd_chat::positionkeep::Keeper::new() }),
        })
        .map_err(|e| format!("duty 9 chat-positions: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_puts_back_only_while_the_boot_restore_is_owed() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("chatkeep-{}-{nanos}", std::process::id()));
        let chat = root.join("chat");
        std::fs::create_dir_all(chat.join("state/cursor")).unwrap();
        std::fs::write(chat.join("state/cursor/ops~a.json"), "{}\n").unwrap();
        let store = ChatStore::new(&chat, &root);
        fleetd_chat::positionkeep::Keeper::new().keep(&store).unwrap();
        std::fs::remove_dir_all(&chat).unwrap();
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::write(store.restored_sentinel(), "").unwrap();
        assert_eq!(put_back_at_start(&store).unwrap(), None, "a bus this boot already restored is left alone");
        assert!(!chat.join("state/cursor/ops~a.json").exists());
        std::fs::remove_file(store.restored_sentinel()).unwrap();
        let said = put_back_at_start(&store).unwrap().unwrap();
        assert!(said.contains("cursor"), "{said}");
        assert!(chat.join("state/cursor/ops~a.json").is_file());
        // Corrupt durable copy must fail loudly instead of being swallowed at startup.
        std::fs::remove_dir_all(&chat).unwrap();
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::write(root.join("chat-durable/.positions.json"), "{\"v\": 99}").unwrap();
        assert!(put_back_at_start(&store).is_err(), "corrupt durable copy must fail start loudly");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_mounted_pass_writes_positions_on_the_live_clock_using_global_settings() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("chatkeep-clock-{}-{nanos}", std::process::id()));
        let global = root.join("global");
        let state_root = global.join("fleetd-front");
        let chat = state_root.join("chat");
        std::fs::create_dir_all(chat.join("state/cursor")).unwrap();
        std::fs::write(chat.join("state/cursor/ops~seat-a.json"), "{\"off\":77}\n").unwrap();
        // Put a custom durable dir in global/settings.json (not state_root/settings.json) to prove settings_root(global).
        std::fs::write(
            global.join("settings.json"),
            "{\"chat.durable_dir\": \"kept-durable\", \"chat.positions_keep_every_s\": 60}\n",
        )
        .unwrap();
        let bones = fleetd_bones::Bones::start(&global).unwrap();
        mount(&bones, &global, &chat, &state_root).unwrap();
        let id = "timer:pass:chat-positions";
        bones.ask(id).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let outcome = loop {
            let job = bones.job(id).unwrap();
            if job.runs >= 1 {
                break job.last.map(|r| format!("{:?}", r.outcome)).unwrap_or_default();
            }
            assert!(std::time::Instant::now() < deadline, "live clock never ran {id}");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(outcome, "Changed", "first pass on live clock must write durable positions: {outcome}");
        let kept = state_root.join("kept-durable/.positions.json");
        assert!(kept.is_file(), "pass must write to global-configured chat.durable_dir: {}", kept.display());
        let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&kept).unwrap()).unwrap();
        assert_eq!(doc["families"]["cursor"]["ops~seat-a.json"], "{\"off\":77}\n");
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn positions_keeper_rearms_when_disabled_and_resumes_when_reenabled() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("chatkeep-off-{}-{nanos}", std::process::id()));
        let global = root.join("global");
        let state_root = global.join("fleetd-front");
        let chat = state_root.join("chat");
        std::fs::create_dir_all(chat.join("state/cursor")).unwrap();
        std::fs::write(chat.join("state/cursor/ops~seat-a.json"), "{\"off\":77}\n").unwrap();
        let settings_path = global.join("settings.json");
        let write_every = |tag: &str, every_s: i64| {
            let tmp = global.join(format!(".settings-{tag}.tmp"));
            std::fs::write(
                &tmp,
                serde_json::json!({"chat.durable_dir": "kept-durable", "chat.positions_keep_every_s": every_s}).to_string(),
            )
            .unwrap();
            std::fs::rename(&tmp, &settings_path).unwrap();
        };
        write_every("mount-off", 0);
        let bones = fleetd_bones::Bones::start(&global).unwrap();
        mount(&bones, &global, &chat, &state_root).unwrap();
        let id = "timer:pass:chat-positions";
        assert!(
            bones.job(id).unwrap().due.is_some(),
            "mounted keeper must schedule a re-check even when chat.positions_keep_every_s is 0"
        );
        let run = |want: u64| {
            bones.ask(id).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let job = bones.job(id).unwrap();
                if job.runs >= want {
                    return job;
                }
                assert!(std::time::Instant::now() < deadline, "live clock never reached {want} runs for {id}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let kept = state_root.join("kept-durable/.positions.json");
        let first = run(1);
        assert_eq!(first.last.as_ref().map(|r| &r.outcome), Some(&Outcome::Unchanged));
        assert!(!kept.exists(), "off keeper must not write durable positions");
        assert!(first.due.is_some(), "off keeper must re-arm wake_in so re-enabling works without restart");

        write_every("reenabled", 60);
        let second = run(2);
        assert_eq!(second.last.as_ref().map(|r| &r.outcome), Some(&Outcome::Changed));
        assert!(kept.is_file(), "re-enabled keeper must write durable positions");
        assert!(second.due.is_some());

        write_every("runtime-off", 0);
        let third = run(3);
        assert_eq!(third.last.as_ref().map(|r| &r.outcome), Some(&Outcome::Unchanged));
        assert!(third.due.is_some(), "toggling keeper off at runtime must keep re-arming wake_in");

        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn keep_duration_bounds_huge_and_non_positive_values_without_panicking() {
        assert_eq!(keep_duration(0.0), None);
        assert_eq!(keep_duration(-10.0), None);
        assert_eq!(keep_duration(f64::NAN), None);
        assert_eq!(keep_duration(f64::INFINITY), None);
        assert_eq!(keep_duration(60.0), Some(Duration::from_secs(60)));
        assert_eq!(keep_duration(1e30), Some(Duration::from_secs(MAX_KEEP_EVERY_S as u64)));
        assert_eq!(keep_duration(f64::MAX), Some(Duration::from_secs(MAX_KEEP_EVERY_S as u64)));
    }

    #[test]
    fn fleet_q_rapid_melds_reads_records_and_chunk_followup() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("chatkeep-rapid-{}-{nanos}", std::process::id()));
        let global = root.join("global");
        let state_root = global.join("fleetd-front");
        let chat = state_root.join("chat");
        std::fs::create_dir_all(chat.join("rooms")).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();

        let bones = fleetd_bones::Bones::start(&global).unwrap();
        mount(&bones, &global, &chat, &state_root).unwrap();

        let list = bones.cli(&["q".to_string()]);
        assert_eq!(list.rc, 0, "{list:?}");
        assert!(list.lines.iter().any(|l| l.starts_with("rapid-melds")), "q listing missing rapid-melds: {:?}", list.lines);

        let empty = bones.cli(&["q".to_string(), "rapid-melds".to_string()]);
        assert_eq!(empty.rc, 0, "{empty:?}");
        assert_eq!(
            empty.lines,
            vec!["rapid melds: none recorded yet (`fleet chat meld rapid ROOM --open QUESTION` opens one; its end writes the record)"]
        );

        let room = "meld-1000000009";
        let rec = serde_json::json!({
            "v": 1, "id": "abcd1234", "room": room, "opener": "seat-a", "question": "ship it?",
            "opened_at": 1_000_000_000.0, "until": 1_000_000_600,
            "parties": [
                {"party": "seat-a", "family": "claude", "lines": 1},
                {"party": "seat-b", "family": "codex", "lines": 1}
            ],
            "lines": 2, "outcome": "agreed", "what": "yes",
            "first_line_at": 1_000_000_002.0, "ended_at": 1_000_000_010.0, "seconds": 8.0,
            "longest_gap": null, "silent": []
        });
        std::fs::write(global.join(".state/rapid-melds.jsonl"), format!("{rec}\n")).unwrap();
        let store = ChatStore::new(&chat, &state_root).with_settings_root(&global);
        let chunk = serde_json::json!({
            "id": "m1", "from": "seat-a", "text": "[MELD e:1] carrying on",
            "ksig": {"at": 1_000_000_025i64 * 1_000_000_000}
        });
        std::fs::write(store.room_path(room), format!("{chunk}\n")).unwrap();

        let ans = bones.cli(&["q".to_string(), "rapid-melds".to_string()]);
        assert_eq!(ans.rc, 0, "{ans:?}");
        assert_eq!(ans.lines.len(), 2, "{ans:?}");
        assert!(ans.lines[1].contains("r:abcd1234 meld-1000000009 agreed"), "{:?}", ans.lines);
        assert!(ans.lines[1].contains("chunk after: seat-a +15s"), "{:?}", ans.lines);

        let json_ans = bones.cli(&["q".to_string(), "rapid-melds".to_string(), "--json".to_string()]);
        assert_eq!(json_ans.rc, 0, "{json_ans:?}");
        let doc: serde_json::Value = serde_json::from_str(&json_ans.lines[0]).unwrap();
        assert_eq!(doc["followed_by_chunk"], "seat-a +15s");

        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fleet_q_dissent_reads_the_open_dissent_index() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("chatkeep-dissent-{}-{nanos}", std::process::id()));
        let global = root.join("global");
        let state_root = global.join("fleetd-front");
        let chat = state_root.join("chat");
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();

        let bones = fleetd_bones::Bones::start(&global).unwrap();
        mount(&bones, &global, &chat, &state_root).unwrap();

        let list = bones.cli(&["q".to_string()]);
        assert_eq!(list.rc, 0, "{list:?}");
        assert!(list.lines.iter().any(|l| l.starts_with("dissent")), "q listing missing dissent: {:?}", list.lines);

        let empty = bones.cli(&["q".to_string(), "dissent".to_string()]);
        assert_eq!(empty.rc, 0, "{empty:?}");
        assert_eq!(empty.lines, vec!["no split or non-AGREED melds in the last 30d"]);

        // One meld epoch whose two sides closed without agreement: a dissent, open until a later
        // meld on "ship the cache?" AGREES.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        let at = fleetd_infra::time::epoch_ts(now - 3600);
        let block = |outcome: &str| {
            let fals = if outcome == "AGREED" { " | FALSIFIERS: unit tests" } else { "" };
            format!("MELD OUTCOME: {outcome} | BAR: main no redder{fals} | FINDINGS: none | TIP: design | NEXT: none")
        };
        let room = "meld-1-ship-it";
        let rows = [
            serde_json::json!({"id": "s", "from": "seat-a", "ts": at, "text": "[MELD e:1] PROBLEM: ship the cache? | convener=seat-a invited=seat-b | NORMS: style=pair stall=30m abandon=4h quote=off | MELD DISCIPLINE: take turns [HOLD]"}),
            serde_json::json!({"id": "a", "from": "seat-a", "ts": at, "meld_marker": "DONE", "text": format!("[MELD e:1] {} [DONE]", block("SPLIT"))}),
            serde_json::json!({"id": "b", "from": "seat-b", "ts": at, "meld_marker": "DONE", "text": format!("[MELD e:1] {} [DONE]", block("AGREED"))}),
        ];
        let store = ChatStore::new(&chat, &state_root).with_settings_root(&global);
        std::fs::write(store.room_path(room), rows.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();

        let ans = bones.cli(&["q".to_string(), "dissent".to_string()]);
        assert_eq!(ans.rc, 0, "{ans:?}");
        assert_eq!(ans.lines.len(), 2, "{ans:?}");
        assert!(ans.lines[0].starts_with("dissents in the last 30d: 1 found (1 open, 0 resolved since; 1 never re-raised; none older than 7d)"), "{}", ans.lines[0]);
        assert!(ans.lines[1].contains("OPEN") && ans.lines[1].contains("meld-1-ship-it e1") && ans.lines[1].contains("ship the cache?") && ans.lines[1].contains("never re-raised"), "{:?}", ans.lines);

        let json_ans = bones.cli(&["q".to_string(), "dissent".to_string(), "--json".to_string()]);
        assert_eq!(json_ans.rc, 0, "{json_ans:?}");
        let doc: serde_json::Value = serde_json::from_str(&json_ans.lines[0]).unwrap();
        assert_eq!(doc["open"], true);
        assert_eq!(doc["kind"], "closed");
        assert_eq!(doc["topic"], "ship the cache?");

        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }
}
