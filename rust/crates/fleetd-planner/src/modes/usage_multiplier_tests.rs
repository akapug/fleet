
use super::*;
use crate::publisher::kernel::forecast;

const NOW: f64 = 1_798_416_000.0;
const HOUR: f64 = 3600.0;
/// The pool's one member resets 72 h out, past the promo's end.
const RESET_H: f64 = 72.0;
const RATE: f64 = 0.5;

/// One member's fold row and the pool the modes judge, its forecast the dated walk over that row.
fn pool(left: f64, reset_h: f64) -> Pool {
    let reset = NOW + reset_h * HOUR;
    let row = (json!({"key": "m1", "label": "a@example.com", "reset_rule": null}),
               json!({"used_pct": 100.0 - left, "reset_at": reset, "banked": null}));
    let sizes = BTreeMap::from([("m1".to_owned(), 1.0)]);
    let w = forecast(&[row], &sizes, Some(RATE), NOW, 168.0, 0.0, 0.0, None, None, &[], &[]);
    let fold = json!({"room": {"pct": left}, "base": {},
                      "accounts": [{"key": "m1", "label": "a@example.com", "state": "fresh", "left_pct": left,
                                    "next_reset_at": reset, "size": 1.0}],
                      "dry": {"through": w["through"], "window_h": 168.0, "known": true,
                              "break_even_pct_per_h": w["break_even_pct_per_h"]}});
    let mut p = Pool { name: "claude max pool".into(), family: "claude".into(), quota_known: true, remaining_pct: Some(left),
                       burn_pct_h: Some(RATE), reset_h: Some(reset_h), members: vec!["a@example.com".into()],
                       ..Default::default() };
    p.room.insert("fold".into(), fold);
    p.forecast = crate::pools::Forecast { break_even: w["break_even_pct_per_h"].as_f64(), through: w["through"].as_f64(),
                                          known: true, ..Default::default() };
    p
}

fn with(words: &[&str]) -> Settings {
    Settings::from_doc([("capacity.usage_multipliers".to_owned(), json!(words))].into_iter().collect())
}

/// The pool %/h MIDDLE allows, as the modes see the pool (`seen`), and the debit's why.
fn paced(s: &Settings, p: &Pool) -> (f64, Option<String>) {
    let cx = Ctx { s, rows: table(s), now: NOW };
    let seen = cx.seen(p, "claude", &Value::Null, &[]);
    (cx.allowed(&seen.pool, "MIDDLE", None).0.expect("a pace"), seen.drawn_why)
}

const TONIGHT: f64 = NOW + 3.0 * 24.0 * HOUR + 6.0 * HOUR + 60.0;
const END: f64 = NOW + 7.0 * 24.0 * HOUR;

/// Four accounts with 1, 1, 78 and 100% left, refilling Sat 11 PM, Mon 8 PM, Mon 11 PM and Wed (PT), at 5.06%/h: only the
/// Saturday refill comes before the end of x2.
fn tonight(burn: f64) -> Pool {
    let accounts: Vec<Value> = [(1.0, 6.0, 7.0), (1.0, 8.0, 4.0), (78.0, 8.0, 7.0), (100.0, 9.0, 13.0)].iter().enumerate()
        .map(|(i, (left, day, hour))| json!({"label": format!("a{i}"), "used_pct": 100.0 - left, "size": 1.0,
                                             "reset_at": NOW + day * 24.0 * HOUR + hour * HOUR})).collect();
    let through = NOW + 9.0 * 24.0 * HOUR + 13.0 * HOUR;
    let mut p = Pool { name: "claude max pool".into(), family: "claude".into(), quota_known: true, remaining_pct: Some(180.0),
                       burn_pct_h: Some(burn), ..Default::default() };
    p.room.insert("reset_walk".into(), json!({"accounts": accounts}));
    let dry = TONIGHT + 180.0 / burn * HOUR;
    p.forecast = crate::pools::Forecast { break_even: Some(1.2), through: Some(through), dry_at: (dry < through).then_some(dry),
                                          known: true, ..Default::default() };
    p
}

