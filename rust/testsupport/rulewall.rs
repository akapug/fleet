//! The rule wall for a test that reads what a rule ANSWERS.
//!
//! `chain` is `ChainConfig::for_global`, `open` is `HooksDuty::open`, `answering` is `QuickJsConfig::default` and `lift` is for a settings map laid over
//! either. A wall the test set itself stays. A test of the wall says so with `shipped` or `shipped_chain`; the wallclock
//! check (TEST_RULE_WALL) refuses a new product constructor in a test.
#![allow(dead_code)]

use fleetd_hooks::chains::ChainConfig;
use fleetd_hooks::duty::HooksDuty;
use fleetd_hooks::quickjs::{QuickJsConfig, QuickJsLimits, WALL_BUDGET_KEY};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const ANSWER_WALL_US: u64 = 60_000_000;

/// The engine's shipped bounds but for the wall.
pub fn answering() -> QuickJsConfig {
    QuickJsConfig { limits: QuickJsLimits { wall_us: ANSWER_WALL_US, ..QuickJsLimits::default() }, ..QuickJsConfig::default() }
}

/// Give the home at `global` the answer wall in its settings.json, unless the test wrote a wall there.
pub fn pin_home(global: impl AsRef<Path>) {
    let path = global.as_ref().join("settings.json");
    let mut settings: BTreeMap<String, Value> = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => panic!("{}: {e}", path.display()),
    };
    if !settings.contains_key(WALL_BUDGET_KEY) {
        settings.insert(WALL_BUDGET_KEY.into(), json!(ANSWER_WALL_US));
        std::fs::write(&path, serde_json::to_vec(&settings).unwrap()).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    }
}

/// `HooksDuty::open(global)`, its rules under the answer wall.
pub fn open(global: &Path) -> Result<HooksDuty, String> {
    pin_home(global);
    HooksDuty::open(global)
}

/// The engine and the chain as shipped, for a test whose claim IS the shipped wall.
pub fn shipped() -> QuickJsConfig {
    QuickJsConfig::default()
}

pub fn shipped_chain(global: impl Into<PathBuf>) -> ChainConfig {
    ChainConfig::for_global(global)
}

/// `settings` with the shipped wall, or none, raised to the answer wall.
pub fn lift(mut settings: BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    let shipped = json!(QuickJsLimits::default().wall_us);
    if settings.get(WALL_BUDGET_KEY).is_none_or(|wall| *wall == shipped) {
        settings.insert(WALL_BUDGET_KEY.into(), json!(ANSWER_WALL_US));
    }
    settings
}

/// `ChainConfig::for_global(global)`, its rules under the answer wall, and its settings read from that home ALONE.
pub fn chain(global: impl Into<PathBuf>) -> ChainConfig {
    let global = global.into();
    let mut chain = ChainConfig::for_global(global.clone());
    // Bind the release root FIRST and lift AFTER: `with_release_root` re-reads settings from disk and overwrites
    // `chain.settings` outright (fleetd-hooks chains.rs:214-217), so a lift done before it was dropped and the wall
    // ran at the shipped 50000 us instead of the answering one.
    chain = chain.with_release_root(Some(&private_release(&global)));
    chain.settings = lift(std::mem::take(&mut chain.settings));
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
