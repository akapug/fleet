//! The gc loop's settings-lapse step: every `--until` dose whose deadline passed is written out of the fleet's and fab's
//! host overrides (fleetd-store `Product::lapse_expired`: the key takes back the value the dose replaced, its record goes,
//! one `lapse` row in each product's settings-changes ledger). A read through the store already answers so; the step
//! makes the raw file agree for the readers that parse it directly (12-11: an 11-29 seats.integrator_seat dose still
//! steered the wall wake). A pass without apply reports what it would lapse. Off is `gcloop.steps` without it.

use fleetd_store::settings::catalog::Catalog;
use fleetd_store::settings::products::Product;
use std::path::Path;

pub const STEP: &str = "settings-lapse";

#[derive(Debug, Default)]
pub struct Got {
    pub acts: Vec<(String, String)>,
    pub would: Vec<(String, String)>,
    pub lines: Vec<String>,
    pub errors: usize,
}

/// The step over the fleet override under `fleet_global` and, when named, fab's under `fab_global` (`<fab home>/_global`).
pub fn run(fleet_global: &Path, fab_global: &Path, now: f64, live: bool) -> Got {
    let mut products = vec![Product::fleet(fleet_global, None, Catalog::shipped_fleet())];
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
