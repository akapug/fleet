//! Keyed machine DMs from the front's own services, served by duty 9. Duty 4's conflict door (a land refused by a merge
//! conflict tells the lane's author through [`fleetd_gates::land::lander::Tell`], land/lander/conflict.rs) and duty 5's
//! BNW watch (a marked row past its window wakes its holder, fleetd_bones::bnw) each write into the recipient's DM lane.
//! The front owns every duty, so it is the one place that joins them.
//!
//! gen3's lander shelled `fleet dm` from the seat's own process, signed with that seat's key, and gen3's bones posted
//! through the resident's deliver. These services run here and hold no seat key, so each DM is a keyed machine row from
//! a subsystem sender (fleetd_chat::store::SUBSYSTEMS), signed by the front's machine key so the reader can check it; its
//! key is the delivery's, so a retry writes nothing new.

use fleetd_chat::store::{dm_room, ChatStore};
use fleetd_gates::land::lander::Tell;
use fleetd_gates::land::ports::RoomPost;
use std::path::Path;
use std::sync::Arc;

/// The machine sender a land's conflict DM is written from (VERIFY).
const LAND: &str = "auto-land";
/// The machine sender the bones kernel's wakes are written from (STATUS).
const BONES: &str = "bones";
/// The machine sender duty 10's account switch writes from (STATUS; gen3 autoswitch.py `post.machine_row(..., "autoswitch")`).
const AUTOSWITCH: &str = "autoswitch";
/// The machine sender duty 6's friction autopilot writes room notices from (STATUS; gen3 seatevents room).
const SEAT_EVENTS: &str = "seat-events";

/// The machine sender the silent-drop pass posts its alert rows from (STATUS; gen3 silentdrop.py `_post`).
pub(crate) const SILENT_DROP: &str = "silent-drop";

/// Duty 10's account switch rows: (room, text, dm, key). A named `dm` writes into that seat's DM lane, else into `room`.
pub type Say = Arc<dyn Fn(&str, &str, Option<&str>, Option<&str>) -> Result<(), String> + Send + Sync>;

struct MachineTell {
    store: ChatStore,
    sender: &'static str,
}

impl MachineTell {
    fn post_room(&self, room: &str, text: &str, key: Option<&str>) -> Result<(), String> {
        let seed = fleetd_chat::agreement::load_machine_seed(&self.store).map_err(|e| format!("the machine key does not read: {e}"))?;
        fleetd_chat::post::machine_row(&self.store, room, self.sender, text, seed.as_ref(), key).map(|_| ()).map_err(|e| e.to_string())
    }

    fn post(&self, to: &str, text: &str, key: Option<&str>) -> Result<(), String> {
        let lane = self.store.resolve_dm_target(&dm_room(to)).map_err(|e| e.to_string())?;
        self.post_room(&lane, text, key)
    }
}

/// Duty 4's door over the chat store at `chat_dir`, its keys under `state_root` (as `ChatDuty::new`).
pub fn tell(chat_dir: &Path, state_root: &Path) -> Arc<dyn Tell> {
    Arc::new(MachineTell { store: ChatStore::new(chat_dir, state_root), sender: LAND })
}

/// Duty 4's room post door for red-cap asks over the same chat store.
pub fn room_post(chat_dir: &Path, state_root: &Path) -> Arc<dyn RoomPost> {
    Arc::new(MachineTell { store: ChatStore::new(chat_dir, state_root), sender: LAND })
}

/// Duty 5's wake over the same store, from the `bones` sender.
pub fn bones(chat_dir: &Path, state_root: &Path) -> fleetd_bones::bnw::Tell {
    let door = MachineTell { store: ChatStore::new(chat_dir, state_root), sender: BONES };
    Arc::new(move |to: &str, text: &str, key: &str| door.post(to, text, Some(key)))
}

/// The same bones door into a ROOM (task/13889: a lead's failed boot start is said in its project's room, not one
/// seat's inbox). Keyed, so a retried notice never doubles.
pub fn bones_room(chat_dir: &Path, state_root: &Path) -> fleetd_seats::duty::RoomNotice {
    let door = MachineTell { store: ChatStore::new(chat_dir, state_root), sender: BONES };
    Arc::new(move |room: &str, text: &str, key: &str| door.post_room(room, text, Some(key)))
}

