//! This crate holds in-process fleetd-front integration tests only, decoupled from `[[bin]] fleetd` so targeted test runs
//! do not compile and link the `fleetd` binary. The published copy leaves the tests out, and cargo refuses a whole workspace
//! in which one crate has no target at all, so this empty library stays.
