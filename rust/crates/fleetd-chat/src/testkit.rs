
use serde_json::{json, Value};
use crate::store::ChatStore;

pub(crate) fn write_seen_world(store: &ChatStore, sender: &str, ts: i64) {
    write_roster(store, json!({
        sender: {},
        "seat-engaged": {"last_seen": (ts + 300) as f64, "session": "sess-engaged"},
        "seat-idle": {"last_seen": (ts + 300) as f64, "session": "sess-idle"},
        "seat-unseen": {"last_seen": (ts - 100) as f64},
    }));
    for (session, edges) in [
        ("sess-engaged", json!({"call-at": (ts + 600) as f64, "turn-opened-at": (ts + 500) as f64, "turn-ended-at": (ts + 400) as f64})),
        ("sess-idle", json!({"call-at": (ts - 1000) as f64, "turn-ended-at": (ts - 2000) as f64})),
    ] {
        write_hook_edges(store, session, edges);
    }
}

/// Write `room`'s rows (one JSON object per line) under the store's chat dir.
pub(crate) fn write_room_rows(store: &ChatStore, room: &str, rows: &[Value]) {
    let path = store.room_path(room);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body: String = rows.iter().map(|r| format!("{r}\n")).collect();
    std::fs::write(&path, body).unwrap();
}

/// Write `<chat>/.roster.json` from a whole document value.
pub(crate) fn write_roster(store: &ChatStore, doc: Value) {
    std::fs::create_dir_all(store.chat_dir.join(".roster.json").parent().unwrap()).unwrap();
    std::fs::write(store.chat_dir.join(".roster.json"), doc.to_string()).unwrap();
}

/// Write the seat's hook record `<global>/.state/reflex-state/<session>/counters.json` from `edges`.
pub(crate) fn write_hook_edges(store: &ChatStore, session: &str, edges: Value) {
    let dir = store
        .fleet_global()
        .join(".state")
        .join("reflex-state")
        .join(session);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("counters.json"), edges.to_string()).unwrap();
}
