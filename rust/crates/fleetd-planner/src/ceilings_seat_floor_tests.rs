
use super::*;

const NOW: f64 = 1_800_000_000.0;

fn seat(name: &str, cap: i64) -> Seat<'_> {
    Seat { name, family: Some("codex"), project: Some("p"), cap: Some(cap), running: Some(0), ..Default::default() }
}

fn codex(mode: &str, lanes: i64) -> BTreeMap<String, Mode> {
    let pool = crate::pools::from_room(&json!({"name": "codex pool", "family": "codex", "scope": "shared", "left_pct": 0}), NOW).unwrap();
    let mut modes = modes::modes(&[pool], &[], Ok(&BTreeMap::new()), &BTreeMap::new(), &Settings::empty(), NOW);
    let row = modes.get_mut("codex").unwrap();
    row.mode = mode.into();
    row.window_lanes = Some(lanes);
    row.basis = "measured over 2 running".into();
    modes
}

fn caps(seats: &[Seat<'_>], modes: &BTreeMap<String, Mode>) -> Vec<Option<i64>> {
    let got = seat_caps(seats, Ok(()), modes, &Value::Null, &Settings::empty());
    seats.iter().map(|x| got[x.name].cap).collect()
}

#[test]
fn two_family_lanes_over_four_live_seats_leave_none_of_them_at_zero() {
    let seats = [seat("seat-a", 2), seat("seat-b", 2), seat("seat-c", 2), seat("seat-d", 2)];
    assert_eq!(caps(&seats, &codex("MIDDLE", 2)), vec![Some(1); 4], "a live seat's constant lane went to the burst split");
    // The burst above the floor still splits by the water-fill: six lanes over four seats is 2, 2, 1, 1.
    assert_eq!(caps(&seats, &codex("MIDDLE", 6)), vec![Some(2), Some(2), Some(1), Some(1)]);
}

/// The split follows the need each seat reads.
#[test]
fn the_split_follows_the_work() {
    let need = |name, need| Seat { need, ..seat(name, 16) };
    let modes = codex("MIDDLE", 12);
    // Need 5, 4, 1 and 0 over 12 lanes: all 12 are given, nobody is under its floor of 1, the idle seat keeps only that.
    let seats = [need("a", Some(5)), need("b", Some(4)), need("c", Some(1)), need("d", Some(0))];
    assert_eq!(caps(&seats, &modes), [Some(6), Some(4), Some(1), Some(1)]);
    // A seat with no reading of its need keeps the even share.
    let seats = [need("a", Some(8)), need("b", Some(8)), need("c", None), need("d", Some(0))];
    assert_eq!(caps(&seats, &modes), [Some(4), Some(4), Some(3), Some(1)]);
    // What a seat runs now is never cut, however little it needs.
    let seats = [Seat { running: Some(6), ..need("a", Some(0)) }, need("b", Some(9))];
    assert_eq!(caps(&seats, &modes), [Some(6), Some(6)]);
    // One step under what it had: 8 lanes and a step of 2 (the default) leave 6, not the floor.
    let seats = [Seat { step_from: Some(8), ..need("a", Some(0)) }, need("b", Some(12))];
    assert_eq!(caps(&seats, &modes), [Some(6), Some(6)]);
    // A seat with its own word keeps the even share, and is told what the split would give it.
    let seats = [Seat { word: true, ..need("a", Some(9)) }, need("b", Some(1))];
    let got = seat_caps(&seats, Ok(()), &modes, &Value::Null, &Settings::empty());
    assert_eq!((got["a"].cap, got["a"].would, got["b"].would), (Some(6), Some(10), None));
}

#[test]
fn a_live_seat_with_unread_need_or_word_is_never_cut_below_running() {
    let need = |name, need| Seat { need, ..seat(name, 16) };
    let modes = codex("MIDDLE", 12);
    let check = |seats: &[Seat<'_>], label: &str| {
        let got = caps(seats, &modes);
        assert!(got[0] >= Some(6), "{label}: cut below running=6: {got:?}");
        let sum: i64 = got.iter().map(|c| c.unwrap_or(0)).sum();
        assert!(sum <= 12, "{label}: family sum exceeded 12 lanes: {got:?} (sum={sum})");
    };
    // 4 live seats on 12 lanes: even share is 3, but `a` is already running 6 with unread need.
    check(&[Seat { running: Some(6), ..need("a", None) }, need("b", Some(9)), need("c", Some(0)), need("d", Some(0))], "unread need");
    // Same when `a` has its own standing word (`cap = 10`) and is running 6 beside idle peers.
    check(&[Seat { word: true, running: Some(6), cap: Some(10), ..need("a", Some(6)) },
            need("b", Some(0)), need("c", Some(0)), need("d", Some(0))], "standing word");
}

#[test]
fn step_cushion_and_even_shares_never_hold_the_family_sum_above_its_lanes() {
    let need = |name, need| Seat { need, ..seat(name, 16) };
    // Family lanes dropped from 30 to 6 across 3 idle seats that each previously had 10:
    // step_from=10 with step=2 must NOT hand out 8+8+8 = 24 lanes on a 6-lane budget.
    let dropped = codex("MIDDLE", 6);
    let seats = [Seat { step_from: Some(10), ..need("a", Some(0)) },
                 Seat { step_from: Some(10), ..need("b", Some(0)) },
                 Seat { step_from: Some(10), ..need("c", Some(0)) }];
    let got = caps(&seats, &dropped);
    let sum: i64 = got.iter().map(|c| c.unwrap_or(0)).sum();
    assert_eq!(sum, 6, "step cushions held sum={sum} > 6 lanes: {got:?}");

    // Constant 12 lanes: `b` previously held 12 alone; 3 fresh peers wake up with unread need (even=3 each).
    // `b`'s step cushion (10) plus peers' even shares (3*3=9) must NOT sum to 19 > 12.
    let steady = codex("MIDDLE", 12);
    let seats = [need("a", None), Seat { step_from: Some(12), ..need("b", Some(0)) }, need("c", None), need("d", None)];
    let got = caps(&seats, &steady);
    let sum: i64 = got.iter().map(|c| c.unwrap_or(0)).sum();
    assert_eq!(sum, 12, "step cushion + even shares held sum={sum} > 12 lanes: {got:?}");

    // Constant 12 lanes: follower `b` is running 10 (fits in 12); non-follower `a` (need=None, running=0)
    // must take only what remains (2), not its full even share (6) on top of 10 (= 16 > 12).
    let seats = [need("a", None), Seat { running: Some(10), ..need("b", Some(10)) }];
    let got = caps(&seats, &steady);
    assert_eq!(got, [Some(2), Some(10)], "non-follower even share pushed sum above 12 lanes: {got:?}");
}

#[test]
fn an_asleep_or_parked_seat_takes_no_share_of_the_window() {
    let asleep = Seat { running: None, ..seat("seat-c", 4) };
    let parked = Seat { parked: true, ..seat("seat-d", 4) };
    let seats = [seat("seat-a", 4), seat("seat-b", 4), asleep, parked];
    let modes = codex("MIDDLE", 6);
    assert_eq!(caps(&seats, &modes), vec![Some(3), Some(3), Some(0), Some(0)], "the sleeping seats absorbed the working seats' lanes");
    let got = seat_caps(&seats, Ok(()), &modes, &Value::Null, &Settings::empty());
    for x in &seats {
        let source = got[x.name].source.as_deref().unwrap_or_default();
        assert!(source.starts_with("mode codex MIDDLE: 6 lanes for 2 live seats (of 4); each working seat keeps 1"), "{source}");
    }
}