/// (mode, why, the pace the mode allows, its why, the drop's words) of tonight's reading under `words`.
fn judged(words: &[&str], burn: f64) -> (String, String, f64, String, Option<String>) {
    let s = with(words);
    let cx = Ctx { s: &s, rows: table(&s), now: TONIGHT };
    let seen = cx.seen(&tonight(burn), "claude", &Value::Null, &[]);
    let (mode, why) = cx.by_reading(&seen.pool, 0.0, cx.overspend(&seen.pool).as_deref());
    let (rate, said) = cx.allowed(&seen.pool, &mode, None);
    (mode, why, rate.expect("a pace"), said, seen.drawn_why)
}

#[test]
fn a_live_x2_word_paces_the_pool_to_its_end_not_to_the_last_refill() {
    const WORD: &[&str] = &["anthropic:x2@2027-01-04T00:00:00Z"];
    // 180 points to the Saturday refill (73 h) is slower than 280 to the end (90 h): the pool may not stand empty before it.
    let want = 180.0 / ((NOW + 6.0 * 24.0 * HOUR + 7.0 * HOUR - TONIGHT) / HOUR);
    let line = "to be used by Sun 4:00 PM, the end of x2: 2.5%/h until the refill Sat 11:00 PM, then 5.9%/h";
    let (mode, why, rate, said, drawn) = judged(WORD, 5.06);
    assert_eq!(mode, "SIP", "{why}");
    assert!((rate - want).abs() < 1e-6, "allowed {rate}, not {want} ({said})");
    assert!(why.contains("whole pool dry in 35.6h at its pace, 37.4h before the refill Sat 11:00 PM") && why.contains(line), "{why}");
    assert_eq!(said, line);
    assert!(drawn.is_some_and(|d| d.contains(line)), "the board's room says the horizon");
    let (mode, why, rate, ..) = judged(WORD, 2.2);
    assert_ne!(mode, "SIP", "a pace under the allowed one: {why}");
    assert!((rate - want).abs() < 1e-6, "{rate}");
    // 3.0%/h is under the total to the end (3.1) and still empties the pool before Saturday.
    assert_eq!(judged(WORD, 3.0).0, "SIP");
    // Inside the last 24 h the drop is not counted on top of the horizon: the room to the end is the meter's own.
    let s = with(WORD);
    let cx = Ctx { s: &s, rows: table(&s), now: END - 12.0 * HOUR };
    let mut late = tonight(3.0);
    late.forecast.dry_at = None;
    let seen = cx.seen(&late, "claude", &Value::Null, &[]);
    assert_eq!((seen.drawn, seen.pool.remaining_pct, seen.pool.forecast.through), (0.0, Some(180.0), Some(END)));
    // Without the word, and past its end, the old judgment.
    for words in [&[][..], &["anthropic:x2@2026-12-30T00:00:00Z"]] {
        let (mode, why, rate, said, drawn) = judged(words, 5.06);
        assert_eq!((mode.as_str(), why.as_str()),
                   ("SIP", "whole pool dry in 35.6h at its pace, 4d19h before the forecast's last refill"));
        assert_eq!(said, "80% of the whole-pool forecast: lane-policy break-even 1.20%/h less the 25% reserve over 151h");
        assert!(rate < 1.1 && drawn.is_none(), "{rate} {drawn:?}");
    }
}

#[test]
fn a_member_word_plans_the_drop_for_that_member() {
    let unboosted = paced(&with(&[]), &pool(30.0, RESET_H)).0;
    let rate = paced(&with(&["anthropic:a@example.com:x2@2026-12-29T00:00:00Z"]), &pool(80.0, RESET_H)).0;
    assert!((rate - unboosted).abs() < 1e-6, "{rate} vs {unboosted}");
    let other = paced(&with(&["anthropic:b@example.com:x2@2026-12-29T00:00:00Z"]), &pool(80.0, RESET_H)).0;
    assert!((other - paced(&with(&[]), &pool(80.0, RESET_H)).0).abs() < 1e-9, "another member's word moves nothing");
}

