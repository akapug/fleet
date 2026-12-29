//! The gc loop's settings-lapse step: every `--until` dose whose deadline passed is written out of the fleet's and
//! fab's host overrides (fleetd-store `Product::lapse_expired`: the key takes back the value the dose replaced, its
//! record goes, one `lapse` row in each product's settings-changes ledger). A read through the store already
//! answers so; the step makes the raw file agree for the readers that parse it directly. A pass without apply
//! reports what it would lapse. The same step reads which project values end within 24h and change on ending, and
//! the pass tells each setter once. Off is `gcloop.steps` without it.

use fleetd_store::settings::catalog::Catalog;
use fleetd_store::settings::products::Product;
use fleetd_store::settings::val;
use fleetd_store::SettingsDuty;
use serde_json::{json, Value};
use std::path::Path;

pub const STEP: &str = "settings-lapse";

#[derive(Debug, Default)]
pub struct Got {
    pub acts: Vec<(String, String)>,
    pub would: Vec<(String, String)>,
    pub lines: Vec<String>,
    pub errors: usize,
}

/// What the next lapses will change in the projects' own settings (fleetd-store `SettingsDuty::ending`), a row each: its
/// identity, its setter and the line that tells them. The planner tells a host value's setter (fleetd-planner capexpiry.rs).
pub fn ending(fleet_global: &Path, fab_global: &Path, now: f64) -> Result<Vec<Value>, String> {
    let fab_home = fab_global.parent().filter(|_| !fab_global.as_os_str().is_empty());
    let (_, rows) = SettingsDuty::with_homes(fleet_global, fab_home).ending(now)?;
    Ok(rows.iter().filter(|r| r.project.is_some()).map(|r| {
        let project = r.project.as_deref().map(|p| format!(" (project {p})")).unwrap_or_default();
        let why: String = r.why.chars().take(90).collect();
        json!({"id": r.id(), "who": r.who, "line": format!("{} {}{project} = {} falls back to {} at {} (set because: {why})",
            r.product, r.key, val::dumps_compact(&r.value), val::dumps_compact(&r.falls_to), r.until)})
    }).collect())
}

/// The step over the fleet override under `fleet_global` and, when named, fab's under `fab_global` (`<fab home>/_global`).
pub fn run(fleet_global: &Path, fab_global: &Path, now: f64, live: bool) -> Got {
    let mut products = vec![Product::fleet(fleet_global, None, Catalog::shipped_fleet_arc())];
    if let Some(fab_home) = fab_global.parent().filter(|_| !fab_global.as_os_str().is_empty()) {
        products.push(Product::fab(fab_home, Some(fleet_global), Catalog::shipped_fab()));
    }
    let mut got = Got::default();
    for product in products {
        match product.lapse_expired(now, live) {
            Ok(found) => {
                for lapse in found {
                    let row = (product.name.to_string(), lapse.said());
                    if live { got.acts.push(row) } else { got.would.push(row) }
                }
            }
            Err(why) => {
                got.errors += 1;
                got.lines.push(format!("{STEP}: {}'s host override: {why}", product.name));
            }
        }
    }
    got.lines.push(format!("{STEP}: {} lapsed dose{} written back, {} would be", got.acts.len(),
        if got.acts.len() == 1 { "" } else { "s" }, got.would.len()));
    got
}
