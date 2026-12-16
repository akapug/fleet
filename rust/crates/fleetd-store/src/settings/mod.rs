//! Duty 11 settings engine: shipped Gen3 catalogs (`fleet` & `fab`), 4-layer lookup,
//! `settings.json` + `settings-changes.jsonl` under `fleetd_infra::fs::LockGuard` + `replace_atomic`,
//! hostbinding (`dcb6876f`), word grammar (`93d1cc8709af`), catalog value law (`f4fe9b7af135`),
//! culture selector (`584a87fd669d`), and `SettingsDuty` serving all 12 `settings.*` ops.

pub mod catalog;
pub mod cli;
pub mod hostbinding;
pub mod models;
pub mod off_census;
pub mod ops;
pub mod products;
pub mod products_write;
pub mod scoped;
pub mod shipmode;
pub mod stale;
pub mod timed;
pub mod val;
pub mod wordgrammar;

use std::collections::HashSet;
use std::path::Path;

use fleetd_infra::duty::{self, Call, Duty, Refusal, Writes};
use serde_json::Value as SerdeValue;

use catalog::Catalog;
use ops::{Fold, Server, WriteGate, ALL_OPS};
use products::Product;
use scoped::Scope;
use val::Value;

/// Duty 11 handler for all 12 `settings.*` ops over `<global>/settings.json` (and optional fab home).
pub struct SettingsDuty {
    fold: Fold,
}

impl SettingsDuty {
    /// Build a `SettingsDuty` over `global` (`<fleet_home>/_global`) with the shipped Gen3 catalogs,
    /// configuring both `"fleet"` and `"fab"` products (`FAB_HOME`, else sibling `.fab` for `<home>/_global`,
    /// `fleetd_infra::fabhome::composed`; or `<global>/.fab` for an opaque state root).
    pub fn new(global: &Path) -> Self {
        let fab_home = fleetd_infra::fabhome::for_global(global);
        Self::with_homes(global, Some(&fab_home))
    }

    /// Build a `SettingsDuty` for a front composition over `global` and `state_root`, resolving fab's
    /// home through the shared Gen3 `compose.homes` rule (`registry_bindings::resolve_fab_home`).
    pub fn new_at(global: &Path, state_root: &Path) -> Self {
        let fab_home = crate::registry_bindings::resolve_fab_home(state_root, global);
        Self::with_homes(global, Some(&fab_home))
    }

    /// Build a `SettingsDuty` with explicit fleet global dir and fab home (used by tests).
    pub fn with_homes(global: &Path, fab_home: Option<&Path>) -> Self {
        let (fleet_cat, fab_cat) = Catalog::shipped_merged_arcs();

        let fleet = Product::fleet(global, fab_home, fleet_cat);
        let fab = fab_home.map(|h| Product::fab(h, Some(global), fab_cat));

        Self {
            fold: Fold {
                fleet: Some(fleet),
                fab,
            },
        }
    }

    pub fn fold(&self) -> &Fold {
        &self.fold
    }

