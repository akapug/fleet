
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
