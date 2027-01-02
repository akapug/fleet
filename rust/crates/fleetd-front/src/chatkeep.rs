//! The rooms are a RAM bus: a reboot empties the roster, every seat's read positions, its acks and the redaction ledgers,
//! and the journal carries none of them. At the front's start, while the boot restore is still owed (the bus's
//! `.restored-this-boot` sentinel absent), the roster and the kept families come back from `chat-durable` before
//! the clock runs any pass. A cursor comes back as it was kept, naming the room file the reboot took; the journal restore
//! that follows (`rotate_flush::restore_journal`) writes each room's new file and, in the same cursor transaction, puts
//! each of the room's cursors after its row there (`rotate::reanchor_plan`), so no seat is left on a dead inode. Then
//! `timer:pass:chat-positions` keeps the copy every 180 s.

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

fn every() -> Duration {
    Duration::from_secs(fleetd_chat::store::ChatStore::POSITIONS_KEEP_EVERY_S as u64)
}

impl Body for KeepPass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(every());
        let dropped = match fleetd_bones::clock::note_spent("positions_drop", || {
            fleetd_chat::positionkeep::drop_unheld(&self.store, fleetd_chat::positionkeep::DROP_MIN_GAP_S)
        }) {
            Ok(n) => n,
            Err(e) => {
                eprintln!("fleetd chat-positions: read positions not dropped: {e}");
                0
            }
        };
        match fleetd_bones::clock::note_spent("positions_keep", || self.keeper.keep(&self.store)) {
            Ok(0) if dropped == 0 => Outcome::Unchanged,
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
    let due_in = Some(every());
    bones
        .mount("timer:pass:chat-positions", Mount {
            inputs: Vec::new(),
            due_in,
            at_start: false,
            doc: "keeps every seat's read positions, acks and redaction ledgers in chat-durable, beside the roster's copy".into(),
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
        // Write an empty settings.json under global to verify mount wires settings_root(global).
        std::fs::write(
            global.join("settings.json"),
            "{}\n",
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
        let kept = state_root.join("chat-durable/.positions.json");
        assert!(kept.is_file(), "pass must write to chat-durable: {}", kept.display());
        let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&kept).unwrap()).unwrap();
        assert_eq!(doc["families"]["cursor"]["ops~seat-a.json"], "{\"off\":77}\n");
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

}
