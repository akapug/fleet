use super::*;

    const NOW: f64 = 1_796_562_235.0;

    fn zai(room: Value) -> Pool {
        let mut p = json!({"name": "zai pool", "pool_id": "zai pool", "family": "zai", "scope": "shared", "capacity_pct": 100.0});
        for (k, v) in room.as_object().unwrap() {
            p[k] = v.clone();
        }
        Pool::of(&p, NOW, None, None)
    }

    fn judged(pool: Pool, unread_since: Option<f64>) -> Mode {
        let s = Settings::empty();
        let mut prev = BTreeMap::new();
        prev.insert("zai".to_owned(), json!({"mode": "RESERVED", "since": NOW - 84_425.0, "auto": true, "lanes": 0,
                                             "why": "18.6% left is at or under its 15% hard reserve plus the 5% margin"}));
        let mut unread: BTreeMap<String, f64> = unread_since.map(|t| ("zai".to_owned(), t)).into_iter().collect();
        let seats = [Spender { name: "demo-glm", family: Some("zai"), project: Some("fleet-main"), running: Some(0),
                               refused: None }];
        let out = judge(std::path::Path::new(""), &[pool], &seats, None, Ok(&prev), &BTreeMap::new(), &s, NOW, Some(&mut unread));
        out.get("zai").cloned().expect("zai judged")
    }

    #[test]
    fn an_unread_meter_after_a_reserved_row_keeps_the_reserve_past_the_unknown_hold() {
        let hold = MODE_UNKNOWN_HOLD_S;
        let unread = zai(json!({"state": "UNKNOWN", "quota_known": false, "why": "vendor meter (URLError)"}));
        // Unread for twice the hold: the generic hold has run out, and the reserve still stands.
        let m = judged(unread, Some(NOW - 2.0 * hold));
        assert_eq!(m.mode, "RESERVED", "an unread pool lifted the hard reserve: {m:?}");
        assert_eq!(m.lanes, Some(0), "{m:?}");
        assert!(m.held, "a held reserve writes no ledger row: {m:?}");
    }

    #[test]
    fn a_fresh_reading_with_room_lifts_the_reserve() {
        let room = zai(json!({"state": "AHEAD", "quota_known": true, "remaining_pct": 60.0, "next_reset_at": NOW + 37.0 * 3600.0}));
        let m = judged(room, None);
        assert_ne!(m.mode, "RESERVED", "{m:?}");
        assert_ne!(m.mode, "UNKNOWN", "{m:?}");
        // And a fresh reading still under the line keeps it RESERVED by the reading itself.
        let low = zai(json!({"state": "AHEAD", "quota_known": true, "remaining_pct": 15.4, "next_reset_at": NOW + 37.0 * 3600.0}));
        assert_eq!(judged(low, None).mode, "RESERVED");
        let s = Settings::empty();
        let full = zai(json!({"state": "AHEAD", "quota_known": true, "remaining_pct": 100.0, "next_reset_at": NOW + 37.0 * 3600.0}));
        for (was, refused, want_mode, want_held) in [
            ("WALLED", None, "MIDDLE", false),
            ("SIP", None, "SIP", true),
            ("EMPTY", None, "EMPTY", true),
            ("WALLED", Some("429"), "WALLED", true),
        ] {
            let prev = BTreeMap::from([("zai".to_owned(), json!({
                "mode": was, "since": NOW - 13.0 * 60.0, "auto": true, "lanes": 0,
                "read_pct": 100.0, "hold_room": 100.0, "why": "prior edge"
            }))]);
            let seats = [
                Spender { name: "demo-glm", family: Some("zai"), project: Some("fleet-main"), running: Some(0), refused },
                Spender { name: "demo-glm-2", family: Some("zai"), project: Some("fleet-main"), running: Some(0), refused: None },
            ];
            let out = judge(std::path::Path::new(""), std::slice::from_ref(&full), &seats, None, Ok(&prev), &BTreeMap::new(), &s, NOW, None);
            let got = out.get("zai").expect("zai judged");
            assert_eq!((got.mode.as_str(), got.held), (want_mode, want_held), "was={was} refused={refused:?}: {got:?}");
        }
    }

    #[test]
    fn wave3_used_sum_saturates_without_i64_overflow() {
        let s = Settings::empty();
        let pool = zai(json!({"state": "AHEAD", "quota_known": true, "remaining_pct": 60.0, "next_reset_at": NOW + 37.0 * 3600.0}));
        let seats = [
            Spender { name: "seat-1", family: Some("zai"), project: Some("p"), running: Some(i64::MAX), refused: None },
            Spender { name: "seat-2", family: Some("zai"), project: Some("p"), running: Some(2), refused: None },
        ];
        let prev = BTreeMap::new();
        let out = judge(std::path::Path::new(""), &[pool], &seats, None, Ok(&prev), &BTreeMap::new(), &s, NOW, None);
        let m = out.get("zai").expect("zai judged");
        assert_eq!(m.used, Some(i64::MAX));
    }
