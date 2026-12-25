
use super::*;

const NOW: f64 = 1_800_000_000.0;

fn seat(name: &str, cap: i64) -> Seat<'_> {
    Seat { name, family: Some("codex"), project: Some("p"), cap: Some(cap), running: Some(0), ..Default::default() }
}

fn codex(mode: &str, lanes: i64) -> BTreeMap<String, Mode> {
    let pool = crate::pools::from_room(&json!({"name": "codex pool", "family": "codex", "scope": "shared", "left_pct": 0}), NOW).unwrap();
    let mut modes = modes::modes(std::path::Path::new(""), &[pool], &[], Ok(&BTreeMap::new()), &BTreeMap::new(), &Settings::empty(), NOW);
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
    // Need 5, 4, 1 and 0 over 12 lanes: the 12 go to the three with work, and the idle seat's 1 is beside them.
    let seats = [need("a", Some(5)), need("b", Some(4)), need("c", Some(1)), need("d", Some(0))];
    assert_eq!(caps(&seats, &modes), [Some(5), Some(4), Some(3), Some(1)]);
    // A seat with no reading of its need keeps the even share.
    let seats = [need("a", Some(8)), need("b", Some(8)), need("c", None), need("d", Some(0))];
    assert_eq!(caps(&seats, &modes), [Some(4), Some(4), Some(4), Some(1)]);
    // What a seat runs now is never cut, however little it needs.
    let seats = [Seat { running: Some(6), ..need("a", Some(0)) }, need("b", Some(9))];
    assert_eq!(caps(&seats, &modes), [Some(6), Some(6)]);
    // One step under what it had: 8 lanes and a step of 2 (the default) leave 6, not the floor.
    let seats = [Seat { step_from: Some(8), ..need("a", Some(1)) }, need("b", Some(12))];
    assert_eq!(caps(&seats, &modes), [Some(6), Some(6)]);
    // An idle seat has no step to take: it holds nothing from the one with work.
    let seats = [Seat { step_from: Some(8), ..need("a", Some(0)) }, need("b", Some(12))];
    assert_eq!(caps(&seats, &modes), [Some(1), Some(12)]);
    // A seat with its own word keeps the even share, and is told what the split would give it.
    let seats = [Seat { word: true, ..need("a", Some(9)) }, need("b", Some(1))];
    let got = seat_caps(&seats, Ok(()), &modes, &Value::Null, &Settings::empty());
    assert_eq!((got["a"].cap, got["a"].would, got["b"].would), (Some(6), Some(9), None));
}

#[test]
fn the_places_left_over_go_to_the_fewest_first() {
    let need = |name, need, running| Seat { need: Some(need), running: Some(running), ..seat(name, 16) };
    let seats = [need("a", 20, 5), need("b", 20, 1), need("c", 1, 0)];
    assert_eq!(caps(&seats, &codex("MIDDLE", 10)), [Some(5), Some(4), Some(1)]);
    // A need under the level stops there and the rest flows on.
    let seats = [need("a", 20, 5), need("b", 3, 1), need("c", 20, 0)];
    assert_eq!(caps(&seats, &codex("MIDDLE", 12)), [Some(5), Some(3), Some(4)]);
}

#[test]
fn a_live_seat_with_unread_need_or_word_is_never_cut_below_running() {
    let need = |name, need| Seat { need, ..seat(name, 16) };
    let modes = codex("MIDDLE", 12);
    let check = |seats: &[Seat<'_>], idle: i64, label: &str| {
        let got = caps(seats, &modes);
        assert!(got[0] >= Some(6), "{label}: cut below running=6: {got:?}");
        let sum: i64 = got.iter().map(|c| c.unwrap_or(0)).sum();
        assert!(sum - idle <= 12, "{label}: family sum exceeded 12 lanes beside {idle} idle: {got:?} (sum={sum})");
    };
    // 4 live seats on 12 lanes: even share is 3, but `a` is already running 6 with unread need.
    check(&[Seat { running: Some(6), ..need("a", None) }, need("b", Some(9)), need("c", Some(0)), need("d", Some(0))], 2, "unread need");
    // Same when `a` has its own standing word (`cap = 10`) and is running 6 beside idle peers.
    check(&[Seat { word: true, running: Some(6), cap: Some(10), ..need("a", Some(6)) },
            need("b", Some(0)), need("c", Some(0)), need("d", Some(0))], 3, "standing word");
}

