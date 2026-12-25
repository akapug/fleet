
use super::*;

const NOW: f64 = 1_797_536_468.657_229_7;
const HOUR: f64 = 3600.0;

fn allowed(p: &Pool, mode: &str) -> f64 {
    let s = Settings::empty();
    let cx = Ctx { s: &s, rows: table(&s), now: NOW };
    cx.allowed(p, mode, None).0.expect("a pace")
}

fn pool(left: f64, reset_h: f64, through_h: f64, refills_first: Option<&str>) -> Pool {
    let mut p = Pool { name: "gemini models weekly".into(), family: "antigravity".into(), quota_known: true,
                       remaining_pct: Some(left), reset_h: Some(reset_h), ..Default::default() };
    p.forecast = crate::pools::Forecast { break_even: Some(left / reset_h), through: Some(NOW + through_h * HOUR), known: true,
                                          ..Default::default() };
    if let Some(who) = refills_first {
        p.room.insert("refills_first".into(), json!(who));
    }
    p
}

/// Today's record (capacity-modes.jsonl at 1797536468): 64% left of 200%, acct2 (empty) refills in 50.19 h, acct1 later
/// (5d06h). Holding the 25% reserve at acct2's refill read 0.6216%/h under SIP, the room acct1 then lost at its own reset.
#[test]
fn an_earlier_accounts_refill_holds_no_reserve() {
    let first = (1_797_717_152.0 - NOW) / HOUR;
    let p = pool(64.0, first, 126.0, Some("acct2"));
    let even = 64.0 / first;
    let sip = allowed(&p, "SIP");
    assert!((sip - 0.8 * (even - 25.0 / 126.0)).abs() < 1e-6, "SIP keeps its 0.8 share of break-even less the reserve over the \
            whole walk: {sip}");
    assert!(sip > 0.85, "the reserve was held at acct2's refill (main read 0.6216): {sip}");
    let middle = allowed(&p, "MIDDLE");
    assert!((middle - (even - 25.0 / 126.0)).abs() < 1e-6, "{middle}");
}

/// The falsifier: one account and no earlier refill keeps its whole reserve at its own reset.
#[test]
fn one_account_with_no_earlier_refill_still_holds_the_reserve() {
    let p = pool(64.0, 50.19, 50.19, None);
    let middle = allowed(&p, "MIDDLE");
    assert!((middle - (64.0 - 25.0) / 50.19).abs() < 1e-6, "the reserve vanished: {middle}");
}

