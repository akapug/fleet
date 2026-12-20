//! Keyed machine DMs from the front's own services, served by duty 9. Duty 4's conflict door (a land refused by a merge
//! conflict tells the lane's author through [`fleetd_gates::land::lander::Tell`], land/lander/conflict.rs) and duty 5's
//! BNW watch (a marked row past its window wakes its holder, fleetd_bones::bnw) each write into the recipient's DM lane.
//! The front owns every duty, so it is the one place that joins them.

use fleetd_chat::store::{dm_room, ChatStore};
use fleetd_gates::land::lander::Tell;
use fleetd_gates::land::ports::RoomPost;
use std::path::Path;
use std::sync::Arc;

/// The machine sender a land's conflict DM is written from (VERIFY).
const LAND: &str = "auto-land";
/// The machine sender the bones kernel's wakes are written from (STATUS).
const BONES: &str = "bones";
const AUTOSWITCH: &str = "autoswitch";
const SEAT_EVENTS: &str = "seat-events";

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

pub fn bones_room(chat_dir: &Path, state_root: &Path) -> fleetd_seats::duty::RoomNotice {
    let door = MachineTell { store: ChatStore::new(chat_dir, state_root), sender: BONES };
    Arc::new(move |room: &str, text: &str, key: &str| door.post_room(room, text, Some(key)))
}

/// The commit names the author at landing. Keep that evidence and the obligation id intact,
/// but resolve the inbox on each attempt, before sealing the ask for exactly that recipient.
pub(super) fn readiness_page(chat_dir: &Path, state_root: &Path, seats: Arc<fleetd_seats::SeatsDuty>) -> fleetd_bones::bnw::Tell {
    let chat = chat_dir.to_path_buf();
    let state = state_root.to_path_buf();
    Arc::new(move |author, body, id| {
        let current = seats.current_name_of()(author).transpose().map_err(|(_, why)| why)?;
        let to = current.as_deref().unwrap_or(author);
        let text = fleetd_release::releaselag::render_page(id, to, body);
        release_page(&chat, &state, to, &text, id)
    })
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
    #[test]
    fn owner_wait_reopening_the_store_delivers_one_row_per_due() {
        use fleetd_chat::store::{dm_room, ChatStore};
        use fleetd_tasks::resident::ownerwait::{Late, LeadOf, pass};
        let root = std::env::temp_dir().join(format!("owner-wait-{}", std::process::id()));
        let chat = root.join("chat");
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::write(chat.join(".roster.json"), r#"{"project-lead":{}}"#).unwrap();
        let lead: LeadOf = std::sync::Arc::new(|_| Ok("project-lead".into()));
        let page = |due, title: &str| {
            let row = Late { id: "task/42".into(), project: "demo".into(), title: title.into(), due };
            // Rebuild both the pass's memory and its chat handle on every delivery.
            pass(&[row], "Quinn", &mut Default::default(), &lead, &super::bones(&chat, &root)).unwrap();
        };
        let count = || fleetd_chat::read::read_room_all(&ChatStore::new(&chat, &root), &dm_room("project-lead")).unwrap().len();
        page(100.0, "choose");
        page(100.0, "choose");
        page(100.0, "edited title");
        assert_eq!(count(), 1);
        page(200.0, "edited title");
        assert_eq!(count(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn readiness_retries_the_same_obligation_at_the_authors_current_inbox() {
        use fleetd_chat::store::{dm_room, ChatStore};
        use std::fs;
        let root = std::env::temp_dir().join(format!("readiness-author-{}", std::process::id()));
        let state = root.join(".state");
        let chat = state.join("chat");
        fs::create_dir_all(&chat).unwrap();
        let seats = std::sync::Arc::new(fleetd_seats::SeatsDuty::new(&root, &state, Some(chat.clone())));
        let page = super::readiness_page(&chat, &state, seats);
        let store = ChatStore::new(&chat, &state);
        let key = "ready-not-live/example";
        let send = || page("old-author", "switch still off", key);
        fs::write(chat.join(".roster.json"), r#"{"new-author":{}}"#).unwrap();
        assert!(send().unwrap_err().contains("recipient UNKNOWN"));
        fs::write(state.join("actors.json"), r#"{"by_name":{"old-author":"a","new-author":"a"},"actors":{"a":{"canonical_name":"new-author"}}}"#).unwrap();
        fs::write(chat.join(".roster.json"), r#"{"another":{}}"#).unwrap();
        assert!(send().unwrap_err().contains("recipient UNKNOWN"));
        fs::write(chat.join(".roster.json"), r#"{"new-author":{}}"#).unwrap();
        send().unwrap();
        send().unwrap();
        page("new-author", "switch still off", key).unwrap();
        assert!(!store.room_path(&dm_room("old-author")).exists());
        let rows = fleetd_chat::read::read_room_all(&store, &dm_room("new-author")).unwrap();
        assert_eq!(rows.len(), 1);
        let row = serde_json::to_value(&rows[0]).unwrap();
        assert_eq!(row["dm"], "new-author");
        assert_eq!(row["text"], fleetd_release::releaselag::render_page(key, "new-author", "switch still off"));
        fs::remove_dir_all(root).unwrap();
    }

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
        assert_eq!(post("proj-alpha", "[fleet boot] @proj-lead: could not start", key), Ok(()));
        assert_eq!(post("proj-alpha", "[fleet boot] @proj-lead: could not start", key), Ok(()), "the same key and words answer the row on disk");
        let store = ChatStore::new(&chat, &state);
        let room = std::fs::read_to_string(store.room_path("proj-alpha")).unwrap_or_default();
        assert!(room.contains("could not start"), "the row is in the project room: {room:?}");
        let inbox = std::fs::read_to_string(store.room_path(&dm_room("proj-alpha"))).unwrap_or_default();
        assert!(inbox.is_empty(), "nothing was written into a like-named seat's inbox: {inbox:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
