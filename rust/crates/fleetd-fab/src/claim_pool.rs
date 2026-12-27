//! What the running jobs of one node may still take of it together. The most any one may take counts whole and the others as
//! independent guesses do, by the root of the sum of their squares: they do not all take their most at once. Used for a node's
//! hot disk (engine/node_charge.rs) and for the memory it can give the next job's RAM tmp (`NodeRunnerClaims::tmp_room_bytes`).

use crate::node_runner::NodeRunnerClaims;
use std::collections::BTreeMap;

/// Guesses added one by one.
#[derive(Default)]
pub(crate) struct ClaimPool { pub(crate) sum: u64, most: u64, squares: f64 }

impl ClaimPool {
    pub(crate) fn add(&mut self, bytes: u64) {
        (self.sum, self.most, self.squares) = (self.sum.saturating_add(bytes), self.most.max(bytes), self.squares + (bytes as f64).powi(2));
    }
    /// Never more than their sum, and the whole of two.
    pub(crate) fn charged(&self) -> u64 {
        let rest = (self.squares - (self.most as f64).powi(2)).max(0.0).sqrt().ceil() as u64;
        self.most.saturating_add(rest).min(self.sum)
    }
}

/// The memory a node can give a new RAM tmp (`bytes`), and the two figures it comes from: what the node has now, read there
/// (`available`), and what of that its running jobs and their RAM tmps may still take (`growing`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TmpRoom { pub bytes: u64, pub available: u64, pub growing: u64 }

impl NodeRunnerClaims {
    /// The most a new RAM tmp may take on `host` beside a job of `need_bytes`: the memory read free there less the floor, or what
    /// the jobs read on the compute slice leave of it when that is less, less that job's need and what the running ones may still
    /// take. A job too young to show what it takes is taken to grow to its claim, which its kind's runs mostly do. One in
    /// `shown` grows to what it has shown with the margin, and a RAM tmp to what it is held to: guesses few reach, so pooled.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn tmp_room_bytes(&self, host: &str, exclude_key: &str, need_bytes: u64, live_free_bytes: u64, slice_budget_bytes: Option<u64>, floor_bytes: Option<u64>, shown: &crate::job_tmp::Shown) -> TmpRoom {
        // A light node holds each job to its cap: that is its claim to the end.
        let light = floor_bytes.is_some();
        let (_, floor, _, _) = self.admission_terms(host, exclude_key, need_bytes, slice_budget_bytes, floor_bytes);
        let (mut held, mut growing, mut guesses) = (0u64, 0u64, ClaimPool::default());
        for (key, e) in self.memory_needs.iter().filter(|(key, e)| key.as_str() != exclude_key && e.host == host) {
            let used = self.memory_used.get(key).copied().unwrap_or(0);
            held = held.saturating_add(used);
            if !self.claims_on(host, key, e, light) { continue; }
            let claim = self.claim_whole(key, e, light);
            match shown.peaks.get(key).filter(|_| !light).zip(self.memory_peak.get(key)) {
                Some((kind_peak, peak)) => guesses.add((peak / 100).saturating_mul(shown.pct).max(*kind_peak).min(claim).saturating_sub(used)),
                None => growing = growing.saturating_add(claim.saturating_sub(used)),
            }
        }
        for (_, t) in self.tmp.iter().filter(|(key, t)| key.as_str() != exclude_key && t.host == host) {
            held = held.saturating_add(t.used_bytes);
            guesses.add(t.hold_bytes.saturating_sub(t.used_bytes));
        }
        // A project's folder in memory (crate::cache_ram), once for all its jobs here: what it holds by now is read by none of them.
        let caches: BTreeMap<_, _> = self.tmp.iter().filter(|(key, t)| key.as_str() != exclude_key && t.host == host)
            .filter_map(|(_, t)| t.cache.as_ref()).map(|c| (&c.project, c.mb)).collect();
        for mb in caches.values() { guesses.add(mb << 20); }
        let growing = growing.saturating_add(guesses.charged());
        let past_floor = live_free_bytes.saturating_sub(floor);
        let (left, available) = match slice_budget_bytes.map(|b| b.saturating_sub(held)) {
            Some(slice) if slice < past_floor => (slice, slice),
            _ => (past_floor, live_free_bytes),
        };
        TmpRoom { bytes: left.saturating_sub(need_bytes).saturating_sub(growing), available, growing }
    }
}
