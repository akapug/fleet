//! The goal loop's clock, `timer:pass:follow-round` (gen3 fleetd/follow.py Follow.fire's round leg): each pass starts every
//! checked goal's round whose recheck has come, on its own thread (crate::goalround::due), and wakes again when the next is
//! due, at most `follow.recheck_min_s` on. It reads no input at rest: its first pass is `follow.recheck_min_s` after the
//! mount, so a restart reads nothing for it, and a new goal's first round is never sooner than that anyway.

use crate::Tasks;
use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_bones::Bones;
use std::sync::Arc;
use std::time::Duration;

pub const PASS: &str = "timer:pass:follow-round";

struct Pass(Arc<Tasks>);

fn most(t: &Tasks) -> f64 {
    crate::settings::Settings::load(t.root()).map_or(300.0, |st| st.recheck_min_s as f64)
}

fn wake_duration(next: Option<f64>, most: f64) -> Duration {
    let cap = if most.is_finite() && most >= 1.0 { most } else { 300.0 };
    let delay = next.filter(|v| v.is_finite()).map_or(cap, |v| v.clamp(1.0, cap));
    super::safe_duration(delay)
}

impl Body for Pass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let most = most(&self.0);
        let got = crate::goalround::due(&self.0);
        let next = got.as_ref().ok().and_then(|(_, next)| *next);
        ctx.wake_in(wake_duration(next, most));
        match got {
            Ok((started, _)) if started.is_empty() => Outcome::Unchanged,
            Ok(_) => Outcome::Changed,
            Err(why) => Outcome::Failed(why),
        }
    }
}

/// Mount the pass over the duty's task record.
pub fn mount(bones: &Bones, tasks: Arc<Tasks>) -> Result<(), String> {
    let first = wake_duration(None, most(&tasks));
    let doc = "each checked goal's round when its recheck comes, through goalloop.run_argv";
    bones.mount(PASS, Mount { inputs: Vec::new(), due_in: Some(first), at_start: false, doc: doc.into(), body: Box::new(Pass(tasks)) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_duration_handles_nan_non_positive_and_overflow_bounds_without_panicking() {
        assert_eq!(wake_duration(None, 300.0), Duration::from_secs(300));
        assert_eq!(wake_duration(Some(12.0), 300.0), Duration::from_secs(12));
        assert_eq!(wake_duration(Some(0.2), 300.0), Duration::from_secs(1));
        assert_eq!(wake_duration(Some(999.0), 300.0), Duration::from_secs(300));
        assert_eq!(wake_duration(Some(f64::NAN), 300.0), Duration::from_secs(300));
        assert_eq!(wake_duration(Some(f64::INFINITY), 300.0), Duration::from_secs(300));
        assert_eq!(wake_duration(Some(5.0), 0.0), Duration::from_secs(5));
        assert_eq!(wake_duration(Some(5.0), -10.0), Duration::from_secs(5));
        assert_eq!(wake_duration(Some(5.0), f64::NAN), Duration::from_secs(5));
        assert_eq!(wake_duration(None, 1e30), super::super::safe_duration(1e30));
    }
}
