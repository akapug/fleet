//! Gen5 Duty 11 (`fleetd-store`): typed knowledge store, stat-keyed JIT prompt resolver,
//! 200-token frontier prose budgeter, 4-layer typed settings engine, and events/replica feed.

// Shipped code forbids unsafe; the unit tests deny it, so the memory teeth's counting allocator (fleetd-infra
// tests/support/teeth.rs, `#[allow(unsafe_code)]` on its one impl) can be their allocator.
#![cfg_attr(not(test), forbid(unsafe_code))]
#![cfg_attr(test, deny(unsafe_code))]

/// The duty this crate owns, as PLAN.md names it (the front's typed refusals and the route ledger say it).
pub const DUTY: &str = "store + settings";

pub mod dispatchaudience;
mod configs_cli;
mod cultureverb;
pub mod events;
pub mod grants;
pub mod inject;
pub mod proxyconfig;
pub mod registry_bindings;
pub mod registry_publish;
pub mod registry_read;
pub mod registry_write;
pub mod replica;
pub mod map_duty;
pub mod map_index;
pub mod resident;
pub mod settings;
pub mod settings_catalog;
pub mod settings_ops;
mod store_act;
mod store_backup;
mod store_cmd_argv;
mod store_cmd_miss;
mod store_cmd_read;
mod store_cmd_write;
mod store_command;
mod store_coverage;
mod store_miss_ledger;
mod store_miss_readers;
mod store_noise;
mod store_obs;
pub mod store_jit;
pub mod store_model;
pub mod store_resolve;
pub mod store_retag;
mod store_scope;
mod store_whispers;
pub mod store_verbs;

/// The crate's process-wide memos no duty holds, for the front's heap census: the resolved store lanes and the parsed
/// settings files.
pub fn heap_census() -> Vec<fleetd_infra::heap::Reading> {
    let mut out = store_jit::census();
    out.extend(settings::products::census());
    out.extend(store_whispers::census());
    out
}

pub use events::EventsDuty;
pub use replica::ReplicaDuty;
pub use map_duty::MapDuty;
pub use settings::SettingsDuty;
pub use store_cmd_write::dry_check;
pub use store_command::ResolveDuty;
pub mod time;

use crate::settings_catalog::SettingsCatalog;
use crate::settings_ops::SettingsEngine;
use std::path::{Path, PathBuf};

/// The registry lens a hook turns a payload's cwd into a project through: gen3 fleetd/hooks/prompt.py:31
/// (`project = project_for_cwd(cwd)`) scopes the turn's store read by it, never by a project the payload names.
/// A read caller fails open to no project as gen3's does (registry.py:95-98; `store_scope`'s policy).
pub struct ProjectLens(store_scope::RegistryLens);

impl ProjectLens {
    /// The lens over `<state_root>/registry.json`.
    pub fn new(state_root: &Path) -> Self {
        Self(store_scope::RegistryLens::new(state_root))
    }

    /// The registered project `cwd` is in, or None (unscoped; an unusable cwd reads as gen3's None).
    pub fn project_for_cwd(&self, cwd: &str) -> Option<String> {
        self.0.project_for_cwd(cwd).ok().flatten()
    }

    /// Absolute values of registered `path` fields only, not cwd scopes or derived worktree paths.
    /// An unreadable registry grants no roots. The caller resolves these paths before using them as a fence.
    pub fn project_paths(&self) -> Vec<PathBuf> {
        self.0.project_paths()
    }
}

/// Facade mount for typed store operations bound to a `state_root`.
#[derive(Clone, Debug)]
pub struct StoreMount {
    state_root: PathBuf,
}

impl StoreMount {
    pub fn new(state_root: impl Into<PathBuf>) -> Self {
        Self {
            state_root: state_root.into(),
        }
    }

    pub fn state_root(&self) -> &Path {
        &self.state_root
    }

    pub fn dispatch(
        &self,
        verb: &str,
        args: &serde_json::Value,
        now: f64,
    ) -> Result<serde_json::Value, store_verbs::VerbError> {
        store_verbs::dispatch_store_command(&self.state_root, verb, args, now)
    }
}

/// Facade mount for typed 4-layer settings operations.
pub struct SettingsMount {
    engine: SettingsEngine,
}

impl SettingsMount {
    pub fn new(state_root: impl Into<PathBuf>, catalog: SettingsCatalog) -> Self {
        Self {
            engine: SettingsEngine::new(state_root, catalog),
        }
    }

    pub fn engine(&self) -> &SettingsEngine {
        &self.engine
    }
}

/// The unit tests' allocator: System's, counting each thread's heap high water for the ledger-stream memory teeth.
#[cfg(test)]
#[path = "../../fleetd-infra/tests/support/teeth.rs"]
mod teeth;
#[cfg(test)]
#[global_allocator]
static PEAK: teeth::PeakCounting = teeth::PeakCounting;