#[test]
fn before_its_lead_a_members_boosted_reading_paces_the_pool() {
    let boosted = paced(&with(&[]), &pool(80.0, RESET_H)).0;
    let (rate, why) = paced(&with(&["anthropic:a@example.com:x2@2026-12-30T00:00:00Z"]), &pool(80.0, RESET_H));
    assert!((rate - boosted).abs() < 1e-9, "48h out, past the 24h lead: the boosted reading ({rate} vs {boosted})");
    assert!(why.is_some_and(|w| w.contains("2026-12-29")), "the word says when its drop is planned");
}

#[test]
fn a_word_past_its_end_is_ignored_by_itself() {
    let boosted = paced(&with(&[]), &pool(80.0, RESET_H)).0;
    let (rate, why) = paced(&with(&["anthropic:x2@2026-12-27T23:00:00Z"]), &pool(80.0, RESET_H));
    assert!((rate - boosted).abs() < 1e-9 && why.is_none(), "{rate} {why:?}");
}

#[test]
fn a_member_that_refills_before_the_end_keeps_its_room() {
    let plain = paced(&with(&[]), &pool(80.0, 12.0)).0;
    let rate = paced(&with(&["anthropic:x2@2026-12-29T00:00:00Z"]), &pool(80.0, 12.0)).0;
    assert!((rate - plain).abs() < 1e-9, "its current room is spent before its own refill, never cut ({rate} vs {plain})");
}

#[test]
fn a_malformed_word_is_a_named_refusal_never_a_silent_one() {
    let boosted = paced(&with(&[]), &pool(80.0, RESET_H)).0;
    for word in ["anthropic:2x@2026-12-29T00:00:00Z", "anthropic:x2", "anthropic:x0.5@2026-12-29T00:00:00Z",
                 "anthropic:x2@tomorrow", ":x2@2026-12-29T00:00:00Z"] {
        let (rate, why) = paced(&with(&[word]), &pool(80.0, RESET_H));
        assert!((rate - boosted).abs() < 1e-9, "{word}: {rate}");
        let why = why.unwrap_or_default();
        assert!(why.contains("refused") && why.contains(word), "{word}: {why}");
    }
}

/// An UNKNOWN pool (its quota did not read) carries no planned-drop number: fresh fold accounts beside an unread quota
/// prove no room, so the mode row says no "x2 until" and debits nothing; its read row stays as without the word.
#[test]
fn an_unknown_pool_carries_no_planned_drop() {
    let mut p = pool(80.0, RESET_H);
    p.quota_known = false;
    p.remaining_pct = None;
    let judged = |s: &Settings| {
        let cx = Ctx { s, rows: table(s), now: NOW };
        let seen = cx.seen(&p, "claude", &Value::Null, &[]);
        (seen.drawn, seen.drawn_why, seen.pool.remaining_pct)
    };
    let plain = judged(&with(&[]));
    let (drawn, why, left) = judged(&with(&["anthropic:x2@2026-12-29T00:00:00Z"]));
    assert_eq!(drawn, 0.0, "an UNKNOWN pool debits no planned drop");
    assert!(!why.as_deref().unwrap_or_default().contains("x2 until"), "{why:?}");
    assert_eq!((drawn, why, left), plain, "the read row stays as without the word");
}

