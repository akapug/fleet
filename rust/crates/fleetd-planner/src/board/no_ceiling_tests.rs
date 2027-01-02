use super::{no_ceiling, persist_step, step_anchor};

    #[test]
    fn a_sleeping_or_unread_seat_is_never_called_gone() {
        assert!(no_ceiling(Some("Archived")).contains("down or retired"));
        for word in [Some("Asleep"), Some("Unknown"), Some("Crashed"), None] {
            assert!(!no_ceiling(word).contains("down or retired"), "{word:?}: {}", no_ceiling(word));
        }
        assert!(no_ceiling(Some("Asleep")).contains("at rest"));
    }

    #[test]
    fn step_hold_clears_across_a_wall_non_cut_or_rise_and_clamps_budget_drops() {
        let dwell = 3600.0;
        let t0 = 1_800_000_000.0;
        // Normal cut 10 -> 8 persists (10, t0), and the next pass inside the dwell keeps it.
        assert_eq!(persist_step(Some(8), (10, t0), Some(2)), Some((10, t0)));
        assert_eq!(step_anchor(8, Some((10, t0)), dwell, t0 + 300.0), (10, t0));
        // Past the dwell it advances to the reduced share.
        assert_eq!(step_anchor(8, Some((10, t0)), dwell, t0 + dwell), (8, t0 + dwell));
        // A wall (cap == 0) clears the hold so un-walling never carries pre-wall step_from=10.
        assert_eq!(persist_step(Some(0), (10, t0), Some(2)), None);
        assert_eq!(step_anchor(0, Some((10, t0)), dwell, t0 + 300.0), (0, t0 + 300.0));
        // Steady share (cap == 10) or a rise (cap > 10) does not lock an aging step_at clock.
        assert_eq!(persist_step(Some(10), (10, t0), Some(2)), None);
        assert_eq!(step_anchor(12, Some((10, t0)), dwell, t0 + 300.0), (12, t0 + 300.0));
        // A budget-bounded drop (10 -> 2 under lanes=6) clamps persisted step_from to 2 + 2 = 4.
        assert_eq!(persist_step(Some(2), (10, t0), Some(2)), Some((4, t0)));
    }

    /// danger: revert: uncached hookless_claims re-reads the claims ledger on every capacity-board run
    #[test]
    fn hookless_claims_caches_settled_claims_book() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-claims-cache-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let path = fleetd_infra::claimsbook::path(&root).unwrap();
        if let Some(p) = path.parent() { std::fs::create_dir_all(p).unwrap(); }
        let mut book = serde_json::Map::new();
        for i in 0..300 {
            book.insert(format!("row-{i}"), serde_json::json!({"holder": "seat-a", "exp_wall": 2_000_000_000.0, "note": "x".repeat(80)}));
        }
        std::fs::write(&path, serde_json::Value::Object(book).to_string()).unwrap();

        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let sources = super::Sources::default();
        let call = crate::Verb {
            state_root: &root,
            caller: Default::default(),
            stdin: None,
            now: 1_900_000_000.0,
            sources: &sources,
            deadline: None,
        };
        assert_eq!(super::hookless_claims(&call, 1_900_000_000.0).unwrap().get("seat-a"), Some(&300));
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        for _ in 0..20 {
            assert_eq!(super::hookless_claims(&call, 1_900_000_000.0).unwrap().get("seat-a"), Some(&300));
        }
        let dr = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        assert!(dr < 4096, "20 warm hookless_claims calls on settled claims book must hit filecache (< 4 KiB), read {dr} B");
        let _ = std::fs::remove_dir_all(&root);
    }
