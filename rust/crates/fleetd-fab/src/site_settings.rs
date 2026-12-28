//! The fab settings a person sets (`fab settings set KEY VALUE --because WHY`, `<fab home>/_global/settings.json`), as fabd
//! reads them. A key set there that fabd did not read would be accepted, said to be written, and change nothing.
//!
//! A key set there reads over fabd.json's, at each start and within INVENTORY_RELOAD_EVERY of a write, by the same judge as
//! config.set's. One the judge refuses is said and the value before it stands. One reverted or lapsed there goes back to
//! fabd.json's, else to fabd's default; what fabd reads only at its start follows at the next one. The catalog, its
//! types and its ledger row are the settings writer's (fleetd-store): this reads the file and no more.

use crate::{FabConfig, FabService};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub const FILE_REL: &str = "_global/settings.json";
/// The names fabd's own settings go by there; every other key of the file is a client's or the land door's.
const OWN: &[&str] = &["placement.", "job.", "node.", "fabd."];
const OWN_OTHER: &[&str] = &["fab.", "disk.", "artifact.", "client.", "ci.", "read."];

/// Whether fabd takes `key` from the file: its own by name, by prefix, or because config.set reads it live, and none the
/// fab node door writes from a fleet setting.
pub fn takes(key: &str) -> bool {
    (OWN.iter().chain(OWN_OTHER).any(|p| key.starts_with(p)) || crate::server::RpcDispatcher::reads_live(key) == Some(true))
        && crate::fabd_node::door_setting(key).is_none()
}

fn shipped_fab_words(key: &str) -> Option<Vec<String>> {
    let catalog = fleetd_infra::json::compiled_in(fleetd_infra::tree_text!(include_str!(
        "../../fleetd-store/src/settings/shipped_fab.json"
    )));
    let entry = catalog.get("keys")?.get(key)?;
    if entry.get("type").and_then(Value::as_str) != Some("words") {
        return None;
    }
    entry
        .get("default")?
        .as_array()?
        .iter()
        .map(|w| w.as_str().map(str::to_owned))
        .collect()
}

/// The values the file holds for fabd now, timed ones by the clock, each as fabd.json's policy would write it. Err: the
/// file is there and does not read.
pub fn read(cfg: &FabConfig) -> Result<BTreeMap<String, Result<Value, String>>, String> {
    let Some(path) = cfg.site_settings.as_deref() else { return Ok(BTreeMap::new()) };
    let doc: Map<String, Value> = match fleetd_infra::fs::read_regular(path) {
        Ok(raw) => fleetd_infra::json::decode(&raw).map_err(|e| format!("{}: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut now = fleetd_infra::settings_until::until_view(&doc, crate::now_ms() as f64 / 1000.0);
    for (k, v) in now.iter_mut() {
        if !takes(k) {
            continue;
        }
        if let Some(base) = shipped_fab_words(k) {
            if let Some(merged) = fleetd_infra::settings_keyed::resolve_delta(&base, v) {
                *v = Value::Array(merged.into_iter().map(Value::String).collect());
            }
        }
    }
    Ok(now.into_iter().filter(|(k, _)| takes(k)).map(|(k, v)| {
        let v = if k != crate::job_kinds::TABLE_KEY { Ok(v) } else {
            v.as_array().ok_or_else(|| "must be a list of rows".to_owned())
                .and_then(|words| fleetd_infra::work_kinds::over(crate::policy_file::value(cfg, &k).as_ref(), words))
        };
        (k, v)
    }).collect())
}

/// Lay the file's values over `cfg` as a start does; each one refused is answered, never a start that fails.
pub fn at_start(cfg: &mut FabConfig) -> Vec<String> {
    let held = match read(cfg) { Ok(held) => held, Err(e) => return vec![e] };
    held.into_iter().filter_map(|(k, v)| v.and_then(|v| crate::daemon::apply_site_setting(cfg, &k, v)).err().map(|e| format!("{k}: {e}"))).collect()
}

/// What a running fabd took from the file, and what it last said of a key it refused.
#[derive(Default)]
pub struct Held { taken: BTreeMap<String, Value>, said: BTreeMap<String, String> }

impl Held {
    /// Take what changed since the last read; the answer is what is worth a line in fabd's log.
    pub fn take(&mut self, svc: &FabService) -> Vec<String> {
        let mut lines = Vec::new();
        let now = match read(svc.config()) {
            Ok(now) => { self.said.remove(""); now }
            Err(e) => { if self.said.insert(String::new(), e.clone()).as_ref() != Some(&e) { lines.push(format!("{e}; every value stands as it was")); } return lines; }
        };
        self.said.retain(|k, _| now.contains_key(k));
        for (k, v) in &now {
            if v.as_ref().ok().is_some_and(|v| self.taken.get(k) == Some(v)) { self.said.remove(k); continue; }
            match v.clone().and_then(|v| svc.put_site_setting(k, Some(v.clone())).map(|()| v)) {
                Ok(v) => { lines.push(format!("{k} = {v} from the fab settings")); self.taken.insert(k.clone(), v); self.said.remove(k); }
                Err(e) => if self.said.insert(k.clone(), e.clone()).as_ref() != Some(&e) { lines.push(format!("{k}: refused, the value before it stands: {e}")); }
            }
        }
        let gone: Vec<String> = self.taken.keys().filter(|k| !now.contains_key(*k)).cloned().collect();
        for k in gone {
            let file = crate::policy_file::value(svc.config(), &k);
            let back = file.as_ref().map_or_else(|| "fabd's default".to_owned(), |v| format!("fabd.json's {v}"));
            match svc.put_site_setting(&k, file) {
                Ok(()) => { self.taken.remove(&k); lines.push(format!("{k} is no longer in the fab settings: back to {back}, for what only a start reads at the next start")); }
                Err(e) => lines.push(format!("{k}: {e}")),
            }
        }
        lines
    }
}
