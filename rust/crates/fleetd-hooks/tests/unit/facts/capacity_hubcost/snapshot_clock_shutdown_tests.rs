use super::*;

#[test]
fn seal_rejects_a_read_ahead_tick_and_drain_spends_one_budget_for_both_holders() {
    let root = std::env::temp_dir().join(format!("snapshot-drain-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let clock = SnapshotClock::start(root.clone(), BTreeMap::new());
    // Hold two real registration leases until after drain. A per-lease join would
    // consume two budgets. A copied due entry has read enabled but owns no lease yet.
    let first = scheduler().admit(clock.id).unwrap();
    let second = scheduler().admit(clock.id).unwrap();
    let settings = BTreeMap::new();
    let enabled = publish_enabled(&root, &settings);
    assert!(enabled);
    let snapshot = root.join(".state/rulehost/subagent-cap-snapshot.json");
    fs::remove_file(&snapshot).unwrap();
    let start = Instant::now();
    let deadline = clock.seal(start + Duration::from_millis(200));
    assert_eq!(clock.seal(deadline + Duration::from_secs(10)), deadline, "later seal must keep the earlier shared deadline");
    scheduler().publish_due(clock.id, &root, &settings, 1.0, enabled);
    assert!(!snapshot.exists(), "a pre-stop settings read admitted a late writer");
    assert_eq!(clock.drain(), "in_flight");
    let waited = start.elapsed();
    assert!(waited >= Duration::from_millis(200), "drain returned before the sealed deadline: {waited:?}");
    assert_eq!(*clock.deadline.lock().unwrap_or_else(|e| e.into_inner()), Some(deadline), "drain must spend the one sealed deadline across both holders");
    drop(first);
    assert!(matches!(clock.done.lock().unwrap_or_else(|e| e.into_inner()).try_recv(), Err(mpsc::TryRecvError::Empty)), "the second holder keeps the shared channel open");
    drop(second);
    assert_eq!(clock.drain(), "in_flight", "late completion must not certify a timed-out close");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_clock_round_publishes_the_door_index_and_its_gloss() {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "snapshot-door-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir(&root).unwrap();
    let clock = SnapshotClock::start(root.clone(), BTreeMap::new());
    let scopes = root.join(".state/rulehost/door-index/scopes.json");
    assert!(!scopes.exists(), "the synchronous start must not run the store-wide publisher");
    let settings = BTreeMap::new();
    let enabled = publish_enabled(&root, &settings);
    scheduler().publish_due(clock.id, &root, &settings, 1.0, enabled);
    assert!(scopes.is_file(), "a clock round publishes the door index");
    assert!(root.join(".state/rulehost/gloss.json").is_file(), "a clock round publishes the gloss map");
    drop(clock);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn live_door_rules_change_publishes_the_new_scope_folder_on_the_next_clock_round() {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(100);
    let root = std::env::temp_dir().join(format!(
        "snapshot-door-live-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("premises")).unwrap();
    fs::write(root.join("registry.json"), r#"{"projects":{}}"#).unwrap();
    fs::write(root.join("settings.json"), r#"{"door.rules":["read-pane"]}"#).unwrap();
    let initial = crate::facts::load_effective_settings_in_release(&root, None);
    let live = Arc::new(crate::facts::LiveSettings::new(root.clone(), None, initial));
    let clock = SnapshotClock::start_with_root(root.clone(), root.join(".state/hooks"), Arc::clone(&live), None);
    scheduler().publish_slot_live(clock.id, 10.0);
    assert!(crate::door_index::health(&root, &live.current(), 10.0).folder_found, "initial scope published");

    // Live edit to settings.json (as `fleet settings set door.rules ...` writes): new scope key.
    fs::write(root.join("settings.json"), r#"{"door.rules":["read-pane","unlisted"]}"#).unwrap();
    assert!(!crate::door_index::health(&root, &live.current(), 11.0).folder_found, "live door.rules moves to new scope key");
    scheduler().publish_slot_live(clock.id, 12.0);
    assert!(crate::door_index::health(&root, &live.current(), 12.0).folder_found, "clock round publishes the live door.rules scope");
    drop(clock);
    let _ = fs::remove_dir_all(root);
}
