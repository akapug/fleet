use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, PoisonError};

use super::{scope_key, ScopeEntry, ACTIVE, SCOPES};

/// RAII guard binding path-scoped env overrides for [`super::apply`] until dropped.
pub struct ScopedEnvGuard {
    key: PathBuf,
    prev: Option<ScopeEntry>,
}

impl Drop for ScopedEnvGuard {
    fn drop(&mut self) {
        if let Some(map) = SCOPES.get() {
            let mut guard = map.lock().unwrap_or_else(PoisonError::into_inner);
            match self.prev.take() {
                Some(entry) => {
                    guard.insert(self.key.clone(), entry);
                }
                None => {
                    guard.remove(&self.key);
                }
            }
        }
        ACTIVE.fetch_sub(1, Ordering::Release);
    }
}

/// Register env overrides (`clear` removed, then `set` inserted) for [`super::apply`] calls
/// targeting `scope` (canonicalized). Safe across threads spawned for that scope.
pub fn scope_path_env(scope: &Path, clear: &[&str], set: &[(&str, &str)]) -> ScopedEnvGuard {
    let key = scope_key(scope);
    let entry: ScopeEntry = (
        clear.iter().map(|k| (*k).to_string()).collect(),
        set.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect(),
    );
    let map = SCOPES.get_or_init(|| Mutex::new(BTreeMap::new()));
    let prev = {
        let mut guard = map.lock().unwrap_or_else(PoisonError::into_inner);
        guard.insert(key.clone(), entry)
    };
    ACTIVE.fetch_add(1, Ordering::Release);
    ScopedEnvGuard { key, prev }
}
