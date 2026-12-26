//! The hot disk kept for landing work (`fab.land_disk_reserve_gb`): how much, and whose runs say so.
use super::{class_key, is_reserve_job, JobEngine, LANDING_KEY_PREFIX};
use crate::store::JobRecord;
use crate::FabConfig;

/// What `fab.land_disk_reserve_gb` holds on one node (JobEngine::land_disk_reserve_on): `bytes` held, the setting's
/// `ceiling`, half the disk above the floor, and the scratch book's land-class figure with its kind, when it has one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct LandDiskReserve { pub(super) bytes: u64, pub(super) ceiling: u64, pub(super) half_above_floor: u64, pub(super) book: Option<(u64, String)> }

impl LandDiskReserve {
    /// Where the figure came from, as a land_disk_reserve refusal names it.
    pub(super) fn words(&self) -> String {
        let gib = |b: u64| b.div_ceil(crate::BYTES_PER_GIB);
        let ceiling = gib(self.ceiling);
        let mut words = match &self.book {
            Some((b, kind)) if *b <= self.ceiling => format!("land kind `{kind}`'s {} GiB scratch need in the scratch book, under fab.land_disk_reserve_gb {ceiling}", gib(*b)),
            Some((b, kind)) => format!("fab.land_disk_reserve_gb {ceiling}, under land kind `{kind}`'s {} GiB scratch need in the scratch book", gib(*b)),
            None => format!("fab.land_disk_reserve_gb {ceiling}: the scratch book has no land-class figure"),
        };
        let want = self.book.as_ref().map_or(self.ceiling, |(b, _)| (*b).min(self.ceiling));
        if self.bytes < want { words.push_str(&format!(", capped at half the disk above the floor, {} GiB", gib(self.half_above_floor))); }
        words
    }
}

impl JobEngine {
    pub(super) fn land_disk_reserve_on(&self, snap: &crate::store::StoreSnapshot, host: &str, disk_total: u64, disk_keep: u64) -> LandDiskReserve {
        let ceiling = self.config.land_disk_reserve_gb_for(&snap.settings, host).saturating_mul(crate::BYTES_PER_GIB);
        let half_above_floor = disk_total.saturating_sub(disk_keep) / 2;
        if ceiling == 0 { return LandDiskReserve { ceiling, half_above_floor, ..LandDiskReserve::default() }; }
        let book = self.scratch_book.lock().ok().and_then(|book| book.land_need().map(|(bytes, kind)| (bytes, kind.to_owned())));
        let bytes = book.as_ref().map_or(ceiling, |(b, _)| (*b).min(ceiling)).min(half_above_floor);
        LandDiskReserve { bytes, ceiling, half_above_floor, book }
    }

    /// The runs that size the reserve: land work, and since a landing runs its tests as p0 jobs of its own those too.
    /// Without them the book had no land figure at all and each node kept the whole ceiling, 48 GiB, where the fullest
    /// of 1,068 landing runs in a day held 29.
    pub(super) fn sizes_land_disk(config: &FabConfig, job: &JobRecord) -> bool {
        Self::land_work_under(config, job) || Self::landing_tests(config, job.land_priority, &job.priority, &job.extra)
    }

    /// A landing's own test job: at a reserve priority, under a landing's key.
    pub(super) fn landing_tests(config: &FabConfig, land_priority: bool, priority: &str, extra: &std::collections::BTreeMap<String, serde_json::Value>) -> bool {
        is_reserve_job(land_priority, priority, &config.reserve_priorities) && class_key(extra).is_some_and(|k| k.starts_with(LANDING_KEY_PREFIX))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// danger: refusal: with no landing run in the book each node keeps the whole ceiling, and jobs wait beside free disk.
    #[test]
    fn a_landings_own_tests_size_the_disk_kept_for_landings_and_other_p0_work_does_not() {
        let config = FabConfig::for_dir(std::env::temp_dir().join("fleetd-fab-land-disk"));
        let sizes = |priority: &str, key: &str| {
            let mut job = crate::incremental::tests::job("j", &["cargo", "test"], "SUCCEEDED", false);
            job.priority = priority.to_owned();
            job.extra.insert("idempotency_key".into(), json!(key));
            JobEngine::sizes_land_disk(&config, &job)
        };
        assert_eq!([sizes("p0", "land-abc-1"), sizes("p0", "fabc-1"), sizes("normal", "land-abc-1")], [true, false, false]);
    }
}
