
use super::*;
use crate::publisher::{claude, Cfg};

const FIXTURE: &str = include_str!("../tests/fixtures/claude_max_pool_1222.json");
const LAPSE: f64 = 1_798_142_400.0;
const KEYS: [&str; 3] = ["m-51d8e7f629cf4c66", "m-74ec654a9eb75c77", "m-e832526aa8baf0b9"];

fn settings(pairs: &[(&str, Value)]) -> Settings {
    Settings::from_doc(pairs.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect())
}

/// The fixture pool as the publisher leaves it: one held weekly reset per member lapsing at LAPSE (kernel limit_resets
/// keeps a member walled by its week), the pool's pace at 1%/h, then the switch's carried answer for acct-3 (cto:
/// "last proven unswitchable") projected and its unreachable resets dropped (`claude::unreachable_resets`).
fn published(project: bool) -> (Value, f64) {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let now = fixture["ts"].as_f64().unwrap();
    let mut p = fixture["pool"].clone();
    p["actual_pct_per_h"] = json!(1.0);
    p["fold"]["dry"]["pct_per_h"] = json!(1.0);
    p["limit_resets"] = json!({"basis": "owner", "count": 3, "fable_count": 0, "accounts": KEYS.iter()
        .map(|k| json!({"basis": "owner", "count": 1, "key": k, "kind": "weekly", "valid_until": LAPSE})).collect::<Vec<_>>()});
    if project {
        let cfg = Cfg::of(&settings(&[("evenpace.assume_stale", json!(true))]));
        let facts = claude::ClaudeFacts {
            reading: json!({}), points: BTreeMap::new(), horizon: Value::Null, orca: BTreeMap::new(), observed: vec![],
            evidence: json!({}), policies: Ok(()),
            proven: json!({KEYS[2]: {"switchable": false, "why": "its host copy has no live refresh chain", "at": now - 5400.0, "until": null}}),
        };
        p["failover_basis"] = Value::Null;
        p.as_object_mut().unwrap().remove("failover_projection");
        let projection = claude::projected_failover(&cfg, &p, &facts, now).expect("a projection of the shared pool");
        claude::projected_switch_why(&mut p, &projection);
        claude::unreachable_resets(&mut p, &projection);
        p["failover_projection"] = projection;
    }
    (p, now)
}

fn mode_of(p: Value, now: f64) -> Mode {
    let dir = std::env::temp_dir().join(format!("modes-lapse-join-{}-{}", std::process::id(), now as i64));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("even-pace.json");
    std::fs::write(&path, serde_json::to_vec(&json!({"ts": now, "fresh_until": now + 3600.0, "pools": [p]})).unwrap()).unwrap();
    let pools = crate::pools::read_pools(&path, now, 1 << 24, 600.0, None).expect("the record reads");
    let _ = std::fs::remove_dir_all(&dir);
    let seats = [Spender { name: "seat-claude", family: Some("claude"), project: Some("proj"), running: Some(1), refused: None }];
    modes(std::path::Path::new(""), &pools, &seats, Ok(&BTreeMap::new()), &BTreeMap::new(), &Settings::empty(), now).remove("claude").expect("a claude mode")
}

/// qwen's defect: acct-3 reads weekly_all 100% (so kernel limit_resets keeps its reset) AND the switch proves it
/// unswitchable; its reset is room no seat can spend. Projected, it leaves the room: two resets counted, not three.
#[test]
fn a_reset_held_by_an_unswitchable_member_is_no_room() {
    let (unprojected, now) = published(false);
    let all = mode_of(unprojected, now);
    assert_eq!(all.promised_pct, 300.0, "the control: every held reset counts before the switch's answer: {all:?}");
    let (p, now) = published(true);
    assert_eq!(p["limit_resets"]["count"], 2, "{}", p["limit_resets"]);
    assert_eq!(p["limit_resets"]["unreachable"][0]["key"], KEYS[2], "{}", p["limit_resets"]);
    let got = mode_of(p, now);
    assert_eq!(got.promised_pct, 200.0, "acct-3's reset is no room: {got:?}");
    assert!(got.promised_notes.iter().all(|n| !n.contains(KEYS[2])), "{:?}", got.promised_notes);
    assert_eq!(got.mode, "EXPIRING", "the two reachable resets still lapse at 1%/h: {got:?}");
    assert!(got.why.contains("2 held weekly resets"), "{}", got.why);
}

/// A pool as the conditions read it: room `left` (its held resets in it), the held resets, break-even and burn.
fn pool(family: &str, left: f64, held: &[f64], now: f64) -> Pool {
    let mut p = Pool { name: "pool".into(), family: family.into(), quota_known: true, remaining_pct: Some(left),
                       burn_pct_h: Some(0.1), ..Default::default() };
    p.forecast = crate::pools::Forecast { break_even: Some(0.2), through: Some(now + 168.0 * 3600.0), known: true, ..Default::default() };
    p.held_expiring = held.iter().enumerate().map(|(i, pts)| (*pts, LAPSE, format!("m-{i}"))).collect();
    p
}

/// The lapse floor keeps the hard reserve: it never plans the pool under it by the lapse (qwen: the raw need bypassed
/// the cap at :2391-2395). 70 base + a 50-point held reset needs 70 before the lapse; a 60 hard reserve (+5 margin)
/// leaves 55 spendable.
#[test]
fn the_lapse_pace_keeps_the_hard_reserve() {
    let now = LAPSE - 50.0 * 3600.0;
    let s = settings(&[("capacity.hard_reserve", json!(["claude=60"]))]);
    let cx = Ctx { s: &s, rows: table(&s), now };
    let (pace, why) = cx.allowed(&pool("claude", 120.0, &[50.0], now), "EXPIRING", None);
    let want = (120.0 - 65.0) / 50.0;
    assert!((pace.expect("a pace") - want).abs() < 1e-9, "{pace:?} vs {want}: {why}");
    // The control: with no hard reserve the floor is the whole need.
    let free = Settings::empty();
    let cx = Ctx { s: &free, rows: table(&free), now };
    let (pace, _) = cx.allowed(&pool("claude", 120.0, &[50.0], now), "EXPIRING", None);
    assert!((pace.expect("a pace") - 70.0 / 50.0).abs() < 1e-9, "{pace:?}");
}

/// The lapse floor holds on a family with a landing margin whatever the row's share: a user's lapse row at share 1
/// used to return through the landing branch with the walk's rate (qwen: an undocumented coupling on share=1.5).
#[test]
fn the_lapse_pace_holds_under_a_landing_margin() {
    let now = LAPSE - 50.0 * 3600.0;
    let s = settings(&[("capacity.mode_table", json!(["expiring:when=resets_expire_unspent>=10:share=1:says=spend them",
                                                      "middle:when=always:says=spend to the reserve by the reset"]))]);
    assert!(land_margin("codex", &s).is_some(), "codex names a landing margin by default");
    let cx = Ctx { s: &s, rows: table(&s), now };
    let (pace, why) = cx.allowed(&pool("codex", 180.0, &[100.0], now), "EXPIRING", None);
    assert!((pace.expect("a pace") - 80.0 / 50.0).abs() < 1e-9, "{pace:?}: {why}");
}
