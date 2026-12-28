//! `secrets_notify`:
//! URL/topic scrub and the shared `fleet_settings` fold helper.

use serde_json::Value;
use std::path::Path;

/// Each of `keys`' values in the fleet's settings under `global` (the shipped default under the override), as JSON, from
/// one fold; None for a key the catalog lacks. `fleet secrets` (`secrets_cli`) and `superfan` read settings here.
pub(crate) fn fleet_settings(global: &Path, keys: &[&str]) -> Vec<Option<Value>> {
    let duty = fleetd_store::SettingsDuty::new(global);
    let fleet = duty.fold().get("fleet");
    keys.iter().map(|key| fleet.and_then(|p| p.lookup(key, None)).map(|(v, _)| fleetd_store::settings::val::to_serde(&v))).collect()
}
