//! Path-scoped environment overrides for in-process tests (`test-support` feature only).
//!
//! Production builds compile [`apply`] to a no-op with zero runtime state. Under `test-support`,
//! parallel tests serving in-process fronts can bind per-`global` overrides (e.g. `FLEET_NTFY_TOPIC`)
//! visible to background server and timer threads without mutating process-global env.

use std::collections::BTreeMap;
use std::path::Path;

#[cfg(any(test, feature = "test-support"))]
use std::path::PathBuf;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(any(test, feature = "test-support"))]
use std::sync::{Mutex, OnceLock, PoisonError};

#[cfg(any(test, feature = "test-support"))]
type ScopeEntry = (Vec<String>, Vec<(String, String)>);

#[cfg(any(test, feature = "test-support"))]
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

#[cfg(any(test, feature = "test-support"))]
static SCOPES: OnceLock<Mutex<BTreeMap<PathBuf, ScopeEntry>>> = OnceLock::new();

#[cfg(any(test, feature = "test-support"))]
fn scope_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Apply any active test-scoped env overrides registered for `scope` to `env`.
/// Compiles to a no-op outside `test` / `test-support`.
pub fn apply(scope: &Path, env: &mut BTreeMap<String, String>) {
    #[cfg(any(test, feature = "test-support"))]
    {
        if ACTIVE.load(Ordering::Acquire) == 0 {
            return;
        }
        let Some(map) = SCOPES.get() else {
            return;
        };
        let key = scope_key(scope);
        let guard = map.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((clear, set)) = guard.get(&key) {
            for name in clear {
                env.remove(name);
            }
            for (name, value) in set {
                env.insert(name.clone(), value.clone());
            }
        }
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let _ = (scope, env);
    }
}

#[cfg(any(test, feature = "test-support"))]
#[path = "../tests/support/test_env.rs"]
#[doc(hidden)]
mod test_env;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use test_env::{scope_path_env, ScopedEnvGuard};
