//! One built client for every test process of a run. `go build` leaves an output that is already current alone, so
//! a name all of them share is written once; a name per process was a whole program each, never removed.

use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Run `build` on `out` while no other process does: the first one writes it, the rest find it current. `out` names one build
/// recipe, since two recipes under one name would rewrite it in turns, under a process running it.
pub fn built_once(out: PathBuf, build: impl FnOnce(&std::path::Path) -> Result<(), String>) -> Result<PathBuf, String> {
    let lock = out.with_extension("lock");
    let _held = crate::fs::LockGuard::exclusive_until(&lock, Instant::now() + Duration::from_secs(600), Duration::from_millis(50))
        .map_err(|e| format!("{}: {e}", lock.display()))?;
    build(&out)?;
    Ok(out)
}
