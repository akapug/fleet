//! A seat renamed while it runs keeps the name its start froze in its environ (and its session record) until it
//! restarts; the fact readers read it under its current name from the rename lineage, and leave a name a seat of its
//! own still holds alone.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("hooks-renamed-seat-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".state")).unwrap();
    std::fs::create_dir_all(root.join("chat")).unwrap();
    root
}

/// `fleet seat rename old-seat new-seat`'s lineage: both names point at the actor now called new-seat.
fn renamed(global: &Path) {
    let doc = serde_json::json!({"v": 1, "by_name": {"old-seat": "a1", "new-seat": "a1"},
        "actors": {"a1": {"canonical_name": "new-seat", "aliases": ["old-seat"]}}});
    std::fs::write(fleetd_seats::record::lineage_path(global), doc.to_string()).unwrap();
}

fn env(name: &str) -> BTreeMap<String, String> {
    [("FLEET_CHAT_NAME".to_owned(), name.to_owned())].into()
}

#[test]
fn the_env_name_a_rename_moved_on_reads_as_the_current_one() {
    let root = root("env");
    renamed(&root);
    let of = |env: &BTreeMap<String, String>| super::seat_of(None, env, None, &root, &root.join("chat"), &root, &root);
    assert_eq!(of(&env("old-seat")).as_deref(), Some("new-seat"), "the frozen name reads as the seat's current one");
    assert_eq!(of(&env("OLD-SEAT")).as_deref(), Some("new-seat"), "the lineage is casefolded");
    assert_eq!(of(&env("other-seat")).as_deref(), Some("other-seat"), "a seat no rename moved is unchanged");
    assert_eq!(of(&env("new-seat")).as_deref(), Some("new-seat"));
    assert_eq!(super::chat_name(&env("old-seat"), &root, &root).as_deref(), Some("new-seat"),
        "seat.chat_name, the stamp the Stop's beacon read matches against seat.of, reads the same name");
    assert_eq!(super::chat_name(&env("other-seat"), &root, &root).as_deref(), Some("other-seat"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_session_record_that_names_the_former_name_reads_as_the_current_one() {
    let root = root("session");
    renamed(&root);
    std::fs::create_dir_all(root.join("sessions")).unwrap();
    std::fs::write(root.join("sessions/s1.json"), r#"{"seat":"old-seat"}"#).unwrap();
    let none = BTreeMap::new();
    assert_eq!(super::seat_of(None, &none, Some("s1"), &root, &root.join("chat"), &root, &root).as_deref(), Some("new-seat"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_former_name_a_record_still_holds_is_that_seats_own() {
    let root = root("reused");
    renamed(&root);
    let front = root.join("fleetd-front");
    std::fs::create_dir_all(front.join("seats")).unwrap();
    std::fs::write(front.join("seats/old-seat.json"), r#"{"seat":"old-seat","harness":"claude-native"}"#).unwrap();
    let of = |front: &Path| super::seat_of(None, &env("old-seat"), None, &root, &root.join("chat"), &root, front);
    assert_eq!(of(&front).as_deref(), Some("old-seat"), "a record of its own under the name keeps it");
    std::fs::write(front.join("seats/old-seat.json"), "not json").unwrap();
    assert_eq!(of(&front).as_deref(), Some("old-seat"), "a record that will not read proves no rename");
    std::fs::remove_file(front.join("seats/old-seat.json")).unwrap();
    assert_eq!(of(&front).as_deref(), Some("new-seat"), "the register the front keeps is the one read");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn no_lineage_leaves_every_name_alone() {
    let root = root("none");
    let of = super::seat_of(None, &env("old-seat"), None, &root, &root.join("chat"), &root, &root);
    assert_eq!(of.as_deref(), Some("old-seat"));
    let _ = std::fs::remove_dir_all(&root);
}