#[test]
fn step_cushion_and_even_shares_never_hold_the_family_sum_above_its_lanes() {
    let need = |name, need| Seat { need, ..seat(name, 16) };
    // Family lanes dropped from 30 to 6 across 3 idle seats that each previously had 10:
    // step_from=10 with step=2 must NOT hand out 8+8+8 = 24 lanes on a 6-lane budget.
    let dropped = codex("MIDDLE", 6);
    let seats = [Seat { step_from: Some(10), ..need("a", Some(1)) },
                 Seat { step_from: Some(10), ..need("b", Some(1)) },
                 Seat { step_from: Some(10), ..need("c", Some(1)) }];
    let got = caps(&seats, &dropped);
    let sum: i64 = got.iter().map(|c| c.unwrap_or(0)).sum();
    assert_eq!(sum, 6, "step cushions held sum={sum} > 6 lanes: {got:?}");

    // Constant 12 lanes: `b` previously held 12 alone; 3 fresh peers wake up with unread need (even=3 each).
    // `b`'s step cushion (10) plus peers' even shares (3*3=9) must NOT sum to 19 > 12.
    let steady = codex("MIDDLE", 12);
    let seats = [need("a", None), Seat { step_from: Some(12), ..need("b", Some(1)) }, need("c", None), need("d", None)];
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

// danger: stuck: seats with work are cut while lanes stand empty.
#[test]
fn an_idle_seat_keeps_no_place_from_a_working_one() {
    let need = |name, need, running| Seat { need, running: Some(running), ..seat(name, 16) };
    let modes = codex("MIDDLE", 18);
    let mut seats: Vec<Seat<'_>> = ["i1", "i2", "i3"].into_iter().map(|n| need(n, Some(0), 0)).collect();
    seats.extend(["w1", "w2", "w3", "w4", "w5", "w6", "w7", "w8"].into_iter().map(|n| need(n, Some(9), 0)));
    let got = caps(&seats, &modes);
    assert_eq!(got[..3], [Some(1); 3], "an idle seat may still start one: {got:?}");
    assert_eq!(got[3..].iter().flatten().sum::<i64>(), 18, "the whole count belongs to the seats with work: {got:?}");
    // One wakes: what it runs is counted from the next pass, so the sum is back inside the count and the two still idle.
    seats[0].running = Some(1);
    let got = caps(&seats, &modes);
    assert_eq!((got[0], got[1], got[2]), (Some(1), Some(1), Some(1)), "{got:?}");
    assert_eq!(got.iter().flatten().sum::<i64>(), 18 + 2, "a woken seat is inside the count: {got:?}");
    // An unread need is not an idle one: it takes its share out of the count.
    seats[1].need = None;
    let got = caps(&seats, &modes);
    assert_eq!(got.iter().flatten().sum::<i64>(), 18 + 1, "an unread seat is counted: {got:?}");
}

#[test]
fn planner_would_give_treats_idle_standing_word_seats_beside_the_count() {
    let modes = codex("MIDDLE", 12);
    let seats = [
        Seat { word: true, role: Some("lead"), need: Some(0), running: Some(0), ..seat("a", 8) },
        Seat { word: true, need: Some(12), running: Some(0), ..seat("b", 8) },
    ];
    let got = seat_caps(&seats, Ok(()), &modes, &Value::Null, &Settings::empty());
    let plain = [
        Seat { word: false, cap: None, ..seats[0].clone() },
        Seat { word: false, cap: None, ..seats[1].clone() },
    ];
    let dropped = seat_caps(&plain, Ok(()), &modes, &Value::Null, &Settings::empty());
    assert_eq!(got["a"].would, dropped["a"].cap, "idle standing-word lead would={:?}, dropped={:?}", got["a"].would, dropped["a"].cap);
    assert_eq!(got["b"].would, dropped["b"].cap, "peer standing-word would={:?}, dropped={:?}", got["b"].would, dropped["b"].cap);
    assert_eq!((got["a"].would, got["b"].would), (Some(1), Some(12)));
    // An unread-need standing-word peer also gets the whole family count when the only other seat is idle.
    let unread = [
        Seat { word: true, need: Some(0), running: Some(0), ..seat("a", 16) },
        Seat { word: true, need: None, running: Some(0), ..seat("b", 16) },
    ];
    let got = seat_caps(&unread, Ok(()), &modes, &Value::Null, &Settings::empty());
    assert_eq!((got["a"].would, got["b"].would), (Some(1), Some(12)), "unread peer would={:?}", got["b"].would);
}


