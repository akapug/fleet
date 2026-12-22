//! A wall budget read at core speed 1.0, on the node a test runs on (fleetd_infra::time, test-support): budget / speed,
//! never tighter than as written (a faster node keeps it), at most `MAX_WALL_SCALE` times. The speed is fab's
//! `FAB_CORE_SPEED` (`super::node_core_speed`). One rule for every test helper that had a copy (fleetd-fab tests/common,
//! fleetd-hooks d6_stop_claim_budget, fleetd-seats prior_hotfix_fold_carry_cv) and for scripts/cargo-test-par's binary wall.

use std::time::Duration;

/// The most a wall budget grows on a slow node: 20 times (a 0.05 node).
pub const MAX_WALL_SCALE: f64 = 20.0;

/// What a wall budget read at core speed 1.0 multiplies by on a node of `speed`: 1 / speed, never under 1, at most
/// MAX_WALL_SCALE.
pub fn wall_scale(speed: f64) -> f64 {
    if !(speed.is_finite() && speed > 0.0) { return 1.0; }
    (1.0 / speed).clamp(1.0, MAX_WALL_SCALE)
}

/// `budget`, read at core speed 1.0, on a node of `speed`.
pub fn scaled_wall(budget: Duration, speed: f64) -> Duration {
    super::safe_duration_secs(budget.as_secs_f64() * wall_scale(speed))
}

/// This process's wall scale (`wall_scale` of `node_core_speed`).
pub fn node_wall_scale() -> f64 {
    wall_scale(super::node_core_speed())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::core_speed;

    /// A wall budget checked on a 0.33 node judges by budget / 0.33: a run that takes that long passes, one a second past
    /// it fails, and the budget read at 1.0 alone would have cut both.
    #[test]
    fn a_wall_budget_read_at_one_judges_a_slow_node_by_its_core_speed() {
        let budget_s = 60.0;
        let wall_s = scaled_wall(Duration::from_secs(60), core_speed(Some("0.33"))).as_secs_f64();
        let run_s = budget_s / 0.33;
        assert!(run_s <= wall_s + 1e-9, "a run of budget / 0.33 passes: {run_s} within {wall_s}");
        assert!(run_s + 1.0 > wall_s, "one a second past it fails: {wall_s}");
        assert!(budget_s < run_s, "the budget read at 1.0 alone would cut it");
    }

    #[test]
    fn a_budget_never_tightens_and_grows_at_most_twenty_times() {
        for raw in [None, Some(""), Some("x"), Some("0"), Some("-0.5"), Some("inf"), Some("NaN"), Some("1"), Some("1.7")] {
            assert_eq!(wall_scale(core_speed(raw)), 1.0, "{raw:?} keeps the budget as written");
        }
        assert_eq!(core_speed(Some(" 0.28\n")), 0.28);
        assert_eq!(wall_scale(0.001), MAX_WALL_SCALE);
        assert_eq!(wall_scale(0.5), 2.0);
    }
}
