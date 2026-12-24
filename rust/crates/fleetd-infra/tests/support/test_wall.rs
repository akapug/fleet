//! A wall budget read at core speed 1.0, on the node a test runs on (fleetd_infra::time, test-support): budget / speed,
//! never tighter than as written (a faster node keeps it), at most `MAX_WALL_SCALE` times. The speed is fab's
//! `FAB_CORE_SPEED` (`node_core_speed`). One rule for every test helper that had a copy (fleetd-fab tests/common,
//! fleetd-hooks d6_stop_claim_budget, fleetd-seats prior_hotfix_fold_carry_cv) and for scripts/cargo-test-par's binary wall.

use std::time::Duration;

const CORE_SPEED_ENV: &str = "FAB_CORE_SPEED";

/// A declared core speed as fab writes it ("0.28", "1"): a positive finite number, else 1.0 (off fab, unset, malformed).
pub fn core_speed(raw: Option<&str>) -> f64 {
    raw.and_then(|t| t.trim().parse::<f64>().ok()).filter(|s| s.is_finite() && *s > 0.0).unwrap_or(1.0)
}

/// This process's node core speed, from `FAB_CORE_SPEED` (1.0 off fab).
pub fn node_core_speed() -> f64 {
    core_speed(std::env::var(CORE_SPEED_ENV).ok().as_deref())
}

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
    wall_scale(node_core_speed())
}
