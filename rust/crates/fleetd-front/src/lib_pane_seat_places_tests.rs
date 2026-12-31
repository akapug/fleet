use std::fs;
use std::sync::Arc;

#[test]
fn the_seat_bar_names_a_pane_scope_by_its_place_when_the_census_names_nobody() {
    let root = std::env::temp_dir().join(format!("current-pane-seat-places-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let global = root.join("_global");
    let state_root = global.join("fleetd-front");
    let chat = state_root.join("chat");
    fs::create_dir_all(state_root.join("seats")).unwrap();
    fs::create_dir_all(&chat).unwrap();
    fs::create_dir_all(global.join("keys")).unwrap();
    let (one, two) = ("orca_pty_orca_daemon_feed_341.scope", "orca_pty_orca_daemon_feed_342.scope");
    for (place, seat) in [(one, "fleet-main-neon"), (two, "beta-claude"), (two, "gamma-codex")] {
        fs::write(global.join("keys").join(format!("{seat}.json")), "{}").unwrap();
        let dir = global.join(".state/seat-places").join(place);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(seat), "").unwrap();
    }
    let seats = Arc::new(super::seats_duty(&global, &state_root, &chat));
    let seat_of = super::seat_births_resolver(seats, &global, &state_root, &chat);
    assert_eq!(seat_of(one).as_deref(), Some("fleet-main-neon"), "the census names nobody: the place's one seat");
    assert_eq!(seat_of(two), None, "a place two keyed seats recorded names neither");
    let _ = fs::remove_dir_all(&root);
}
