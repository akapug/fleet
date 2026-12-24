//! A heap census row, read by a test beside its siblings.
//!
//! The census never waits for a lock (`fleetd_infra::heap::peek`): a cache another thread holds at that moment reads
//! `skipped: busy`, with 0 entries and no bytes. The caches are the whole process's and a suite runs its tests side by
//! side, so a test that asks once reads a sibling's lookup as an empty cache. `of` asks again until the census could
//! look, and never asks again for a number it did read.
//!
//! A suite binary or a crate's unit tests include this file once (`#[path = "../../../testsupport/census_row.rs"] mod
//! census_row;`). Its tooth is fleetd-hooks' `facts::heap_test::cache_census_retries_only_transient_lock_contention`.
#![allow(dead_code)]

use fleetd_infra::heap::{Reading, Skip};
use std::time::{Duration, Instant};

/// Only a hang ends the asking (`rust/testsupport/wait.rs` HANG).
const HANG: Duration = Duration::from_secs(120);

/// `owner`'s row, once the census could look at it.
#[track_caller]
pub fn of(owner: &str, census: impl FnMut() -> Vec<Reading>) -> Reading {
    let row = within(HANG, owner, census);
    assert!(!busy(&row), "hung: {owner}'s cache was held at every look for {HANG:?}: {row:?}");
    row
}

fn busy(row: &Reading) -> bool {
    row.skipped.as_deref() == Some(Skip::Busy.said())
}

/// For the tooth alone, which cannot wait `HANG` out: the last row, busy or not.
#[track_caller]
pub fn within(hang: Duration, owner: &str, mut census: impl FnMut() -> Vec<Reading>) -> Reading {
    let began = Instant::now();
    loop {
        // Asked before the look: a thread that lost its core past the deadline still looks once more.
        let last = began.elapsed() >= hang;
        let rows = census();
        let Some(row) = rows.iter().find(|r| r.owner == owner) else {
            panic!("no heap census row {owner}; there are {:?}", rows.iter().map(|r| &r.owner).collect::<Vec<_>>());
        };
        if last || !busy(row) {
            return row.clone();
        }
        std::thread::park_timeout(Duration::from_millis(1));
    }
}