    /// The console's Settings page (gen3 fleetd/console_pages.py:880 `settings_read`, its index at :855
    /// `_settings_index`): every key of `product` with its value and source, the keys not at their default, a find over
    /// the keys (`q`), at most `cap` rows each with its catalog doc, and the key areas by count. Err names a product this
    /// front does not hold (fab's, without FAB_HOME).
    pub fn console_read(&self, product: &str, q: &str, cap: usize) -> Result<SerdeValue, String> {
        let p = self
            .fold
            .get(product)
            .ok_or_else(|| format!("the {product} settings product is not held by this front"))?;
        let entries = p.entries(None);
        let changed: Vec<&(String, Value, String)> = entries.iter().filter(|(_, _, s)| s != "default").collect();
        let mut areas: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for (k, _, _) in &entries {
            *areas.entry(k.split('.').next().unwrap_or(k)).or_default() += 1;
        }
        let mut prefixes: Vec<(&str, usize)> = areas.into_iter().collect();
        prefixes.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let needle = q.to_lowercase();
        let matched: Vec<&(String, Value, String)> = if needle.is_empty() {
            changed.clone()
        } else {
            entries.iter().filter(|(k, _, _)| k.to_lowercase().contains(&needle)).collect()
        };
        let rows: Vec<SerdeValue> = matched
            .iter()
            .take(cap)
            .map(|(k, v, s)| {
                let doc = p.cat.keys.get(k).map(val::to_serde);
                serde_json::json!({
                    "key": k, "value": val::to_serde(v), "source": s,
                    "doc": doc.as_ref().and_then(|d| d.get("doc")).and_then(SerdeValue::as_str).unwrap_or_default(),
                })
            })
            .collect();
        Ok(serde_json::json!({
            "product": product, "version": p.version(), "keys": entries.len(), "not_default": changed.len(),
            "q": q, "matched": matched.len(), "rows": rows,
            "prefixes": prefixes.iter().map(|(k, n)| serde_json::json!([k, n])).collect::<Vec<_>>(),
        }))
    }
}

struct CallerGate<'a> {
    caps: HashSet<String>,
    seat: String,
    seat_id: Option<String>,
    fold: &'a Fold,
}

