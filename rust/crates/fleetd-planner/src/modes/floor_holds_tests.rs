use super::*;

    const NOW: f64 = 1_796_562_235.0;

    fn claude(read_before: bool) -> Pool {
        let unread_row = if read_before {
            json!({"label": "c\u{2026}@example.com", "state": "unread", "read_at": NOW - 2280.0, "why": "idle since, last read 38m ago"})
        } else {
            json!({"label": "c\u{2026}@example.com", "state": "unread", "why": "never read"})
        };
        let p = json!({"name": "claude max pool", "pool_id": "claude max pool", "family": "anthropic", "scope": "shared",
            "state": "UNKNOWN", "quota_known": false, "takeability_known": false, "capacity_pct": 400.0, "ts": NOW - 60.0,
            "why": "quota UNKNOWN; takeability UNKNOWN; current burn UNKNOWN",
            "fold": {"room": {"pct": 51.0, "of_pct": 400.0, "unread": ["c\u{2026}@example.com"], "lifted": [], "credit_pct": 0.0},
                     "accounts": [{"label": "h\u{2026}@example.com", "state": "fresh", "read_at": NOW - 960.0, "left_pct": 51.0}, unread_row],
                     "dry": {"at": NOW + 65_000.0, "break_even_pct_per_h": 1.44, "known": true, "pct_per_h": 2.79, "window": "24h",
                             "through": NOW + 127_000.0, "floor": true},
                     "next_reset": {"at": NOW + 127_000.0}, "pace": [], "ledger": {}}});
        Pool::of(&p, NOW, None, None)
    }

    fn judged(pool: Pool, unread_since: f64) -> Mode {
        judged_under(pool, unread_since, Settings::empty())
    }

    fn judged_under(pool: Pool, unread_since: f64, s: Settings) -> Mode {
        let mut prev = BTreeMap::new();
        prev.insert("claude".to_owned(), json!({"mode": "SIP", "since": NOW - 5_800.0, "auto": true, "lanes": 15, "basis": "window",
                                                "why": "whole pool dry in 3d08h at its pace, 34.2h before the forecast's last refill"}));
        let mut unread: BTreeMap<String, f64> = [("claude".to_owned(), unread_since)].into_iter().collect();
        let seats = [Spender { name: "cred-steward-seat-next", family: Some("claude"), project: Some("dev"), running: Some(9), refused: None }];
        let out = judge(std::path::Path::new(""), &[pool], &seats, None, Ok(&prev), &BTreeMap::new(), &s, NOW, Some(&mut unread));
        out.get("claude").cloned().expect("claude judged")
    }

    #[test]
    fn a_pool_read_in_part_holds_the_last_full_read_mode_and_says_its_floor() {
        let (hold, floor_hold) = (MODE_UNKNOWN_HOLD_S, MODE_FLOOR_HOLD_S);
        assert!(floor_hold > hold, "the floor holds past the generic hold: {floor_hold} vs {hold}");
        let pool = claude(true);
        assert_eq!(pool.floor_read.as_ref().map(|f| f.0), Some(51.0), "{pool:?}");
        // Unread twice the generic hold (20 min, the live episodes' middle): the last full-read SIP holds.
        let m = judged(pool.clone(), NOW - 2.0 * hold);
        assert_eq!(m.mode, "SIP", "the family read UNKNOWN on a pool its pool line printed: {m:?}");
        assert!(m.held, "{m:?}");
        assert!(m.lanes.is_none_or(|n| n <= 15), "a partial reading grants no more lanes than the full one gave: {m:?}");
        assert!(m.why.contains("held: its reading is a floor, 51% in the accounts it read") && m.why.contains("idle since, last read 38m ago"),
                "the held mode names the reading the pool line prints: {}", m.why);
        // Past the floor hold: UNKNOWN, naming the same floor, never the producer's bare "quota UNKNOWN".
        let m = judged(pool, NOW - 2.0 * floor_hold);
        assert_eq!(m.mode, "UNKNOWN", "{m:?}");
        assert!(m.why.contains("pool did not read in full: 51% in the accounts it read, c\u{2026}@example.com (idle since"), "{}", m.why);
    }

    #[test]
    fn a_never_read_member_holds_no_longer_than_before() {
        let hold = MODE_UNKNOWN_HOLD_S;
        let pool = claude(false);
        assert!(pool.floor_read.is_none(), "a729e892: a never-read member is no floor: {pool:?}");
        let m = judged(pool, NOW - 2.0 * hold);
        assert_eq!(m.mode, "UNKNOWN", "{m:?}");
    }
