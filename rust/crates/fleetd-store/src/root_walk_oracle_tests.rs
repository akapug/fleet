
use std::collections::BTreeMap;
use std::path::PathBuf;

use super::walk_derivations;

pub fn root_walk_derivations() -> BTreeMap<Vec<PathBuf>, u64> {
    walk_derivations()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .map
        .iter()
        .map(|(k, &(count, _))| (k.clone(), count))
        .collect()
}