impl<'a> CallerGate<'a> {
    fn from_caller(caller: &SerdeValue, fold: &'a Fold) -> Self {
        let caps: HashSet<String> = caller
            .get("capabilities")
            .and_then(SerdeValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(SerdeValue::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let seat = caller
            .get("name")
            .and_then(SerdeValue::as_str)
            .or_else(|| caller.get("principal_id").and_then(SerdeValue::as_str))
            .unwrap_or("unknown")
            .to_string();
        let seat_id = caller
            .get("seat_id")
            .and_then(SerdeValue::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Self {
            caps,
            seat,
            seat_id,
            fold,
        }
    }
}

impl WriteGate for CallerGate<'_> {
    fn has_cap(&self, cap: &str) -> bool {
        self.caps.contains("*") || self.caps.contains(cap)
    }

    fn scope(&self) -> Option<Scope> {
        if !scoped::scoped_capabilities(&self.caps) {
            return None;
        }
        let enrolled_seat = self.seat_id.as_deref().map(|_| self.seat.as_str());
        Some(Scope::from_fold(self.fold, enrolled_seat))
    }

    fn admit_key(&self, product: &Product, key: &str) -> Result<(), String> {
        if self.caps.contains("*") {
            return Ok(());
        }
        if let Some(auth) = product.cat.authority_of(key) {
            if let Some(req_cap) = auth.get("write").and_then(Value::as_str) {
                if !req_cap.is_empty() && !self.caps.contains(req_cap) {
                    return Err(format!(
                        "{key} requires capability {req_cap} in addition to settings write"
                    ));
                }
            }
        }
        Ok(())
    }
}

impl Duty for SettingsDuty {
    fn number(&self) -> u8 {
        11
    }

    fn ops(&self) -> &[&'static str] {
        &ALL_OPS
    }

    fn call(&self, call: &Call<'_>) -> Result<SerdeValue, Refusal> {
        let Some(caller) = call.caller else {
            return Err(Refusal::new("authentication_required"));
        };
        let gate = CallerGate::from_caller(caller, &self.fold);
        let req_obj = SerdeValue::Object(call.request.clone());
        let req_val = val::from_serde(&req_obj);
        let server = Server {
            fold: &self.fold,
            who: &gate.seat,
            gate: Some(&gate),
        };
        let resp = server.dispatch(call.op, &req_val);
        if resp.get("ok").and_then(val::as_bool) == Some(true) {
            let data = resp.get("data").cloned().unwrap_or(Value::Null);
            Ok(duty::raw_data(val::dumps_compact(&data)))
        } else {
            let code = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("internal_error");
            let detail = resp.get("detail").and_then(Value::as_str).map(str::to_string);
            let reason = static_error_code(code);
            Err(match detail {
                Some(d) => Refusal::with(reason, d),
                None => Refusal::new(reason),
            })
        }
    }

    fn writes(&self, _op: &str) -> Option<Writes> {
        None
    }
}

fn static_error_code(code: &str) -> &'static str {
    match code {
        "invalid_request" => "invalid_request",
        "unknown_key" => "unknown_key",
        "unsupported_field" => "unsupported_field",
        "unsupported_operation" => "unsupported_operation",
        "capability_denied" => "capability_denied",
        "refused" => "refused",
        "VERSION_CONFLICT" => "VERSION_CONFLICT",
        "AUTH_DENIED" => "AUTH_DENIED",
        "op_not_native" => "op_not_native",
        "authentication_required" => "authentication_required",
        _ => "internal_error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn settings_duty_shares_cached_merged_catalogs_across_calls() {
        let root = std::env::temp_dir().join(format!("settings-cat-cache-{}", std::process::id()));
        let d1 = SettingsDuty::new(&root);
        let d2 = SettingsDuty::new(&root);
        let f1 = d1.fold().fleet.as_ref().expect("fleet product");
        let f2 = d2.fold().fleet.as_ref().expect("fleet product");
        assert!(Arc::ptr_eq(&f1.cat, &f2.cat), "SettingsDuty::new must share cached fleet catalog");
        let b1 = d1.fold().fab.as_ref().expect("fab product");
        let b2 = d2.fold().fab.as_ref().expect("fab product");
        assert!(Arc::ptr_eq(&b1.cat, &b2.cat), "SettingsDuty::new must share cached fab catalog");
        assert!(f1.lookup("notify.vault_timeout_s", None).is_some());
    }

    #[test]
    fn shipped_attribution_models_catches_real_devin_commits_without_prose_false_positives() {
        let cat = catalog::Catalog::shipped_fleet();
        let words = |key: &str| -> Vec<String> {
            match cat.default_of(key) {
                Some(fleetd_infra::pyjson::PyJson::Array(items)) => items
                    .iter()
                    .filter_map(|w| w.as_str().map(fleetd_infra::attribution::py_casefold))
                    .collect(),
                other => panic!("expected words default for {key}, got {other:?}"),
            }
        };
        let marks = words("judge.attribution_marks");
        let models = words("judge.attribution_models");
        assert!(
            models.iter().any(|m| m == "devin"),
            "shipped judge.attribution_models default must include devin: {models:?}"
        );

        let real_devin_commit = "\
fix(export): treat same-path replacement as projection

Generated with [Devin](https://devin.ai)

Co-Authored-By: Devin <158243242+devin-ai-integration[bot]@users.noreply.github.com>
Fleet-Seat: fleet-rebuild-devin-swe21
";
        let hits = fleetd_infra::attribution::authoring_lines(real_devin_commit, &marks, &models);
        assert_eq!(hits.len(), 2, "must catch both Devin footer and Co-Authored-By trailer: {hits:?}");

        let bare_footer = "fix: x\n\nGenerated with [Devin]\n";
        assert_eq!(
            fleetd_infra::attribution::authoring_lines(bare_footer, &marks, &models),
            vec![(3, "Generated with [Devin]".to_string())]
        );

        let hidden_name = "fix: x\n\nCo-Authored-By: Helper <158243242+devin-ai-integration[bot]@users.noreply.github.com>\n";
        assert_eq!(
            fleetd_infra::attribution::authoring_lines(hidden_name, &marks, &models).len(),
            1
        );

        let clean_prose = "\
fix(seats): read devin's temporary walls, park them and wake at the reset

Devin seats sat at a wall until a hand typed into the pane.
Fleet-Seat: fleet-rebuild-devin-swe21
";
        assert!(fleetd_infra::attribution::authoring_lines(clean_prose, &marks, &models).is_empty());
    }
}