/// A member the pool's room does not count (a stale reading left out, a size not known, an account that takes no seat) has
/// no room to lose: the drop is the counted members' alone, and the walk still reads.
#[test]
fn a_member_out_of_the_room_is_debited_nothing_and_the_walk_still_reads() {
    let s = with(&["anthropic:a@example.com:x2@2026-12-29T00:00:00Z", "anthropic:b@example.com:x2@2026-12-29T00:00:00Z"]);
    let cx = Ctx { s: &s, rows: table(&s), now: NOW };
    let seen = |p: &Pool| {
        let seen = cx.seen(p, "claude", &Value::Null, &[]);
        assert!(!seen.pool.forecast.adjustment_unread, "{:?}", seen.pool.forecast.why);
        (seen.drawn, seen.pool.remaining_pct, seen.pool.forecast.break_even, seen.drawn_why)
    };
    let alone = seen(&pool(80.0, RESET_H));
    assert_eq!(alone.0, 50.0, "the control: the counted member's drop");
    for (out, mark) in [("excluded", json!("evenpace.assume_stale is off")), ("unsized", json!(true)), ("takeable", json!(false))] {
        let mut p = pool(80.0, RESET_H);
        let mut row = json!({"key": "m2", "label": "b@example.com", "state": "aged", "left_pct": 60.0,
                             "next_reset_at": NOW + RESET_H * HOUR, "size": 1.0});
        row[out] = mark;
        p.room.get_mut("fold").unwrap()["accounts"].as_array_mut().unwrap().push(row);
        assert_eq!(seen(&p), alone, "{out}");
    }
}

/// Produce a Claude pool record over a 24h native meter series `samples` (`(ts, used_pct)`), with `words` as
/// `capacity.usage_multipliers` and `capacity.pace.recent_window_s = 0` so `dry` reads the 24h burn window directly.
fn produced_claude_24h(tag: &str, words: &[&str], samples: &[(f64, f64)]) -> Value {
    use crate::publisher::{self, Histories};
    use fleetd_infra::tail::Delta;

    let root = std::env::temp_dir().join(format!("g5-mult-burn-{tag}-{}", std::process::id()));
    let user = root.join("home");
    let claude_homes = user.join("claude-homes");
    let home_a = claude_homes.join("a");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".state")).unwrap();
    std::fs::create_dir_all(&home_a).unwrap();
    std::fs::write(home_a.join(".claude.json"), json!({"oauthAccount": {"emailAddress": "a@example.com"}}).to_string()).unwrap();

    let reset = NOW + RESET_H * HOUR;
    let last_used = samples.last().map_or(0.0, |p| p.1);
    let key = publisher::measured_key("a@example.com");
    std::fs::write(root.join(".state/longtail-usage.json"), json!({
        "v": 1, "at": NOW, "families": {}, "accounts": {
            "claude:a\u{2026}@example.com": {
                "provider": "claude", "status": "ok", "active": true, "updated_at": NOW, "error": null,
                "identity_key": key, "session_unopened": false, "buckets": [],
                "windows": [
                    {"label": "5h", "used_pct": 10.0, "reset_at": NOW + 3.0 * HOUR, "window_min": 300.0},
                    {"label": "7d", "used_pct": last_used, "reset_at": reset, "window_min": 10080.0},
                ]
            }
        }
    }).to_string()).unwrap();

    let mut doc = serde_json::Map::new();
    doc.insert("capacity.usage_multipliers".into(), json!(words));
    doc.insert("capacity.pace.recent_window_s".into(), json!(0));
    doc.insert("quota.claude_homes".into(), json!(claude_homes.to_string_lossy()));
    doc.insert("quota.codex_homes".into(), json!(user.join("codex-homes").to_string_lossy()));
    doc.insert("seats.orca_user_data".into(), json!(user.join("orca").to_string_lossy()));
    let s = Settings::from_doc(doc);

    let mut held = Histories::new(&s);
    let lines: String = samples.iter().map(|&(ts, used)| {
        let probed = publisher::epoch_ts(ts);
        format!("{}\n", json!({
            "provider": "anthropic", "account": "a@example.com", "answers_as": "a@example.com",
            "status": "allowed", "tier": "Max", "probed_at": probed,
            "gauges": [
                {"label": "7d", "utilization": used / 100.0, "reset": reset},
                {"label": "5h", "utilization": 0.10, "reset": NOW + 3.0 * HOUR},
            ]
        }))
    }).collect();
    held.native.feed(&Delta { bytes: lines.into_bytes(), reset: false });

    let record = publisher::produce(&root, &user, &s, NOW, None, &mut held);
    let _ = std::fs::remove_dir_all(&root);
    record["families"]["anthropic"].clone()
}

