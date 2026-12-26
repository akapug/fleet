//! A real chat store for the follower's pages, so a host under test delivers one as the hub does: `machine_page` refuses
//! whatever is not one sealed ask of that seat under that key. The land driver's handover page went out as plain text and
//! never arrived, while its test's host took any text.

use fleetd_chat::store::ChatStore;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

pub struct PageInbox { root: PathBuf }

impl PageInbox {
    /// An empty store that `seat` has joined.
    pub fn of(seat: &str) -> Self {
        let root = std::env::temp_dir().join(format!("page-inbox-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("chat")).expect("chat dir");
        fs::write(root.join("chat/.roster.json"), serde_json::json!({seat: {}}).to_string()).expect("roster");
        Self { root }
    }

    pub fn deliver(&self, to: &str, text: &str, key: &str) -> Result<(), String> {
        let store = ChatStore::new(self.root.join("chat"), &self.root);
        fleetd_chat::post::machine_page(&store, "bones", to, text, key, None).map(|_| ()).map_err(|e| e.to_string())
    }
}

impl Drop for PageInbox {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
}