/// danger: money: SIP stranding an expiring account on Claude/Codex pools and false refill pages on account changes.
#[test]
fn multi_account_floor_and_account_count_change_refill_guard() {
    let s = Settings::empty();
    let cx = Ctx { s: &s, rows: table(&s), now: NOW };
    let make = |fam: &str, left: f64, be: f64, accts: Value, through_h: f64| {
        let mut p = Pool { name: format!("{fam} pool"), family: fam.into(), quota_known: true,
                           remaining_pct: Some(left), ..Default::default() };
        p.forecast = crate::pools::Forecast { break_even: Some(be), through: Some(NOW + through_h * HOUR), known: true, ..Default::default() };
        p.room.insert("reset_walk".into(), json!({"accounts": accts}));
        p
    };
    let claude = make("claude", 189.7, 2.367, json!([
        {"label": "b", "used_pct": 9.3, "reset_at": NOW + 44.5 * HOUR, "size": 1.0},
        {"label": "a", "used_pct": 1.0, "reset_at": NOW + 122.4 * HOUR, "size": 1.0}
    ]), 122.4);
    assert!(cx.allowed(&claude, "SIP", None).0.unwrap() + 1e-6 >= 90.7 / 44.5);

    let codex = make("codex", 100.0, 1.19, json!([
        {"label": "b", "used_pct": 10.0, "reset_at": NOW + 30.0 * HOUR, "size": 1.0},
        {"label": "a", "used_pct": 90.0, "reset_at": NOW + 168.0 * HOUR, "size": 1.0}
    ]), 168.0);
    assert!(cx.allowed(&codex, "MIDDLE", None).0.unwrap() + 1e-6 >= 3.0);

    // Single-account pool with reset_walk still keeps its 25% reserve.
    let single = make("claude", 64.0, 64.0 / 50.0, json!([{"label": "a", "used_pct": 36.0, "reset_at": NOW + 50.0 * HOUR, "size": 1.0}]), 50.0);
    assert!((cx.allowed(&single, "MIDDLE", None).0.unwrap() - (64.0 - 25.0) / 50.0).abs() < 1e-6);

    // Account count / membership / capacity changes are not refills unless a common account rose past tol.
    let room = |cap: f64, left: f64, rows: &[(&str, f64)], at: f64| {
        let mut p = crate::pools::from_room(&json!({
            "name": "claude max pool", "family": "anthropic", "scope": "shared", "left_pct": left, "capacity_pct": cap,
            "reset_at": NOW + 80.0 * HOUR, "members": rows.iter().map(|r| r.0).collect::<Vec<_>>(),
        }), at).unwrap();
        p.room.insert("account_rows".into(), json!(rows.iter().map(|(l, v)| json!({"label": l, "left_pct": v})).collect::<Vec<_>>()));
        p
    };
    let p2 = room(200.0, 102.0, &[("c", 100.0), ("h", 2.0)], NOW);
    let p3 = room(300.0, 198.0, &[("c", 97.0), ("d", 100.0), ("h", 1.0)], NOW + 300.0);
    let p4 = room(400.0, 395.0, &[("c", 95.0), ("d", 100.0), ("e", 100.0), ("h", 100.0)], NOW + 600.0);
    let swap = room(200.0, 195.0, &[("c", 95.0), ("z", 100.0)], NOW + 300.0);
    let drift_a = room(116.3, 109.2, &[("a", 100.0), ("c", 97.0)], NOW);
    let drift_b = room(121.9, 113.3, &[("a", 100.0), ("c", 96.0)], NOW + 300.0);
    let has_wf = |p: &Pool, prev: &Pool, t0: f64, t1: f64| sense_with_prev(p, Some(&sense_state(prev, t0)), &s, t1);
    assert!(!has_wf(&p3, &p2, NOW, NOW + 300.0).iter().any(|(k, _)| k == "windfall"), "adding an account is no refill");
    assert!(has_wf(&p4, &p3, NOW + 300.0, NOW + 600.0).iter().any(|(k, w)| k == "windfall" && w.contains('h')), "common account refill still fires");
    assert!(!has_wf(&swap, &p2, NOW, NOW + 300.0).iter().any(|(k, _)| k == "windfall"), "swapping accounts is no refill");
    assert!(!has_wf(&drift_b, &drift_a, NOW, NOW + 300.0).iter().any(|(k, _)| k == "windfall"), "weight drift is no refill");
}

#[test]
fn adjusted_fold_walk_feeds_account_floor_without_synthesizing_reset_walk() {
    let mut doc = Map::new();
    doc.insert("capacity.promised_resets".into(), json!(["claude:weekly=1@2099-01-01T00:00:00Z"]));
    let s = Settings::from_doc(doc);
    let cx = Ctx { s: &s, rows: table(&s), now: NOW };
    let mut p = Pool {
        name: "anthropic".into(), family: "anthropic".into(), quota_known: true,
        remaining_pct: Some(150.0), capacity_pct: Some(200.0), burn_pct_h: Some(1.5),
        reset_h: Some(20.41), ..Default::default()
    };
    p.room.insert("fold".into(), json!({
        "at": NOW - 30.0,
        "room": {"pct": 150.0, "of_pct": 200.0, "credit_pct": 0.0},
        "accounts": [
            {"label": "acct-a", "key": "acct-a", "state": "fresh", "left_pct": 80.0, "used_pct": 20.0,
             "size": 1.0, "next_reset_at": NOW + 50.4 * HOUR, "credit_pct": 0.0},
            {"label": "acct-b", "key": "acct-b", "state": "walled", "left_pct": 0.0, "used_pct": 100.0,
             "size": 1.0, "next_reset_at": NOW + 20.41 * HOUR, "credit_pct": 0.0}
        ],
        "dry": {"pct_per_h": 1.5, "known": true, "through": NOW + 50.4 * HOUR, "break_even_pct_per_h": 3.0},
        "base": {"label": "acct-a", "key": "acct-a", "at": NOW - 150.0}
    }));
    let seen = cx.seen(&p, "claude", &Value::Null, &[&p]);
    assert!(seen.pool.room.get("reset_walk").is_none(), "fold-only pool must not gain a synthetic reset_walk");
    assert!(soonest_waste(&seen.pool).is_none(), "fold-only pool must not synthesize soonest_waste");
    assert!(seen.pool.room.get("adjusted_reset_walk").is_some(), "replayed walk stays available for account_need_floor");
    let floor = cx.account_need_floor(&seen.pool, 250.0, None).expect("account floor reads adjusted_reset_walk");
    assert!((floor.0 - 80.0 / 50.4).abs() < 1e-6, "unexpected floor: {floor:?}");
}