/// 24h series ending at `NOW` with steady `2%/h` real burn and a `30% -> 60%` x2 rescaling jump across `T_end = NOW - 12h`.
fn series_with_mid_jump(jump_at: f64) -> Vec<(f64, f64)> {
    // 30-minute samples from NOW - 24h to NOW; jump happens between jump_at - 0.5h and jump_at + 0.5h (no point at jump_at).
    (0..=48).filter_map(|i| {
        let ts = NOW - 24.0 * HOUR + (i as f64) * 0.5 * HOUR;
        if (ts - jump_at).abs() < 1.0 {
            return None;
        }
        let elapsed_h = (ts - (NOW - 24.0 * HOUR)) / HOUR;
        let used = if ts < jump_at { 6.0 + 2.0 * elapsed_h } else { 36.0 + 2.0 * elapsed_h };
        Some((ts, used))
    }).collect()
}

fn pace_24h(pool_doc: &Value) -> (f64, bool) {
    let p = pool_doc["fold"]["pace"].as_array().unwrap_or_else(|| panic!("no fold pace: {pool_doc}"))
        .iter().find(|p| p["window"] == "24h").unwrap_or_else(|| panic!("no 24h pace: {pool_doc}"));
    (p["pct_per_h"].as_f64().unwrap_or_else(|| panic!("no 24h pct_per_h: {p}")), p["floor"] == true)
}

#[test]
fn a_24h_burn_window_skips_the_meter_jump_at_a_usage_multiplier_end() {
    let t_end = NOW - 12.0 * HOUR;
    let samples = series_with_mid_jump(t_end);

    // Control (no multiplier word): includes the +30% jump -> (84 - 6) / 24 = 3.25%/h false spike.
    let control = produced_claude_24h("ctrl", &[], &samples);
    let (ctrl_rate, _) = pace_24h(&control);
    assert!((ctrl_rate - 3.25).abs() < 0.05, "control should include the +30% spike: {ctrl_rate} ({control})");

    // Matching family word (expired 12h ago): skips the jump at T_end -> true 2.0%/h, no spike, not a floor.
    for word in [
        "anthropic:x2@2026-12-27T12:00:00Z",
        "claude:x2@2026-12-27T12:00:00Z",
        "anthropic:a@example.com:x2@2026-12-27T12:00:00Z",
    ] {
        let doc = produced_claude_24h("match", &[word], &samples);
        let (rate, floor) = pace_24h(&doc);
        assert!((rate - 2.0).abs() < 0.05, "{word}: expected ~2.0%/h, got {rate}%/h ({doc})");
        assert!(!floor, "{word}: clean jump skip should not be a floor: {}", doc["fold"]["pace"]);
        let dry = doc["fold"]["dry"]["pct_per_h"].as_f64().expect("dry pct_per_h");
        let actual = doc["actual_pct_per_h"].as_f64().expect("actual_pct_per_h");
        assert!((dry - 2.0).abs() < 0.05 && (actual - 2.0).abs() < 0.05, "{word}: dry={dry} actual={actual}");
    }

    // Non-matching member or family: jump is NOT skipped, spike still measured normally.
    for word in [
        "anthropic:b@example.com:x2@2026-12-27T12:00:00Z",
        "codex:x2@2026-12-27T12:00:00Z",
    ] {
        let doc = produced_claude_24h("other", &[word], &samples);
        let (rate, _) = pace_24h(&doc);
        assert!((rate - 3.25).abs() < 0.05, "{word}: non-matching word must not skip jump: {rate}%/h");
    }

    // Genuine spike at a timestamp with NO matching multiplier end (jump at NOW - 4h while T_end is NOW - 12h): measured!
    let genuine_samples = series_with_mid_jump(NOW - 4.0 * HOUR);
    let genuine = produced_claude_24h("genuine", &["anthropic:x2@2026-12-27T12:00:00Z"], &genuine_samples);
    let (gen_rate, _) = pace_24h(&genuine);
    assert!(gen_rate > 3.0, "genuine spike away from T_end must still be measured: {gen_rate}%/h");
}

