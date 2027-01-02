//! The rule wall for a test that reads what a rule ANSWERS.
//!
//! `chain` is `ChainConfig::for_global`, `open` is `HooksDuty::open` and `answering` is `QuickJsConfig::default`.
//! A wall the test set itself stays. A test of the wall says so with `shipped` or `shipped_chain`; the wallclock
//! check (TEST_RULE_WALL) refuses a new product constructor in a test.
#![allow(dead_code)]

use fleetd_hooks::chains::ChainConfig;
use fleetd_hooks::duty::HooksDuty;
use fleetd_hooks::quickjs::{QuickJsConfig, QuickJsLimits};
use std::fs;
use std::path::{Path, PathBuf};

pub const ANSWER_WALL_US: u64 = 60_000_000;

/// The engine's shipped bounds but for the wall.
pub fn answering() -> QuickJsConfig {
    QuickJsConfig { limits: answering_limits(), ..QuickJsConfig::default() }
}

/// The answer wall as engine limits, for `HooksDuty::open_composed`'s `limits` argument.
pub fn answering_limits() -> QuickJsLimits {
    QuickJsLimits { wall_us: ANSWER_WALL_US, ..QuickJsLimits::default() }
}

/// `HooksDuty::open(global)`, its rules under the answer wall.
pub fn open(global: &Path) -> Result<HooksDuty, String> {
    open_within(global, ANSWER_WALL_US)
}

/// `open`, each rule stopped after `wall_us` of CPU: for a test that sets the wall itself.
pub fn open_within(global: &Path, wall_us: u64) -> Result<HooksDuty, String> {
    let limits = QuickJsLimits { wall_us, ..QuickJsLimits::default() };
    HooksDuty::open_composed(global, None, None, None, Vec::new(), Some(limits))
}

/// The engine and the chain as shipped, for a test whose claim IS the shipped wall.
pub fn shipped() -> QuickJsConfig {
    QuickJsConfig::default()
}

pub fn shipped_chain(global: impl Into<PathBuf>) -> ChainConfig {
    ChainConfig::for_global(global)
}

/// `ChainConfig::for_global(global)`, its rules under the answer wall, and its settings read from that home ALONE.
pub fn chain(global: impl Into<PathBuf>) -> ChainConfig {
    let global = global.into();
    let mut chain = ChainConfig::for_global(global.clone());
    chain = chain.with_release_root(Some(&private_release(&global)));
    chain.quickjs_config = answering();
    chain
}

/// An empty release root of its own, beside the home: nothing in it to read, and no walk out of the home.
fn private_release(global: &Path) -> PathBuf {
    let dir = global.join("release");
    if !dir.is_dir() {
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("create private release root {}: {e}", dir.display()));
    }
    dir
}