use super::*;

    const NOW: f64 = 1_796_562_235.0;

    fn row(word: &str) -> BTreeMap<String, Mode> { rows(&[word]) }

    fn rows(words: &[&str]) -> BTreeMap<String, Mode> {
        let s = Settings::from_doc(serde_json::Map::from_iter([("capacity.mode_words".into(), json!(words))]));
        let p = json!({"name": "zai pool", "pool_id": "zai pool", "family": "zai", "scope": "shared", "capacity_pct": 100.0,
                       "state": "AHEAD", "quota_known": true, "remaining_pct": 80.0, "next_reset_at": NOW + 37.0 * 3600.0});
        let seats = [Spender { name: "demo-glm", family: Some("zai"), project: Some("fleet-main"), running: Some(47), refused: None }];
        judge(std::path::Path::new(""), &[Pool::of(&p, NOW, None, None)], &seats, None, Ok(&BTreeMap::new()), &BTreeMap::new(), &s, NOW, None)
    }

    fn width(modes: &BTreeMap<String, Mode>) -> (Option<i64>, String, Option<String>) {
        family_width("zai", Some("fleet-main"), Some("demo-glm"), |_| false, &BTreeMap::new(), modes, &Settings::empty())
    }

    #[test]
    fn a_burn_override_names_itself_beside_the_paced_lanes() {
        let mut modes = row("zai=burn:until=20261228T0400Z");
        let m = modes.get_mut("zai").expect("zai judged");
        assert_eq!((m.mode.as_str(), m.auto), ("BURN", false), "{m:?}");
        m.dry_known = true;
        m.dry_at = None;
        m.lanes = Some(25);
        let (n, _, over) = width(&modes);
        assert_eq!(n, Some(25), "the paced lanes still read as the budget");
        assert_eq!(over.as_deref(), Some("zai BURN override until 2026-12-28T04:00:00Z, its pace reads no dry time before then"));
        // Dry before the override's end: the pace meter says cut back, so the width holds again.
        modes.get_mut("zai").unwrap().dry_at = Some(NOW + 3600.0);
        assert_eq!(width(&modes).2, None);
    }

    /// danger: refusal: a word the owner set does not hold, because an older word of the same family that ended stands before it.
    #[test]
    fn a_word_that_ended_does_not_hide_the_one_behind_it() {
        for old in ["zai=burn:until=20240101T0000Z", "zai=burn", "zai=nap:until=20261228T0400Z"] {
            let modes = rows(&[old, "zai=sip:until=20261228T0400Z"]);
            assert_eq!((modes["zai"].mode.as_str(), modes["zai"].auto), ("SIP", false), "{old}: {:?}", modes["zai"]);
        }
        assert!(rows(&["zai=burn:until=20240101T0000Z"])["zai"].auto, "a word that ended alone overrides nothing");
    }

    /// danger: refusal: a word to spend faster slows the family down. One reading of four accounts: 151% left, the
    /// fullest refilling in six days, so what is left spread to that end is under half of what the readings give by
    /// themselves.
    #[test]
    fn a_burn_word_is_never_slower_than_the_readings_by_themselves() {
        const AT: f64 = 1_798_415_801.0;
        let account = |label: &str, used: f64, reset: f64| json!({"label": label, "used_pct": used, "reset_at": reset, "size": 1.0});
        let p = json!({"name": "claude max pool", "pool_id": "claude max pool", "family": "anthropic", "scope": "shared", "capacity_pct": 300.0,
                       "state": "ON PACE", "ts": AT, "quota_known": true, "remaining_pct": 151.0, "actual_pct_per_h": 4.623, "burn_span_h": 24.0, "next_reset_at": 1_798_516_800.0,
                       "reset_walk": {"known": true, "break_even_pct_per_h": 2.986, "through": 1_798_959_600.0, "accounts": [
                           account("a", 99.0, 1_798_516_800.0), account("b", 100.0, 1_798_527_600.0), account("c", 50.0, 1_798_635_600.0), account("d", 0.0, 1_798_959_600.0)]}});
        let judged = |word: &str| {
            let s = Settings::from_doc(serde_json::Map::from_iter([("capacity.mode_words".into(), json!([word]))]));
            let seats = [Spender { name: "a", family: Some("claude"), project: Some("m"), running: Some(12), refused: None }];
            let m = judge(std::path::Path::new(""), &[Pool::of(&p, AT, None, None)], &seats, None, Ok(&BTreeMap::new()), &BTreeMap::new(), &s, AT, None).remove("claude").unwrap();
            (m.mode, (m.pace.unwrap() * 100.0).round() / 100.0, m.window_lanes)
        };
        let normal = judged("none");
        assert_eq!(normal, ("SIP".to_owned(), 2.26, Some(5)));
        assert_eq!(judged("claude=burn:until=20270103T0700Z"), ("BURN".to_owned(), normal.1, normal.2), "to the refill of the fullest account");
        assert_eq!(judged("claude=burn:until=20261229T1356Z"), ("BURN".to_owned(), 3.97, Some(10)), "a near end is faster and stays as it was");
        assert_eq!(judged("claude=burn:until=20261227T0000Z"), normal, "a word that ended");
    }

    #[test]
    fn an_auto_or_sip_mode_and_a_typed_budget_name_no_override() {
        assert_eq!(width(&row("zai=sip:until=20261228T0400Z")).2, None, "a SIP word narrows, never widens");
        assert_eq!(width(&row("zai=auto:until=20261228T0400Z")).2, None);
        let budgets = crate::words::budgets(&["zai=3:override=owner".into()], &crate::clock::Clock::utc(NOW));
        let got = family_width("zai", None, None, |_| false, &budgets, &row("zai=burn:until=20261228T0400Z"), &Settings::empty());
        assert_eq!((got.0, got.2.as_deref()), (Some(3), None), "{got:?}");
    }

    #[test]
    fn a_pool_at_zero_under_a_standing_mode_word_drops_to_zero_on_first_reading() {
        let s = Settings::from_doc(serde_json::Map::from_iter([
            ("capacity.mode_words".into(), json!(["codex=burn:until=20261228T0400Z"])),
        ]));
        let prev = BTreeMap::from([("codex".to_owned(), json!({
            "family": "codex", "mode": "BURN", "auto": false, "since": NOW - 7200.0,
            "lanes": 6, "lanes_since": NOW - 7200.0, "read_pct": 20.0, "pool": "codex pool",
            "why": "override until 2026-12-28T04:00:00Z", "basis": "measured over 2 running"
        }))]);
        let seats = [Spender { name: "fleet-demobc-codex", family: Some("codex"), project: Some("fleet-main"), running: Some(2), refused: None }];
        let empty = Pool::of(&json!({
            "name": "codex pool", "pool_id": "codex pool", "family": "codex", "scope": "shared", "capacity_pct": 100.0,
            "state": "WALL", "quota_known": true, "remaining_pct": 0.0, "burn_pct_h": 4.0,
            "next_reset_at": NOW + 37.0 * 3600.0
        }), NOW, None, None);
        let measured = crate::pools::from_room(&json!({
            "name": "codex pool", "family": "codex", "scope": "shared", "capacity_pct": 100.0,
            "left_pct": 0.0, "burn_pct_h": 4.0, "reset_at": NOW + 37.0 * 3600.0
        }), NOW).unwrap();
        for (label, pool) in [("unmeasured burn at 0%", empty), ("measured burn at 0%", measured)] {
            let out = judge(std::path::Path::new(""), &[pool], &seats, None, Ok(&prev), &BTreeMap::new(), &s, NOW, None);
            let m = out.get("codex").expect("codex judged");
            assert_eq!(m.lanes, Some(0), "{label}: 0% pool under standing BURN override held non-zero lanes: {} ({m:?})", m.lanes_why);
            assert_eq!(m.lanes_asking, None, "{label}: 0% wall must not arm a pending step: {m:?}");
        }
    }

    #[test]
    fn completing_a_lane_step_clears_lanes_asking_for_future_single_readings() {
        let s = Settings::empty();
        let cx = Ctx { s: &s, rows: table(&s), now: NOW };
        let last = json!({
            "mode": "MIDDLE", "auto": true, "since": NOW - 7200.0, "lanes": 4, "lanes_since": NOW - 7200.0,
            "lanes_asking": 1, "lanes_asking_since": NOW - 3600.0
        });
        let mut m = row("zai=auto:until=20261228T0400Z").remove("zai").expect("zai judged");
        m.mode = "MIDDLE".into();
        m.auto = true;
        m.lanes = Some(6);
        m.lanes_why = "MIDDLE pace".into();
        cx.step_lanes(&mut m, &last, None);
        assert_eq!(m.lanes, Some(6), "second reading steps 4 -> 6");
        assert_eq!((m.lanes_asking, m.lanes_asking_since), (None, None),
                   "arriving at target must clear lanes_asking so a later single blip cannot skip the two-reading gate");
    }

    #[test]
    fn a_refill_only_escapes_the_lane_step_on_a_rise() {
        let s = Settings::empty();
        let cx = Ctx { s: &s, rows: table(&s), now: NOW };
        let refill = Some("the room rose 73% -> 171% since the last row (a refill or a reset)");
        for (asking, target, expected) in [(1, 11, 58), (1, 57, 58), (-1, 11, 56), (-1, 61, 61)] {
            let last = json!({
                "mode": "BURN", "auto": false, "lanes": 58, "lanes_since": NOW - MODE_MIN_DWELL_S,
                "lanes_asking": asking, "lanes_asking_since": NOW - MODE_MIN_DWELL_S
            });
            let mut m = row("zai=auto:until=20261228T0400Z").remove("zai").expect("zai judged");
            m.mode = "MIDDLE".into();
            m.auto = true;
            m.lanes = Some(target);
            cx.step_lanes(&mut m, &last, refill);
            assert_eq!(m.lanes, Some(expected), "toward {target} after asking {asking}");
            assert_eq!(m.events.iter().any(|e| e.0 == "lane_jump"), target == 61);
        }
    }

    /// danger: money: a status line that brings an account back into the pool must not add every place at once.
    #[test]
    fn room_a_status_line_brings_back_takes_the_lane_step() {
        let s = Settings::empty();
        let prev = BTreeMap::from([("zai".to_owned(), json!({
            "mode": "MIDDLE", "auto": true, "since": NOW - 7200.0, "lanes": 2, "lanes_since": NOW - 7200.0, "read_pct": 20.0,
            "lanes_asking": 1, "lanes_asking_since": NOW - 7200.0
        }))]);
        let seats = [Spender { name: "demo-glm", family: Some("zai"), project: Some("fleet-main"), running: Some(2), refused: None }];
        let lanes = |source: &str| {
            let pool = crate::pools::from_room(&json!({"name": "zai pool", "family": "zai", "scope": "shared", "capacity_pct": 100.0,
                "left_pct": 80.0, "burn_pct_h": 0.05, "reset_at": NOW + 37.0 * 3600.0, "vendor_provider": "zai",
                "fold": {"accounts": [{"label": "a", "source": source}]}}), NOW).expect("a measured pool");
            judge(std::path::Path::new(""), &[pool], &seats, None, Ok(&prev), &BTreeMap::new(), &s, NOW, None).remove("zai").expect("zai judged")
        };
        let host = lanes(crate::orcaread::SOURCE);
        assert!(host.lanes > Some(4) && host.events.iter().any(|e| e.0 == "lane_jump"), "the control skips the step: {host:?}");
        let line = lanes(crate::statusreading::SOURCE);
        assert!(line.lanes <= Some(4) && !line.events.iter().any(|e| e.0 == "lane_jump"), "{line:?}");
    }

    #[test]
    fn plan_lanes_reads_vendor_plan_constant() {
        let s = Settings::from_doc(serde_json::Map::from_iter([(
            PLAN_KEY.into(),
            json!(["devin-swe2f=7:basis=swe-2-flash-free-plan-rate-limited-at-7-concurrent-subagents-measured-11-22"]),
        )]));
        let (n, said) = plan_lanes("devin-swe2f", &s).expect("devin-swe2f plan constant");
        assert_eq!(n, 7);
        assert!(said.starts_with("7 in subagent_cap.family_plan_lanes (swe-2-flash-free-plan"), "{said}");
        assert_eq!(plan_lanes("other", &s), None);
    }