#[test]
fn a_burn_window_with_a_doubled_post_end_rate_measures_both_sides_without_the_jump() {
    let t_end = NOW - 12.0 * HOUR;
    // 1%/h before T_end (8% -> 19.5% over 11.5h), x2 jump across T_end (20% -> 40%), 2%/h after T_end (41% -> 64% over 11.5h).
    // True burn rate across the 23h of non-straddling segments = (11.5 + 23.0) / 23.0 = 1.500%/h.
    let samples: Vec<(f64, f64)> = (0..=48).filter_map(|i| {
        let ts = NOW - 24.0 * HOUR + (i as f64) * 0.5 * HOUR;
        if (ts - t_end).abs() < 1.0 {
            return None;
        }
        let used = if ts < t_end {
            8.0 + 1.0 * ((ts - (NOW - 24.0 * HOUR)) / HOUR)
        } else {
            40.0 + 2.0 * ((ts - t_end) / HOUR)
        };
        Some((ts, used))
    }).collect();

    let ctrl = produced_claude_24h("dbl-ctrl", &[], &samples);
    assert!(pace_24h(&ctrl).0 > 2.2, "control includes +20% jump: {:?}", pace_24h(&ctrl));

    let fixed = produced_claude_24h("dbl-fix", &["anthropic:x2@2026-12-27T12:00:00Z"], &samples);
    let (rate, floor) = pace_24h(&fixed);
    assert!((rate - 1.5).abs() < 0.05 && !floor, "expected ~1.5%/h without jump, got {rate}%/h floor={floor}");
}

#[test]
fn agy_meter_pace_skips_the_remaining_drop_at_a_usage_multiplier_end() {
    let t_end = NOW - 12.0 * HOUR;
    // Remaining fraction drops steadily at 2%/h, with an artificial -30% drop across T_end.
    let history: Value = json!(series_with_mid_jump(t_end).into_iter()
        .map(|(ts, used)| json!([ts, (100.0 - used) / 100.0]))
        .collect::<Vec<_>>());
    let day_rate = |s: &Settings| {
        crate::agymeter::meter_pace(&history, NOW, s, "antigravity", Some("acct1"), None).as_array().expect("paces")
            .iter().find(|w| w["window"] == "24h").expect("24h")["pct_per_h"].as_f64().expect("pct_per_h")
    };
    let ctrl = day_rate(&with(&[]));
    assert!((ctrl - 3.25).abs() < 0.05, "control includes jump: {ctrl}");
    let skipped = day_rate(&with(&["antigravity:x2@2026-12-27T12:00:00Z"]));
    assert!((skipped - 2.0).abs() < 0.05, "matching antigravity multiplier end skips jump: {skipped}");
    let member_skipped = day_rate(&with(&["antigravity:acct1:x2@2026-12-27T12:00:00Z"]));
    assert!((member_skipped - 2.0).abs() < 0.05, "matching antigravity member word skips jump: {member_skipped}");
    let other_member = day_rate(&with(&["antigravity:acct2:x2@2026-12-27T12:00:00Z"]));
    assert!((other_member - 3.25).abs() < 0.05, "other member does not skip jump: {other_member}");
    let other_fam = day_rate(&with(&["codex:x2@2026-12-27T12:00:00Z"]));
    assert!((other_fam - 3.25).abs() < 0.05, "other family does not skip jump: {other_fam}");
}

