use super::*;
    use crate::publisher::fold::{fold, Account, FoldCfg, Point};

    const NOW: f64 = 1_798_600_000.0;

    /// Five accounts filled `ago` hours back: the old week burned 1.25 points an hour each, the new one `new`.
    fn pool(ago: f64, new: f64) -> Pool {
        let cfg = FoldCfg { windows: vec![("2h".into(), 7200), ("24h".into(), 86_400)], dry_window: "24h".into(),
                            recent: Some(("2h".into(), 7200)), recent_ratio: 2.0, fresh_s: 900.0, tol_s: 3600.0, drop_pct: 2.0,
                            assume_stale: true, assume_max_age_s: 86_400.0, week_s: 168.0 * HOUR, min_refill_pct: 5.0 };
        let accounts: Vec<Account> = [("a", 1.0), ("b", 0.05), ("c", 0.05), ("d", 0.05), ("e", 0.05)].iter().map(|(name, size)| {
            let series: Vec<Point> = (0..=120).rev().map(|i| {
                let h = f64::from(i) * 0.25;
                if h > ago { (NOW - h * HOUR, 40.0 + 1.25 * (30.0 - h), Some(NOW + 50.0 * HOUR)) }
                else { (NOW - h * HOUR, new * (ago - h), Some(NOW + (168.0 - ago) * HOUR)) }
            }).collect();
            Account { key: format!("k-{name}"), label: format!("member-{name}"), series, source: json!("native"),
                      takeable: json!(true), size: Some(*size), own_history: true, drawn: json!(true), ..Default::default() }
        }).collect();
        let fig = fold(&accounts, NOW, &cfg, None, &Value::Null, &[], json!({}));
        let left = fig["room"]["pct"].as_f64().unwrap();
        Pool::of(&json!({"name": "codex pool", "family": "openai", "scope": "shared", "state": "ON PACE", "quota_known": true,
                         "takeability_known": true, "remaining_pct": left, "capacity_pct": 120.0, "ts": NOW - 60.0,
                         "next_reset_at": NOW + (168.0 - ago) * HOUR, "actual_pct_per_h": fig["dry"]["pct_per_h"], "fold": fig}),
                 NOW, None, None)
    }

    fn judged(pool: Pool) -> Mode {
        let seats = [Spender { name: "seat-a", family: Some("codex"), project: Some("dev"), running: Some(2), refused: None }];
        let out = judge(std::path::Path::new(""), &[pool], &seats, None, Ok(&BTreeMap::new()), &BTreeMap::new(), &Settings::empty(), NOW, None);
        out.get("codex").cloned().expect("codex judged")
    }

    // danger: reached-people: a fresh week is rationed for what the week before it spent.
    #[test]
    fn the_hours_before_a_refill_do_not_count_for_the_week_after_it() {
        let m = judged(pool(0.25, 0.0));
        assert_eq!(m.mode, "MIDDLE", "{m:?}");
        assert!(m.why.contains("unread since the refill"), "{}", m.why);
        // Three hours in: only the new week's hours, slow here, so no SIP.
        let slow = pool(3.0, 0.3);
        assert_eq!(slow.burn_pct_h, Some(0.36), "1.2 sizes x 0.3");
        assert_eq!(judged(slow).mode, "MIDDLE");
        // A burst measured inside the new week is still read.
        assert_eq!(judged(pool(3.0, 3.0)).mode, "SIP");
    }
