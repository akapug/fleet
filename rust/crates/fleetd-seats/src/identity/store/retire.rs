//! Per-namespace replay-only receipt retirement (`Store.retire`, gen3 hotfix 4f60adbbaa69).

use std::collections::BTreeMap;

use serde_json::Value;

use super::code;
use super::model::{self, Limits};
use super::open::{self, Opened};
use super::sqlite::{self, Sqlite};
use super::StoreError;

/// The most operations one retirement transaction removes (`RETIRE_BATCH`).
pub const RETIRE_BATCH: usize = 256;

/// Land replay-only receipt namespaces and the setting that bounds each (`fleetd/landops.py RETENTION`).
pub const LAND_RETENTION: &[(&str, &str)] = &[
    ("fleet.land-settlement/1", "fleetd.store_keep_land_settlements"),
    ("fleet.land-admission/1", "fleetd.store_keep_land_admissions"),
];

fn parse_keep(keep: &Value, limits: &Limits) -> Result<BTreeMap<String, i64>, StoreError> {
    let map = keep.as_object().ok_or_else(|| StoreError::bare(code::INVALID_INPUT))?;
    let mut bounds = BTreeMap::new();
    for (namespace, raw) in map {
        let count = raw.as_i64().filter(|&v| v >= 0).ok_or_else(|| StoreError::bare(code::INVALID_INPUT))?;
        model::check_id(namespace, limits)?;
        bounds.insert(namespace.clone(), count);
    }
    Ok(bounds)
}

/// Retire all but the newest `keep[namespace]` operations of each named namespace in batches of at
/// most `batch` operations, then truncate the WAL when rows were removed.
pub fn retire_with_batch(
    store: &mut Opened<Sqlite>,
    keep: &Value,
    limits: &Limits,
    batch: usize,
) -> Result<BTreeMap<String, usize>, StoreError> {
    if batch == 0 {
        return Err(StoreError::bare(code::INVALID_INPUT));
    }
    let bounds = parse_keep(keep, limits)?;
    if bounds.is_empty() {
        return Ok(BTreeMap::new());
    }
    if !store.driver.is_open() {
        return Err(StoreError::new(code::STORE_CLOSED, "the store is not open"));
    }
    open::check_artifacts(&store.root)?;
    let (retired, free) = sqlite::retire_connection(&store.root, &bounds, batch)?;
    open::check_artifacts(&store.root)?;
    store.opening.free_pages = free;
    Ok(retired)
}

/// Retire with the default [`RETIRE_BATCH`] bound.
pub fn retire(store: &mut Opened<Sqlite>, keep: &Value, limits: &Limits) -> Result<BTreeMap<String, usize>, StoreError> {
    retire_with_batch(store, keep, limits, RETIRE_BATCH)
}
