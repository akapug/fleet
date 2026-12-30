//! The landing system: a change enters main at once, single tests run behind it, and a guilty change goes out alone.
//!
//! `engine` runs these in one process:
//!   enter    (A) merges a change onto the head in memory, type-checks the merged tree, publishes it by compare-and-swap
//!   choose   (B) names the few tests a change gets, inside a budget of test time
//!   behind   (C) spends a fixed number of cores on the tests with the most risk and age, on the newest head
//!   take_out (D) finds what is behind a red test and takes it out
//!
//! They meet in one append-only `log`: a part that dies is started again and reads it. `clocks` is the reading of that log
//! per test: last seen green at, first seen red at.
//!
//! No step runs a suite: a `Check` is a secret scan, a type check of named parts, the lints of a head already on main, or
//! ONE test. And nothing here knows a language or a project: a `Project` brings its own commands.

// The one wait for an event (rust/testsupport/wait.rs).
#[cfg(test)]
#[path = "../../../testsupport/wait.rs"]
mod testwait;

pub mod answered;
pub mod areas;
pub mod bad;
pub mod behind;
pub mod choose;
pub mod clocks;
pub mod danger;
pub mod desk;
pub mod engine;
pub mod enter;
pub mod enter_merge;
pub mod far;
mod fold;
pub mod hands;
pub mod heads;
pub mod joined;
mod judge;
pub mod kinds;
pub mod lands;
pub mod lints;
pub mod log;
pub mod names;
pub mod off;
pub mod pace;
pub mod project;
pub mod readers;
mod reds;
pub mod right;
mod said;
pub use said::{blank_failure_line, spoken, strip_ansi, Green};
pub mod rollup;
pub mod scans;
pub mod seams;
pub mod speed;
pub mod take_out;
pub mod trees;
pub mod unread;
pub mod unread_book;
pub mod watch;
pub mod words;
