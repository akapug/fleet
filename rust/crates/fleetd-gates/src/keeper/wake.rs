//! Keeper attribution wake outside the record lock (gen3 `d5058f28f55b`, `land/keeper.py` `verdict` + `main`).
//!
//! When a managed scheduled `fab-ci-trunk` verdict pass publishes a durable red (`judged.new` non-empty,
//! not superseded by a newer publication), it requests `fab-ci-trunk-attribution.service` to start once
//! AFTER the record lock is released. Green, an already-published red, or a manual/non-home run requests
//! no start; the timer remains the fallback if the start request is refused.

use fleetd_infra::child::capped;
use serde_json::{Map, Value};
use std::process::Command;
use std::time::Duration;

/// Systemd unit requested when a durable red verdict owes attribution.
pub const ATTRIBUTION_SERVICE: &str = "fab-ci-trunk-attribution.service";
/// Scheduled unit identity that enables managed attribution wakes (`FLEETD_SCHEDULED`).
pub const SCHEDULED_TRUNK_UNIT: &str = "fab-ci-trunk";

/// Decision inputs for whether a completed verdict pass should wake attribution.
#[derive(Clone, Debug)]
pub struct WakeContext<'a> {
    pub home_repo: bool,
    pub explicit_state_dir: bool,
    pub scheduled_unit: Option<&'a str>,
    pub published_current: bool,
    pub lock_held: bool,
}

/// Whether this verdict publication owes an immediate attribution service start.
pub fn should_wake_attribution(ctx: &WakeContext<'_>, state: &Map<String, Value>) -> bool {
    if ctx.lock_held || !ctx.published_current || !ctx.home_repo || ctx.explicit_state_dir {
        return false;
    }
    if ctx.scheduled_unit != Some(SCHEDULED_TRUNK_UNIT) {
        return false;
    }
    state
        .get("judged")
        .and_then(Value::as_object)
        .and_then(|j| j.get("new"))
        .and_then(Value::as_array)
        .is_some_and(|new_reds| !new_reds.is_empty())
}

/// Send one bounded start request (`systemctl --user start --no-block <unit>`).
/// Returns `None` on success or `Some(reason)` if refused/failed (timer stays fallback).
pub fn request_start_via_systemctl(unit: &str, timeout: Duration) -> Option<String> {
    let mut cmd = Command::new("systemctl");
    cmd.args(["--user", "start", "--no-block", unit]);
    match capped(&mut cmd, None, timeout.max(Duration::from_secs(1)), 16 * 1024) {
        Ok(got) if got.finished() && got.code() == Some(0) => None,
        Ok(got) if !got.finished() => Some(format!("systemctl start {unit} timed out after {}s", timeout.as_secs())),
        Ok(got) => {
            let detail = String::from_utf8_lossy(&got.err).trim().to_owned();
            Some(if detail.is_empty() { format!("exit {}", got.code().unwrap_or(-1)) } else { detail })
        }
        Err(e) => Some(format!("systemctl start {unit}: {e}")),
    }
}

/// Evaluate wake conditions outside the record lock and invoke `starter` at most once.
/// Returns an optional keeper note if the start request was refused.
pub fn maybe_wake_attribution<F>(ctx: &WakeContext<'_>, state: &Map<String, Value>, starter: F) -> Option<String>
where
    F: FnOnce(&str) -> Option<String>,
{
    if !should_wake_attribution(ctx, state) {
        return None;
    }
    starter(ATTRIBUTION_SERVICE)
        .map(|refused| format!("keeper: attribution wake: {refused}; the timer remains the fallback"))
}