#[test]
fn a_reading_landing_right_on_the_multiplier_end_skips_the_jump_on_either_side_and_straddle_only_is_unknown() {
    let t_end = NOW - 12.0 * HOUR;
    let reset = Some(NOW + RESET_H * HOUR);

    // Pre-jump reading lands at exact T_end (30%), next reading at T_end + 0.5h is 61%: still 2.0%/h.
    let pre_at_end: Vec<(f64, f64, Option<f64>)> = (0..=48).map(|i| {
        let ts = NOW - 24.0 * HOUR + (i as f64) * 0.5 * HOUR;
        let h = (ts - (NOW - 24.0 * HOUR)) / HOUR;
        let used = if ts <= t_end { 6.0 + 2.0 * h } else { 36.0 + 2.0 * h };
        (ts, used, reset)
    }).collect();
    let got_pre = crate::publisher::fold::window_pace(&pre_at_end, NOW, "24h", 86_400, 3600.0, 5.0, &[t_end], 0.0);
    assert!((got_pre["pct_per_h"].as_f64().unwrap() - 2.0).abs() < 0.05 && got_pre["floor"] == false, "{got_pre}");

    // Post-jump reading lands at exact T_end (60%), previous at T_end - 0.5h is 29%: still 2.0%/h.
    let post_at_end: Vec<(f64, f64, Option<f64>)> = (0..=48).map(|i| {
        let ts = NOW - 24.0 * HOUR + (i as f64) * 0.5 * HOUR;
        let h = (ts - (NOW - 24.0 * HOUR)) / HOUR;
        let used = if ts < t_end { 6.0 + 2.0 * h } else { 36.0 + 2.0 * h };
        (ts, used, reset)
    }).collect();
    let got_post = crate::publisher::fold::window_pace(&post_at_end, NOW, "24h", 86_400, 3600.0, 5.0, &[t_end], 0.0);
    assert!((got_post["pct_per_h"].as_f64().unwrap() - 2.0).abs() < 0.05 && got_post["floor"] == false, "{got_post}");

    // Only a single straddling pair across T_end: must return UNKNOWN (null pct_per_h), never 0.0 or a spike.
    let only_straddle = vec![(NOW - 24.0 * HOUR, 30.0, reset), (NOW, 60.0, reset)];
    let got_unk = crate::publisher::fold::window_pace(&only_straddle, NOW, "24h", 86_400, 3600.0, 5.0, &[t_end], 0.0);
    assert!(got_unk["pct_per_h"].is_null(), "straddle-only window must be UNKNOWN: {got_unk}");
    assert!(got_unk["why"].as_str().unwrap_or_default().contains("usage multiplier end"), "{got_unk}");
}

// danger: stuck: masked Claude pools carry measured_key(email) with no member_logins, so missing that drop runs a member into the post-promo wall.
#[test]
fn a_masked_claude_pool_matches_member_email_word_in_multiplier_drop() {
    let key = crate::publisher::measured_key("a@example.com");
    let mut p = pool(80.0, RESET_H);
    p.members = vec!["a\u{2026}@example.com".into()];
    let fold = p.room.get_mut("fold").unwrap();
    fold["accounts"][0]["key"] = json!(key);
    fold["accounts"][0]["label"] = json!("a\u{2026}@example.com");
    let boosted = paced(&with(&[]), &p).0;
    let unboosted = paced(&with(&[]), &pool(30.0, RESET_H)).0;
    let matched = paced(&with(&["anthropic:a@example.com:x2@2026-12-29T00:00:00Z"]), &p).0;
    assert!((matched - unboosted).abs() < 1e-6, "email word must match measured_key on masked Claude pool: {matched} vs {unboosted}");
    let other = paced(&with(&["anthropic:b@example.com:x2@2026-12-29T00:00:00Z"]), &p).0;
    assert!((other - boosted).abs() < 1e-9, "other email must not debit masked Claude pool: {other} vs {boosted}");
}

