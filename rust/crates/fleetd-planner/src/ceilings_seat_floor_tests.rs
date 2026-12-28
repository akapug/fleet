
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
    let seats = [need("a", Some(5)), need("b", Some(4)), Seat { running: Some(1), ..need("c", Some(1)) }, need("d", Some(0))];
    assert_eq!(caps(&seats, &modes), [Some(5), Some(4), Some(3), Some(1)]);
    // A seat with no reading of its need keeps the even share.
    let seats = [need("a", Some(8)), need("b", Some(8)), need("c", None), need("d", Some(0))];
    assert_eq!(caps(&seats, &modes), [Some(4), Some(4), Some(4), Some(1)]);
    // danger: money: a cut stops refill immediately, but the same paid place cannot be spent again until released.
    for (running, next) in [(6, 6), (5, 7), (3, 9)] {
        let seats = [Seat { running: Some(running), ..need("a", Some(1)) }, need("b", Some(9))];
        let got = caps(&seats, &modes);
        assert_eq!(got, [Some(3), Some(next)], "A still runs {running}");
        assert_eq!(free_of(got[0], Some(running), None, 1.0), Some(0));
    }
    // One step under what it had: 8 lanes and a step of 2 (the default) leave 6, not the floor.
    let seats = [Seat { step_from: Some(8), running: Some(1), ..need("a", Some(1)) }, need("b", Some(12))];
    assert_eq!(caps(&seats, &modes), [Some(6), Some(6)]);
    // An idle seat has no step to take: it holds nothing from the one with work.
    let seats = [Seat { step_from: Some(8), ..need("a", Some(0)) }, need("b", Some(12))];
    assert_eq!(caps(&seats, &modes), [Some(1), Some(12)]);
    // A seat's own word is the most it gets, and it is told what the split would give it without.
    let seats = [Seat { word: true, cap: Some(4), ..need("a", Some(9)) }, Seat { running: Some(1), ..need("b", Some(1)) }];
    let got = seat_caps(&seats, Ok(()), &modes, &Value::Null, &Settings::empty());
    assert_eq!((got["a"].cap, got["a"].would, got["b"].cap, got["b"].would), (Some(4), Some(9), Some(8), None));
    // With nothing to do it holds none back.
    let seats = [Seat { word: true, ..need("a", Some(0)) }, need("b", Some(12))];
    assert_eq!(caps(&seats, &modes), [Some(1), Some(12)]);
    // What it runs under its word is counted, for the door lets it run them.
    let seats = [Seat { word: true, running: Some(7), ..need("a", Some(7)) }, need("b", Some(12))];
    assert_eq!(caps(&seats, &modes), [Some(7), Some(5)]);
}

// danger: reached-people: an agent with work waiting is held to one place while others keep more than their share.
#[test]
fn places_go_to_the_work_that_waits_not_to_who_runs_already() {
    let read = [("a", 2, 0, 2), ("b", 0, 1, 0), ("c", 1, 0, 1), ("d", 3, 7, 1), ("e", 1, 0, 0), ("f", 0, 3, 0), ("g", 0, 0, 0),
                ("h", 4, 13, 2), ("i", 0, 0, 0), ("j", 4, 4, 2), ("k", 7, 0, 6), ("l", 0, 3, 0), ("m", 4, 6, 3), ("n", 3, 10, 1)];
    let seats = read.map(|(name, ran, start, running)| Seat { need: Some(ran + start), running: Some(running), ..seat(name, 48) });
    let modes = codex("BURN", 19);
    let draining = caps(&seats, &modes);
    // The running helpers and constant lanes already fill the pool. No burst may start yet.
    for (x, n) in seats.iter().zip(&draining) {
        assert!(*n <= Some(x.running.unwrap().max(1)), "{}: {draining:?}", x.name);
    }
    // Once the surplus helpers finish, the original split must be available in full.
    let mut seats = seats;
    for (x, n) in seats.iter_mut().zip(draining) { x.running = x.running.min(n); }
    let got = caps(&seats, &modes);
    // An agent that runs none and needs no more than its one is lent it, beside the count.
    let lent = |x: &Seat<'_>| x.running == Some(0) && x.need <= Some(1);
    let working: i64 = seats.iter().zip(&got).filter(|(x, _)| !lent(x)).filter_map(|(_, n)| *n).sum();
    assert_eq!(working, 19, "{got:?}");
    for (x, n) in seats.iter().zip(&got) {
        assert!(*n >= Some(if x.need >= Some(7) { 2 } else { 1 }), "{} of need {:?}: {got:?}", x.name, x.need);
    }
}

#[test]
fn the_places_left_over_go_to_the_fewest_first() {
    let need = |name, need, running| Seat { need: Some(need), running: Some(running), ..seat(name, 16) };
    let seats = [need("a", 20, 5), need("b", 20, 1), need("c", 1, 1)];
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
    let need = |name, need| Seat { need, running: Some(i64::from(need == Some(1))), ..seat(name, 16) };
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

    // Constant 12 lanes: `b` runs 10 under its own word; `a` of unread need must take only what remains (2), not its full
    // even share (6) on top of 10 (= 16 > 12).
    let seats = [need("a", None), Seat { word: true, running: Some(10), ..need("b", Some(10)) }];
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

// danger: reached-people: an agent with work waiting is held to one place while places stand empty.
#[test]
fn a_seat_that_runs_none_and_needs_no_more_than_its_floor_lends_its_place() {
    let need = |name, need, running| Seat { need: Some(need), running: Some(running), ..seat(name, 16) };
    let modes = codex("BURN", 16);
    let mut seats: Vec<Seat<'_>> = ["q1", "q2", "q3", "q4", "q5", "q6"].into_iter().map(|n| need(n, 1, 0)).collect();
    seats.extend(["w1", "w2", "w3", "w4"].into_iter().map(|n| need(n, 8, 0)));
    let got = caps(&seats, &modes);
    assert_eq!(got[..6], [Some(1); 6], "a quiet seat may still start one: {got:?}");
    assert_eq!(got[6..], [Some(4); 4], "the whole count belongs to the seats with work: {got:?}");
    // Once each runs its one it is counted again.
    for x in &mut seats[..6] {
        x.running = Some(1);
    }
    let got = caps(&seats, &modes);
    assert_eq!(got.iter().flatten().sum::<i64>(), 16, "a seat that runs its one is inside the count: {got:?}");
    // A seat's own word is not lent: it keeps what it kept before.
    let seats = [Seat { word: true, cap: Some(4), ..need("a", 1, 0) }, need("b", 12, 0)];
    assert_eq!(caps(&seats, &codex("MIDDLE", 12)), [Some(1), Some(11)]);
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


