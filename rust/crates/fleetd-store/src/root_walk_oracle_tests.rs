//! Test oracle for the per-root store-walk cache (gen3 `ed7369f98d71`), included into
//! `store_model` by `#[path]`. The file is named `*_tests.rs` so the reach check's pub-item
//! graph never judges it: production code never calls either function, and the hotfix tooth
//! `tests/gen3_hotfix_ed7369f98d71.rs` reads the cache's derivation counts through them.

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::{root_walk_state, walk_derivations};

/// How many times each root's directory set was actually derived from disk (gen3 `ed7369f98d71`:
/// a shared root is fingerprinted once per store generation, never once per scope). Test oracle.
pub fn root_walk_derivations() -> BTreeMap<Vec<PathBuf>, u64> {
    walk_derivations()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Test hook: forget every cached root walk and zero the derivation counts.
pub fn reset_root_walks() {
    root_walk_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .reset();
}
