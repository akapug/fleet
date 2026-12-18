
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