/// The two release clocks share the keeper lag sender but require an acknowledged-inbox page.
pub fn release_page(chat_dir: &Path, state_root: &Path, to: &str, text: &str, key: &str) -> Result<(), String> {
    let store = ChatStore::new(chat_dir, state_root);
    let seed = fleetd_chat::agreement::load_machine_seed(&store).map_err(|e| format!("the machine key does not read: {e}"))?;
    fleetd_chat::post::machine_page(&store, BONES, to, text, key, seed.as_ref()).map(|_| ()).map_err(|e| e.to_string())
}

/// Duty 10's account switch rows over the same store, from the `autoswitch` sender.
pub fn autoswitch(chat_dir: &Path, state_root: &Path) -> Say {
    let door = MachineTell { store: ChatStore::new(chat_dir, state_root), sender: AUTOSWITCH };
    Arc::new(move |room: &str, text: &str, dm: Option<&str>, key: Option<&str>| match dm {
        Some(to) => door.post(to, text, key),
        None => door.post_room(room, text, key),
    })
}

/// Duty 10's Codex reset notices over the same store, from the `proxywatch` sender.
pub fn proxywatch_post(chat_dir: &Path, state_root: &Path) -> fleetd_planner::NoticePost {
    let door = MachineTell { store: ChatStore::new(chat_dir, state_root), sender: "proxywatch" };
    Arc::new(move |room: &str, text: &str, key: &str| door.post_room(room, text, Some(key)))
}

/// Duty 6's friction autopilot room notices over the same store, from the `seat-events` sender.
pub fn friction_post(chat_dir: &Path, state_root: &Path) -> fleetd_hooks::friction::RoomPoster {
    let door = MachineTell { store: ChatStore::new(chat_dir, state_root), sender: SEAT_EVENTS };
    Arc::new(move |room: &str, text: &str, key: &str| door.post_room(room, text, Some(key)))
}

impl Tell for MachineTell {
    fn tell(&self, to: &str, text: &str, key: &str) -> Result<(), String> {
        self.post(to, text, Some(key))
    }
}

impl RoomPost for MachineTell {
    fn post(&self, room: &str, text: &str, key: &str) -> Result<(), String> {
        self.post_room(room, text, Some(key))
    }
}

#[cfg(test)]
mod tests {
    /// The seat-memory page's door (gen3 seatmem.py `mount` :388-400 over kernel.py `deliver` :377-399), driven against a
    /// scratch chat store: a keyed row is written once; the same key with the same words answers the row on disk; the same
    /// key with other words (the page's text carries the seat's live size) is refused with the reused label a caller reads as
    /// gen3's `Reused` (fleetd_bones::bnw::REUSED), never as an undelivered page.
    #[test]
    fn a_key_already_written_with_other_words_errs_with_the_reused_label() {
        let root = std::env::temp_dir().join(format!("g5-landtell-reused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (chat, state) = (root.join("chat"), root.join("state"));
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let tell = super::bones(&chat, &state);
        let key = "bones/seat-memory/busy/seat-a/conv-a";
        assert_eq!(tell("lead-a", "[ACT] @lead-a seat-a holds 16000 MB", key), Ok(()), "the first page is written");
        assert_eq!(tell("lead-a", "[ACT] @lead-a seat-a holds 16000 MB", key), Ok(()), "the same words answer the row on disk");
        let again = tell("lead-a", "[ACT] @lead-a seat-a holds 16100 MB", key).expect_err("other words under a written key");
        assert!(again.starts_with(fleetd_bones::bnw::REUSED), "{again}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// task/13889: the bones room door writes into the ROOM it is given (a project's room), not into a
    /// like-named seat's inbox, and the same key with the same words answers the row on disk.
    #[test]
    fn the_bones_room_door_posts_into_the_room_it_is_given() {
        use fleetd_chat::store::{dm_room, ChatStore};
        let root = std::env::temp_dir().join(format!("g5-landtell-room-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (chat, state) = (root.join("chat"), root.join("state"));
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let post = super::bones_room(&chat, &state);
        let key = "boot/lead-failed/boot-one/proj-lead";
        assert_eq!(post("fleet-rebuild", "[fleet boot] @proj-lead: could not start", key), Ok(()));
        assert_eq!(post("fleet-rebuild", "[fleet boot] @proj-lead: could not start", key), Ok(()), "the same key and words answer the row on disk");
        let store = ChatStore::new(&chat, &state);
        let room = std::fs::read_to_string(store.room_path("fleet-rebuild")).unwrap_or_default();
        assert!(room.contains("could not start"), "the row is in the project room: {room:?}");
        let inbox = std::fs::read_to_string(store.room_path(&dm_room("fleet-rebuild"))).unwrap_or_default();
        assert!(inbox.is_empty(), "nothing was written into a like-named seat's inbox: {inbox:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
