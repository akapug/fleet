//! Once an hour a thread of its own rolls up the object store of the project its engine stands for, past the bound its packs or loose objects grew over.
//!
//! One engine rolls up ONE store: its own project's. Own store only, and no store is rolled twice in an hour.
//!
//! The pass is cheap until a store is owed a roll-up: it counts the pack files and one fan-out folder's entries
//! (`objects/17`, times the 256 folders a full count would read), and runs git only past the bounds. A failure is
//! one line and nothing more. It holds only the store's `fabd-compact.lock`, which the door never takes, so a
//! roll-up and a landing may run on one store at once.

use fleetd_infra::gitstore;
use std::path::Path;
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

/// One sweep: this engine's own store, when it is owed a roll-up. A failure is one line and nothing more.
pub fn pass(store: &Path, say: &(dyn Fn(&str) + Sync)) {
    let packs = gitstore::pack_count(store);
    let loose = gitstore::loose_objects(store);
    if packs <= MAX_PACKS && loose <= MAX_LOOSE {
        return;
    }
    match gitstore::roll_up(store, "git", ROLL_UP) {
        Ok(Some(after)) => say(&format!("{} rolled its packs up: {packs} packs and ~{loose} loose objects -> {after} packs", store.display())),
        Ok(None) => {}
        Err(err) => say(&format!("rolling up {} failed: {err}", store.display())),
    }
}

/// The hourly thread, on the scope of the engine that spawned it so it ends with it. `store` is the `.git` of the
/// one project this engine stands for. Nice: it yields a contended core to the door (`isolation::background`, the
/// level every background thread here takes), and the git it runs inherits that. `over` ends it within [NAP].
pub fn forever<'scope, 'env>(s: &'scope Scope<'scope, 'env>, store: &'env Path, over: &'env (dyn Fn() -> bool + Sync), say: &'env (dyn Fn(&str) + Sync)) {
    let spawned = Builder::new().name("store-roll-up".into()).spawn_scoped(s, move || {
        fleetd_infra::isolation::background();
        while !over() {
            pass(store, say);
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
