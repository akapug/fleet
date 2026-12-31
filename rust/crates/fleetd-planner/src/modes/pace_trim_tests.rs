use super::*;

    const NOW: f64 = 1_797_177_600.0;

    /// A lone main seat in SIP with `room` % left, a refill in `hours`, burning `b` %/h over 2h, ahead of its even-pace line.
    fn pace(room: f64, hours: f64, b: f64) -> MainPace {
        MainPace { pool: "gemini models pool".into(), account: Some("acct1".into()), members: vec!["acct1".into()], mode: "SIP".into(),
                   seats: vec!["main".into()], burn: Some(("2h".into(), b, 7200.0)), day: Some(("24h".into(), b, 86_400.0)), room_pct: Some(room), used_pct: Some(50.0),
                   even_used_pct: Some(10.0), refill: Some((NOW + hours * HOUR, "acct1".into())), forecast_known: true, ..MainPace::default() }
    }

    #[test]
    fn a_burn_past_the_pace_is_cut_in_proportion_to_the_authorized_lanes() {
        // 94% left, refill in 67h: target 1.40%/h. The seat's own word is 10 lanes; 2.26%/h is floor(10 * 1.40 / 2.26) = 6.
        let s = Settings::empty();
        let p = pace(94.0, 67.0, 2.26);
        match p.verdict("main", &s, NOW, Some(10)) {
            Verdict::Trim { lanes, why } => {
                assert_eq!(lanes, 6);
                assert!(why.contains("2.26%/h") && why.contains("10 authorized lanes") && why.contains("cut to 6") && why.contains("1.40%/h"), "{why}");
            }
            other => panic!("expected a trim, got {other:?}"),
        }
        // Judged twice from the same authorization: the same cut, never a cut of the cut.
        assert_eq!(p.verdict("main", &s, NOW, Some(10)), p.verdict("main", &s, NOW, Some(10)));
        // A milder burn keeps more lanes: 1.9%/h on 6 is floor(6 * 1.40 / 1.9) = 4.
        assert!(matches!(pace(94.0, 67.0, 1.9).verdict("main", &s, NOW, Some(6)), Verdict::Trim { lanes: 4, .. }));
    }

    #[test]
    fn a_wall_before_the_refill_even_at_the_floor_rests() {
        let s = Settings::empty();
        // 5% left in 67h is 0.07%/h: floor(10 * 0.07 / 2.26) = 0 is under the 1-lane floor, so even one lane walls first.
        assert!(matches!(pace(5.0, 67.0, 2.26).verdict("main", &s, NOW, Some(10)), Verdict::Rest { .. }));
        // A seat authorized only the floor has nothing to cut.
        assert!(matches!(pace(94.0, 67.0, 2.26).verdict("main", &s, NOW, Some(1)), Verdict::Rest { .. }));
    }

    #[test]
    fn lanes_that_did_not_read_prove_nothing() {
        let s = Settings::empty();
        assert!(matches!(pace(94.0, 67.0, 2.26).verdict("main", &s, NOW, None), Verdict::Unknown(_)));
        // Within the ratio it never needed them.
        assert!(matches!(pace(94.0, 67.0, 1.5).verdict("main", &s, NOW, None), Verdict::Within(_)));
    }

    /// The measured codex case: four always-on main seats draw the codex pool, 43.0% used against an even 22.7%,
    /// 0.92%/h over 2h against the 0.57%/h that reaches the refill 132h away from 74.6% left. SIP trims only child
    /// lanes, and the pace judged no seat on a shared pool: it walled ~71h early.
    fn codex(used: f64, even: f64, room: f64, hours: f64, b: f64) -> MainPace {
        MainPace { pool: "codex pool".into(), members: vec!["a".into(), "b".into()], mode: "SIP".into(),
                   seats: ["codex-a", "codex-b", "codex-c", "codex-d"].map(String::from).to_vec(),
                   burn: Some(("2h".into(), b, 7200.0)), day: Some(("24h".into(), b, 86_400.0)), room_pct: Some(room), used_pct: Some(used), even_used_pct: Some(even),
                   refill: Some((NOW + hours * HOUR, "codex pool".into())), forecast_known: true, ..MainPace::default() }
    }

    // danger: refusal: an agent with 97 percent of its week left is told to stop.
    #[test]
    fn a_full_stop_needs_a_whole_day_far_past_what_lasts() {
        let s = Settings::empty();
        let mut p = codex(24.81, 16.89, 98.19, 145.0, 1.22);
        let target = p.target(NOW).unwrap();
        for (day, said) in [(Some(0.88), "not past 1.5x"), (None, "not measured, or is only a floor")] {
            p.day = day.map(|d| ("24h".into(), d, 86_400.0));
            match p.verdict("codex-a", &s, NOW, Some(1)) {
                Verdict::Trim { lanes: 1, why } => assert!(why.contains(said) && why.contains("works on"), "{why}"),
                other => panic!("day {day:?}: expected the floor lane, got {other:?}"),
            }
            // A rest the old rule wrote on that burn ends.
            assert!(p.lift("codex-a", NOW - HOUR / 2.0, 0.76, 7200.0, &s, NOW).is_some_and(|w| w.contains(said)));
        }
        p.day = Some(("24h".into(), 1.8 * target, 86_400.0));
        assert!(matches!(p.verdict("codex-a", &s, NOW, Some(1)), Verdict::Rest { .. }));
    }

    #[test]
    fn room_a_five_hour_limit_shuts_is_not_used() {
        let row = |left: f64, size: f64, takeable: bool, five: f64| json!({"state": "fresh", "takeable": takeable, "size": size,
            "left_pct": left, "excluded": null, "meters": [{"kind": "5h", "used_pct": five}]});
        let fold = json!({"room": {"pct": 98.0, "of_pct": 110.0, "unread": []},
                          "accounts": [row(98.0, 1.0, true, 0.0), row(20.0, 0.1, false, 100.0)]});
        let mut p = Pool::of(&json!({"name": "codex pool", "pool_id": "codex pool", "family": "codex", "scope": "shared",
            "capacity_pct": 110.0, "state": "AHEAD", "quota_known": true, "remaining_pct": 98.0,
            "next_reset_at": NOW + 84.0 * HOUR}), NOW, None, None);
        p.room.insert("fold".into(), fold);
        // 110 of room, 98 drawable, 2 shut for some hours: 10 used.
        assert_eq!(cumulative_even_pace(&p, &[&p]).0, Some(10.0));
    }

    #[test]
    fn several_main_seats_burning_their_shared_pool_past_its_pace_are_braked() {
        let s = Settings::empty();
        let p = codex(42.97, 22.67, 74.62, 132.0, 0.918);
        for seat in &p.seats {
            match p.verdict(seat, &s, NOW, Some(2)) {
                Verdict::Trim { .. } | Verdict::Rest { .. } => {}
                other => panic!("{seat} draws a pool burning 1.6x its pace with 3 others and is not braked: {other:?}"),
            }
        }
        // The controls: at its even-pace line, and near the refill (10% left in 6h is 1.67%/h), it spends on.
        let even = codex(22.67, 22.67, 74.62, 132.0, 0.918);
        assert!(matches!(even.verdict("codex-a", &s, NOW, Some(2)), Verdict::Within(_)));
        let near = codex(42.97, 22.67, 10.0, 6.0, 0.918);
        assert!(matches!(near.verdict("codex-a", &s, NOW, Some(2)), Verdict::Within(_)));
    }

    #[test]
    fn a_shared_pool_brakes_its_heavy_seats_and_leaves_its_light_ones_their_unspent_share() {
        // Max-min fair: b (0.11) and d (0.14) draw under their even part and work on; a and c split what is left, 0.16%/h
        // each, and draw about twice that.
        let s = Settings::empty();
        let mut p = codex(42.97, 22.67, 74.62, 132.0, 0.918);
        p.shares = [("codex-a", 18.7), ("codex-b", 6.5), ("codex-c", 20.0), ("codex-d", 8.0)].map(|(k, v)| (k.to_owned(), v)).into();
        for light in ["codex-b", "codex-d"] {
            assert!(matches!(p.verdict(light, &s, NOW, Some(2)), Verdict::Within(_)), "{light}: {:?}", p.verdict(light, &s, NOW, Some(2)));
        }
        match p.verdict("codex-c", &s, NOW, Some(4)) {
            Verdict::Trim { lanes, why } => {
                assert_eq!(lanes, 1, "{why}");
                assert!(why.contains("split max-min fair over 4 seats") && why.contains("own measured draw"), "{why}");
            }
            other => panic!("expected a trim, got {other:?}"),
        }
        // At the floor lane there is nothing to cut: it rests, for its own overspend against its own part.
        assert!(matches!(p.verdict("codex-a", &s, NOW, Some(1)), Verdict::Rest { .. }));
        // The parts never exceed the pool's pace.
        let target = p.target(NOW).unwrap();
        let parts: f64 = p.seats.iter().map(|x| p.split(x, 0.918, target, NOW)).map(|(d, t, _)| d.min(t)).sum();
        assert!(parts <= target + 1e-9, "{parts} vs {target}");
    }

    /// A cut that leaves the seat every lane it runs lowers nothing: the seat rests.
    #[test]
    fn a_cut_that_leaves_every_lane_the_seat_runs_rests_it() {
        let s = Settings::empty();
        let mut p = codex(42.97, 22.67, 74.62, 132.0, 0.918);
        p.shares = [("codex-a", 18.7), ("codex-b", 6.5), ("codex-c", 20.0), ("codex-d", 8.0)].map(|(k, v)| (k.to_owned(), v)).into();
        // Unread, as before: the cut from the authorized four.
        assert!(matches!(p.verdict("codex-c", &s, NOW, Some(4)), Verdict::Trim { lanes: 1, .. }));
        // Three running: a cut to 1 is real.
        p.running = [("codex-c".to_owned(), 3)].into();
        assert!(matches!(p.verdict("codex-c", &s, NOW, Some(4)), Verdict::Trim { lanes: 1, .. }));
        // None running, or only the one the cut leaves: the burn is the main session's, and it rests.
        for run in [0, 1] {
            p.running.insert("codex-c".to_owned(), run);
            match p.verdict("codex-c", &s, NOW, Some(4)) {
                Verdict::Rest { why, .. } => assert!(why.contains("a cut lowers nothing") && why.contains(&format!("the {run} child lane")), "{why}"),
                other => panic!("running {run} of a cut to 1, expected a rest, got {other:?}"),
            }
        }
        // A light seat within its part works on whatever it runs.
        p.running.insert("codex-b".to_owned(), 0);
        assert!(matches!(p.verdict("codex-b", &s, NOW, Some(2)), Verdict::Within(_)));
    }

    /// Three seats rested for pace half an hour ago, `seats` working.
    fn rested(seats: &[&str]) -> MainPace {
        let rest = |burn: f64| PacedRest { burn, at: NOW - HOUR / 2.0, until: NOW + 2.0 * HOUR };
        MainPace { seats: seats.iter().map(|x| (*x).to_owned()).collect(),
                   paced: [("codex-a", 0.23), ("codex-b", 0.27), ("codex-c", 0.28)].map(|(x, b)| (x.to_owned(), rest(b))).into(),
                   ..codex(60.4, 43.9, 39.6, 94.3, 0.72) }
    }

    #[test]
    fn seats_resting_for_pace_are_together_offered_no_more_than_the_target() {
        let sum = |p: &MainPace| p.paced.iter().map(|(x, r)| p.seat_target(x, r.burn, NOW).unwrap().min(r.burn)).sum::<f64>();
        let none = rested(&[]);
        let target = none.target(NOW).unwrap();
        assert!(sum(&none) <= target + 1e-9, "{} vs {target}", sum(&none));
        // One working beside two resting: its draw and their parts are the target, no more, and its own burn is not theirs.
        let mut one = rested(&["codex-d"]);
        one.paced.remove("codex-c");
        one.shares = [("codex-a", 23.0), ("codex-b", 27.0), ("codex-d", 9.0)].map(|(k, v)| (k.to_owned(), v)).into();
        let (d, fair, _) = one.split("codex-d", 0.72, target, NOW);
        assert!((d - 0.72 * 9.0 / 59.0).abs() < 1e-9 && d < fair, "{d} of {fair}");
        assert!(sum(&one) + d <= target + 1e-9, "{} + {d} vs {target}", sum(&one));
        // A lone seat is offered the whole target, as before.
        let mut lone = rested(&[]);
        lone.paced.retain(|x, _| x == "codex-a");
        assert!((lone.seat_target("codex-a", 0.23, NOW).unwrap() - target).abs() < 1e-9);
    }

    #[test]
    fn a_seat_resting_to_the_refill_gives_its_part_back_until_it_returns() {
        let mut p = rested(&[]);
        p.paced.remove("codex-c");
        let target = p.target(NOW).unwrap();
        let refill = p.refill.as_ref().unwrap().0;
        p.paced.get_mut("codex-b").unwrap().until = refill;
        assert!((p.seat_target("codex-a", 0.9, NOW).unwrap() - target).abs() < 1e-9, "it draws nothing before the refill");
        // Lifted in this pass: the next seat is judged with it as a working one.
        p.paced.get_mut("codex-b").unwrap().until = NOW;
        assert!((p.seat_target("codex-a", 0.9, NOW).unwrap() - target / 2.0).abs() < 1e-9);
    }
