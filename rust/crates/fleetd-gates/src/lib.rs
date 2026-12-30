//! Duty 4: the land service, the push hooks and the commit guard.

/// The duty this crate owns, as PLAN.md names it (the front's ledger and typed refusals read it).
pub const DUTY: &str = "gates, land, Judge, keeper, pushhook";

#[cfg(test)]
#[path = "../../../testsupport/home.rs"]
mod testhome;
// The one wait for an event (rust/testsupport/wait.rs).
#[cfg(test)]
#[path = "../../../testsupport/wait.rs"]
mod testwait;
pub mod commitguard;
// The hook's stand-in must run with the test-only bare upstream reader.
#[cfg(test)]
#[path = "../tests/commitguard_edit_checks.rs"]
mod commitguard_edit_checks;
pub mod escalation;
pub mod projects;
pub mod evalstatus;
pub mod land;
pub(crate) mod land_lease;
pub(crate) mod patch_lines;
pub mod pushhook;
pub mod switch_arrivals;
pub mod watch;

/// Upper bound in seconds for converting untrusted floats into `Duration` or `SystemTime` without panicking in
/// `Duration::from_secs_f64`, `UNIX_EPOCH + d`, or downstream `Instant::now() + d` / `SystemTime::now() + d`.
pub(crate) const MAX_SAFE_SECS: u64 = 253_402_300_799;

pub(crate) fn safe_duration_secs(secs: f64) -> std::time::Duration {
    fleetd_infra::time::safe_duration_secs(secs)
}

/// The unit tests' allocator: System's, counting each thread's heap high water for the ledger-stream memory teeth.
#[cfg(test)]
#[path = "../../fleetd-infra/tests/support/teeth.rs"]
mod teeth;
#[cfg(test)]
#[global_allocator]
static PEAK: teeth::PeakCounting = teeth::PeakCounting;
