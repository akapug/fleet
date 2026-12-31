
use super::*;
use crate::publisher::kernel::{drain_order, forecast};

const NOW: f64 = 1_797_887_297.0;
const HOUR: f64 = 3600.0;

/// Sizes are each login's share of the pool.
fn rows() -> (Vec<crate::publisher::kernel::Row>, BTreeMap<String, f64>) {
    let row = |k: &str, used: f64, reset_h: f64| (json!({"key": k, "label": k.to_uppercase()}),
                                                  json!({"kind": "7d", "used_pct": used, "reset_at": NOW + reset_h * HOUR}));
    let rows = vec![row("a", 52.0, 120.0), row("b", 0.0, 168.0), row("c", 0.0, 24.0)];
    (rows, BTreeMap::from([("a".to_owned(), 1.0), ("b".to_owned(), 0.05), ("c".to_owned(), 0.05)]))
}

/// The walk at `rate`: (when it runs dry, each account's room in pool points at its own reset).
fn walk(rate: f64) -> (Option<f64>, BTreeMap<String, f64>) {
    let (rows, sizes) = rows();
    let w = forecast(&rows, &sizes, Some(rate), NOW, 168.0, 0.0, 0.0, None, None, &[], &[]);
    let strand = w["accounts"].as_array().unwrap().iter()
        .map(|a| (a["label"].as_str().unwrap().to_owned(), a["strand_pct"].as_f64().unwrap_or(0.0) * a["size"].as_f64().unwrap()))
        .collect();
    (w["dry_at"].as_f64(), strand)
}

/// The codex pool as the modes read it: its room and the walk's break-even and horizon.
fn pool() -> Pool {
    let (rows, sizes) = rows();
    let w = forecast(&rows, &sizes, Some(0.5), NOW, 168.0, 0.0, 0.0, None, None, &[], &[]);
    let mut p = Pool { name: "codex pool".into(), family: "codex".into(), quota_known: true, remaining_pct: Some(48.0 + 5.0 + 5.0),
                       reset_h: Some(24.0), ..Default::default() };
    p.forecast = crate::pools::Forecast { break_even: w["break_even_pct_per_h"].as_f64(), through: w["through"].as_f64(), known: true,
                                          ..Default::default() };
    p
}

fn allowed(s: &Settings, mode: &str) -> f64 {
    let cx = Ctx { s, rows: table(s), now: NOW };
    cx.allowed(&pool(), mode, None).0.expect("a pace")
}

#[test]
fn a_paced_mode_lands_the_pool_within_its_margin_of_zero_at_every_reset() {
    let s = Settings::empty();
    let margin = land_margin("codex", &s).expect("codex names a landing margin");
    for mode in ["SIP", "MIDDLE"] {
        let rate = allowed(&s, mode);
        let (dry, strand) = walk(rate);
        assert_eq!(dry, None, "{mode} at {rate:.3}%/h runs the pool dry before its last reset");
        for (who, left) in &strand {
            assert!(*left <= margin + 1e-6, "{mode} at {rate:.3}%/h strands {left:.1} points of the pool on {who} at its reset \
                    (margin {margin}): {strand:?}");
        }
    }
    // The control: past the break-even the walk runs dry before the last reset.
    let even = pool().forecast.break_even.unwrap();
    assert!(walk(even * 1.1).0.is_some(), "a rate past break-even must run dry");
}

#[test]
fn a_family_with_no_landing_margin_keeps_the_tables_share_and_reserve() {
    let s = Settings::empty();
    let mut p = pool();
    p.family = "claude".into();
    let even = p.forecast.break_even.unwrap();
    let horizon = (p.forecast.through.unwrap() - NOW) / HOUR;
    let cx = Ctx { s: &s, rows: table(&s), now: NOW };
    let sip = cx.allowed(&p, "SIP", None).0.expect("a pace");
    let middle = cx.allowed(&p, "MIDDLE", None).0.expect("a pace");
    assert!((sip - 0.8 * (even - 25.0 / horizon)).abs() < 1e-9);
    assert!((middle - (even - 25.0 / horizon)).abs() < 1e-9);
    // The falsifier: at that SIP rate the base login A strands far past the margin at its own reset.
    let (_, strand) = walk(sip);
    assert!(strand["A"] > 10.0, "the table's SIP rate was expected to strand A's room at its reset: {strand:?}");
}

#[test]
fn the_walk_draws_the_soonest_reset_with_room_first() {
    let (rows, sizes) = rows();
    let order: Vec<String> = drain_order(&crate::publisher::Cfg::of(&Settings::empty()), &rows, &sizes).iter()
        .map(|(m, _)| m["label"].as_str().unwrap().to_owned()).collect();
    assert_eq!(order, ["C", "A", "B"], "C's allowance resets first, then the base login A, then B");
    // At the landing rate C's whole allowance is spent before its reset, and A's before its own.
    let (_, strand) = walk(allowed(&Settings::empty(), "MIDDLE"));
    assert!(strand["C"] < 1e-6 && strand["A"] < 1e-6, "{strand:?}");
}
