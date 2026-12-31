use super::*;

    #[test]
    fn a_wall_of_the_last_hour_takes_a_lane_and_an_hour_without_one_gives_one_back() {
        let now = 1798165121.0;
        let walls = |ats: &[f64]| FreeShare { worked_min: 0, win_s: HOUR, walls: vec![], walls_at: ats.to_vec() };
        // The count fell by one and has not risen back.
        assert_eq!(free_lanes_step(&walls(&[now - HOUR]), 7, now), Some(6));
        // Half an hour ago: still one back, and not two.
        assert_eq!(free_lanes_step(&walls(&[now - 0.5 * HOUR]), 7, now), Some(6));
        // Two hours ago: the wall left the window, so the lane came back.
        assert_eq!(free_lanes_step(&walls(&[now - 2.0 * HOUR]), 7, now), Some(7));
        // Two walls of the last hour: two back. At the floor nothing is left to take.
        let two = walls(&[now - 0.5 * HOUR, now - 20.0 * 60.0]);
        assert_eq!(free_lanes_step(&two, 7, now), Some(5));
        assert_eq!(free_lanes_step(&two, 1, now), Some(0));
        // A clean hour: no walls, the count climbs one lane and no more, never past the plan constant.
        let clean = FreeShare { worked_min: 60, win_s: HOUR, walls: vec![], walls_at: vec![] };
        assert_eq!(free_lanes_step(&clean, 7, now), Some(7));
        assert_eq!(free_lanes_step(&clean, 8, now), Some(8));
    }
