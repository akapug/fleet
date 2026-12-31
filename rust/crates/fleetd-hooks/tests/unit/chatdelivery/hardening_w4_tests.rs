use super::*;

#[test]
fn named_rooms_refuses_equals_form_foreign_seat_and_recognizes_own_seat() {
    let dir = std::env::temp_dir().join(format!("g5-chatdeliv-w4-seat-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let chat_dir = dir.join("chat");
    std::fs::create_dir_all(&chat_dir).unwrap();
    let store = ChatStore::new(&chat_dir, &dir);
    let main_path = store.room_path("main");
    let own_dm = dm_room("my-seat");
    let dm_path = store.room_path(&own_dm);
    if let Some(p) = main_path.parent() {
        std::fs::create_dir_all(p).unwrap();
    }
    if let Some(p) = dm_path.parent() {
        std::fs::create_dir_all(p).unwrap();
    }
    std::fs::write(&main_path, b"").unwrap();
    std::fs::write(&dm_path, b"").unwrap();

    let foreign = named_rooms(
        &store,
        &["chat".into(), "read".into(), "--seat=other-seat".into()],
        "",
        "main",
        "my-seat",
    );
    assert!(
        foreign.is_empty(),
        "--seat=other-seat must not discharge my-seat's rooms: {foreign:?}"
    );

    let dangling = named_rooms(
        &store,
        &["chat".into(), "read".into(), "--seat".into()],
        "",
        "main",
        "my-seat",
    );
    assert!(
        dangling.is_empty(),
        "bare --seat without a value must fail closed: {dangling:?}"
    );

    let own = named_rooms(
        &store,
        &["chat".into(), "read".into(), "--seat=my-seat".into()],
        "",
        "main",
        "my-seat",
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(own, vec![own_dm]);
}
