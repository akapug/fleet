//! Once an hour a thread of its own rolls up the object store of every project whose packs or loose objects grew past their bound.
//!
//! The pass is cheap until a store is owed a roll-up: it counts the pack files and one fan-out folder's entries
//! (`objects/17`, times the 256 folders a full count would read), and runs git only past the bounds. A failure is
//! one line and nothing more. It holds only the store's `fabd-compact.lock`, which the door never takes, so a
//! roll-up and a landing may run on one store at once.

use crate::desk;
use fleetd_infra::gitstore;
use std::path::{Path, PathBuf};
use std::thread::{Builder, Scope};
use std::time::Duration;

/// Once an hour.
const EVERY: Duration = Duration::from_secs(3_600);
const MAX_PACKS: usize = gitstore::MAX_PACKS;
/// Loose objects, by the `objects/17` estimate: about this many is a roll-up.
const MAX_LOOSE: usize = 10_000;
const ROLL_UP: Duration = Duration::from_secs(600);
/// How often `over` is looked at between hourly passes, so a stop is not held for the hour.
const NAP: Duration = Duration::from_secs(30);

/// The object store (`.git`) of every project under the land folder that has one.
fn stores(home: &Path) -> Vec<PathBuf> {
    let Ok(listed) = std::fs::read_dir(home.join(desk::DIR)) else { return Vec::new() };
    listed.flatten().map(|e| e.path()).filter(|p| p.is_dir()).map(|p| p.join(".git")).filter(|g| g.join("objects").is_dir()).collect()
}

/// One sweep: every project's store that is owed a roll-up gets one. A failure is one line and nothing more.
pub fn pass(home: &Path, say: &(dyn Fn(&str) + Sync)) {
    for store in stores(home) {
        let packs = gitstore::pack_count(&store);
        let loose = gitstore::loose_objects(&store);
        if packs <= MAX_PACKS && loose <= MAX_LOOSE {
            continue;
        }
        match gitstore::roll_up(&store, "git", ROLL_UP) {
            Ok(Some(after)) => say(&format!("{} rolled its packs up: {packs} packs and ~{loose} loose objects -> {after} packs", store.display())),
            Ok(None) => {}
            Err(err) => say(&format!("rolling up {} failed: {err}", store.display())),
        }
    }
}

/// The hourly thread, on the scope of the engine that spawned it so it ends with it. Nice: it yields a contended
/// core to the door (`isolation::background`, the level every background thread here takes), and the git it runs
/// inherits that. `over` ends it within [NAP].
pub fn forever<'scope, 'env>(s: &'scope Scope<'scope, 'env>, home: &'env Path, over: &'env (dyn Fn() -> bool + Sync), say: &'env (dyn Fn(&str) + Sync)) {
    let spawned = Builder::new().name("store-roll-up".into()).spawn_scoped(s, move || {
        fleetd_infra::isolation::background();
        while !over() {
            pass(home, say);
            for _ in 0..(EVERY.as_secs() / NAP.as_secs()) {
                if over() {
                    return;
                }
                std::thread::sleep(NAP);
            }
        }
    });
    if let Err(err) = spawned {
        say(&format!("the store roll-up did not start: {err}"));
    }
}
