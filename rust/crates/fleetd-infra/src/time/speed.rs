//! The node's core speed as fab declares it.

/// The job env variable fab writes the node's declared core speed to.
const CORE_SPEED_ENV: &str = "FAB_CORE_SPEED";

/// A declared core speed as fab writes it ("0.28", "1"): a positive finite number, else 1.0 (off fab, unset, malformed).
pub fn core_speed(raw: Option<&str>) -> f64 {
    raw.and_then(|t| t.trim().parse::<f64>().ok()).filter(|s| s.is_finite() && *s > 0.0).unwrap_or(1.0)
}

/// This process's node core speed, from `FAB_CORE_SPEED` (1.0 off fab).
pub fn node_core_speed() -> f64 {
    core_speed(std::env::var(CORE_SPEED_ENV).ok().as_deref())
}
