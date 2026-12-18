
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
