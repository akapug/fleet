//! The landing system: a change enters main at once, single tests run behind it, and a guilty change goes out alone.
//!
//! Four parts meet here and nowhere else, each behind one trait of `seams`:
//!   enter    (A) merges a change onto the head in memory, type-checks the merged tree, publishes it by compare-and-swap
//!   choose   (B) names the few tests a change gets, inside a budget of core time
//!   behind   (C) spends a fixed number of cores on the tests with the most risk and age, on the newest head
//!   take_out (D) finds the one change behind a red test and takes it out
//!
//! They share one append-only `log` and keep no other state: a part that dies is started again and reads the log. `clocks`
//! is the reading of that log per test: last seen green at, first seen red at.
//!
//! There is no step that runs a suite, and no way to write one down: a `Check` is a merge, a secret scan, a type check of
//! named parts, the lints of a head already on main, or ONE test. And nothing here knows a language or a project: a `Project` brings its own commands.

// The one wait for an event (rust/testsupport/wait.rs).
#[cfg(test)]
#[path = "../../../testsupport/wait.rs"]
mod testwait;

pub mod areas;
pub mod bad;
pub mod behind;
pub mod behind_shop;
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
pub mod kinds;
pub mod lands;
pub mod lints;
pub mod log;
pub mod names;
pub mod pace;
pub mod project;
mod reds;
pub mod right;
mod said;
pub mod rollup;
pub mod seams;
pub mod take_out;
pub mod trees;
pub mod unread;
pub mod unread_book;
pub mod watch;
pub mod words;
