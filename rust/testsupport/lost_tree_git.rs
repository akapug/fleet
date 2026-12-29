//! A git whose work tree was taken away under it counts as at work in EVERY checkout: nothing says any more which
//! one is its own (`fleetd_housekeeping::shared_ff`). So the test that keeps such a git standing in the one process
//! table of this machine stands alone (`alone`), and a test that restores a real checkout keeps it away meanwhile
//! (`none`).

#![allow(dead_code)]

use std::fs::File;

fn file() -> File {
    let at = std::env::temp_dir().join("fleetd-test-lost-tree-git.lock");
    File::options().create(true).append(true).open(&at).unwrap_or_else(|e| panic!("{}: {e}", at.display()))
}

/// Held while a git without its work tree stands.
pub fn alone() -> File {
    let f = file();
    f.lock().expect("the lock of the gits without a work tree");
    f
}

/// Held while a checkout is restored: no such git stands.
pub fn none() -> File {
    let f = file();
    f.lock_shared().expect("the lock of the gits without a work tree");
    f
}
