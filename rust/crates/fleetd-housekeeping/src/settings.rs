
pub(crate) use fleetd_infra::filecache::FileStamp;
pub use fleetd_infra::settings_read::{ShippedSettings as Settings, fleet_default as default};
use std::sync::{Mutex, OnceLock};

/// The cell of a bounded, stat-keyed file cache, made once with its reading in the heap census: `[owner, source, kind]`
/// name the reading, `cap` is the bound the cache's own writers keep.
pub(crate) fn file_cache<T: Send + 'static>(
    cell: &'static OnceLock<Mutex<Vec<T>>>,
    [owner, source, kind]: [&'static str; 3],
    cap: usize,
) -> &'static Mutex<Vec<T>> {
    cell.get_or_init(|| {
        fleetd_infra::heap::register(move || {
            let r = fleetd_infra::heap::Reading::new(owner, source, kind).bound(cap);
            let Some(held) = cell.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        Mutex::new(Vec::new())
    })
}