// danger: stuck: email-scoped antigravity multiplier ends must skip the xN drop in joint_pace or autoswitch reads a false 24h burn spike.
#[test]
fn agy_joint_pace_skips_the_jump_for_an_email_scoped_multiplier_word() {
    let t_end = NOW - 12.0 * HOUR;
    let root = std::env::temp_dir().join(format!("g5-mult-joint-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".state")).unwrap();
    let history: Value = json!(series_with_mid_jump(t_end).into_iter()
        .map(|(ts, used)| json!([ts, (100.0 - used) / 100.0]))
        .collect::<Vec<_>>());
    let doc = json!({
        "v": crate::agymeter::RECORD_V, "at": NOW, "bucket": "weekly", "source": "orca",
        "accounts": [{"name": "acct1", "account_id": "id-1", "group": "g1", "remaining": 0.16,
                      "resets_at": NOW + RESET_H * HOUR, "login_digest": crate::credhomes::login_digest("alice@example.com")}],
        "history": {"acct1": history},
    });
    std::fs::write(root.join(".state/agy-usage.json"), doc.to_string()).unwrap();
    let s_with = |words: &[&str]| Settings::from_doc([
        ("capacity.usage_multipliers".to_owned(), json!(words)),
        ("autoswitch.agy_usage_record".to_owned(), json!("agy-usage.json")),
        ("autoswitch.agy_weekly_bucket".to_owned(), json!("weekly")),
    ].into_iter().collect());
    let ctrl = crate::agymeter::joint_pace(&root, &s_with(&[]), NOW).expect("control joint_pace");
    assert!((ctrl - 0.78).abs() < 0.02, "control includes +30% jump (~0.78): {ctrl}");
    let email_skip = crate::agymeter::joint_pace(&root, &s_with(&["antigravity:alice@example.com:x2@2026-12-27T12:00:00Z"]), NOW).expect("email-scoped joint_pace");
    assert!((email_skip - 0.48).abs() < 0.02, "email-scoped multiplier must skip jump in joint_pace (~0.48): {email_skip}");
    let other = crate::agymeter::joint_pace(&root, &s_with(&["antigravity:bob@example.com:x2@2026-12-27T12:00:00Z"]), NOW).expect("other-email joint_pace");
    assert!((other - 0.78).abs() < 0.02, "other email must not skip jump: {other}");
    let _ = std::fs::remove_dir_all(&root);
}

// danger: stuck: email-scoped antigravity multiplier ends must skip the xN drop in weekly_marginal_burn or lane-width fits corrupt.
#[test]
fn weekly_marginal_burn_skips_the_jump_for_an_email_scoped_multiplier_word() {
    let (t_end, start, step_h) = (NOW - 5.0 * HOUR, NOW - 14.0 * HOUR, 0.25_f64);
    let lanes_at = |h: f64| match (h / 2.0).floor() as i64 { 0 => 1.0, 1 => 2.0, 2 => 3.0, 3 => 4.0, 4 => 1.0, 5 => 3.0, _ => 4.0 };
    let (mut rem, mut hist, mut lane_samples) = (0.95_f64, Vec::new(), Vec::new());
    for i in 0..=56 {
        let (h, ts) = (i as f64 * step_h, start + i as f64 * step_h * HOUR);
        if i > 0 {
            let prev_ts = start + (i - 1) as f64 * step_h * HOUR;
            rem -= (0.5 + lanes_at((i - 1) as f64 * step_h)) * step_h / 100.0;
            if prev_ts < t_end && t_end <= ts { rem -= 0.30; }
        }
        hist.push(json!([ts, rem.max(0.01)]));
        lane_samples.push((ts, lanes_at(h)));
    }
    let mut p = Pool { name: "g1 pool acct1".into(), family: "antigravity".into(), provider: Some("antigravity".into()),
                       quota_known: true, remaining_pct: Some(rem * 100.0), members: vec!["acct1".into()], ..Default::default() };
    p.room.insert("account".into(), json!("acct1"));
    p.room.insert("login_digests".into(), json!([crate::credhomes::login_digest("alice@example.com")]));
    p.room.insert("weekly_meter".into(), json!({"history": hist}));
    let ctrl = weekly_marginal_burn(&[&p], &lane_samples, &with(&[]), NOW);
    assert!(ctrl.is_none_or(|m| (m.slope_pct_h - 1.0).abs() > 0.3), "control should be corrupted by -30% jump: {ctrl:?}");
    let mb = weekly_marginal_burn(&[&p], &lane_samples, &with(&["antigravity:alice@example.com:x2@2026-12-27T19:00:00Z"]), NOW)
        .expect("email-scoped multiplier end should skip straddling window in weekly_marginal_burn");
    assert!((mb.slope_pct_h - 1.0).abs() < 0.15 && (mb.base_pct_h - 0.5).abs() < 0.25, "unexpected marginal burn: {mb:?}");
}
