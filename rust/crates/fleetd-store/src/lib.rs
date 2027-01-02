
// Shipped code forbids unsafe; the unit tests deny it, so the memory teeth's counting allocator (fleetd-infra
// tests/support/teeth.rs, `#[allow(unsafe_code)]` on its one impl) can be their allocator.
#![cfg_attr(not(test), forbid(unsafe_code))]
#![cfg_attr(test, deny(unsafe_code))]

/// The duty this crate owns, as PLAN.md names it (the front's typed refusals and the route ledger say it).
pub const DUTY: &str = "store + settings";

pub mod dispatchaudience;
mod configs_cli;
pub use configs_cli::{estate_config, estate_roots, EstateConfig};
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
pub mod notes;
pub mod resident;
pub mod secret_names;
pub mod settings;
mod store_act;
mod store_backup;
mod store_cmd_argv;
mod store_cmd_miss;
mod store_cmd_read;
mod store_cmd_write;
mod store_command;
pub mod door_rules;
pub mod casebook;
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
mod store_settings;
mod store_share;
mod store_whispers;
pub mod store_verbs;

pub use events::EventsDuty;
pub use replica::ReplicaDuty;
pub use map_duty::MapDuty;
pub use settings::SettingsDuty;
pub use store_cmd_write::{dry_check, owner_settle_pending_revision};
pub use store_command::{caller_is_owner, ResolveDuty};
pub use store_verbs::{
    extract_about_paths, is_owner_sourced_entry, proof_rules_by_ids, restore_command_for,
    retire_failed_proof, rules_for_touched_paths, TouchedPathRule,
};
pub use store_scope::scope_table;
pub use store_settings::warrant_names_owner;
pub mod time;

use std::path::{Path, PathBuf};

pub struct ProjectLens(store_scope::RegistryLens);

impl ProjectLens {
    /// The lens over `<state_root>/registry.json`.
    pub fn new(state_root: &Path) -> Self {
        Self(store_scope::RegistryLens::new(state_root))
    }

    pub fn project_for_cwd(&self, cwd: &str) -> Option<String> {
        self.0.project_for_cwd(cwd).ok().flatten()
    }

    /// Every project that holds `cwd` equally closely; None when the registry did not read.
    pub fn projects_for_cwd(&self, cwd: &str) -> Option<Vec<String>> {
        self.0.projects_for_cwd(cwd).ok()
    }

    /// Absolute values of registered `path` fields only, not cwd scopes or derived worktree paths.
    /// An unreadable registry grants no roots. The caller resolves these paths before using them as a fence.
    pub fn project_paths(&self) -> Vec<PathBuf> {
        self.0.project_paths()
    }
}

/// The unit tests' allocator: System's, counting each thread's heap high water for the ledger-stream memory teeth.
#[cfg(test)]
#[path = "../../fleetd-infra/tests/support/teeth.rs"]
mod teeth;
#[cfg(test)]
#[global_allocator]
static PEAK: teeth::PeakCounting = teeth::PeakCounting;
