//! What the running jobs of one node may still take of it together. The most any one may take counts whole and the others as
//! independent guesses do, by the root of the sum of their squares: they do not all take their most at once. Used for a node's
//! hot disk (engine/node_charge.rs) and for the memory it can give the next job's RAM tmp (`NodeRunnerClaims::tmp_room_bytes`).

use crate::node_runner::NodeRunnerClaims;
use std::collections::BTreeMap;

/// Guesses added one by one.
#[derive(Default)]
pub(crate) struct ClaimPool { pub(crate) sum: u64, most: u64, second: u64, squares: f64 }

impl ClaimPool {
    pub(crate) fn add(&mut self, bytes: u64) {
        self.second = self.second.max(self.most.min(bytes));
        (self.sum, self.most, self.squares) = (self.sum.saturating_add(bytes), self.most.max(bytes), self.squares + (bytes as f64).powi(2));
    }
    /// Never more than their sum, and the whole of two.
    pub(crate) fn charged(&self) -> u64 {
        let rest = (self.squares - (self.most as f64).powi(2)).max(0.0).sqrt().ceil() as u64;
        self.most.saturating_add(rest).min(self.sum)
    }

    /// The largest whole, and of the others a measured `share` of their sum, never less than the next largest: the whole of
    /// two, as `charged`. A share of 1 (or past it) is the sum.
    pub(crate) fn shared(&self, share: f64) -> u64 {
        if share >= 1.0 { return self.sum; }
        let others = ((self.sum - self.most) as f64 * share.max(0.0)) as u64;
        self.most.saturating_add(others.max(self.second)).min(self.sum)
    }
}

/// `placement.memory_claim_share`: words `NAME=SHARE`, a box or `default`, SHARE from 0 to 1. Empty: 1 everywhere.
pub(crate) const MEMORY_CLAIM_SHARE: &str = "placement.memory_claim_share";

fn share_rows(text: &str) -> impl Iterator<Item = Option<(&str, f64)>> {
    text.split_whitespace().map(|row| {
        let (name, share) = row.split_once('=')?;
        let share = share.parse::<f64>().ok().filter(|s| (0.0..=1.0).contains(s))?;
        Some((name, share))
    })
}

pub(crate) fn validate_memory_claim_share(value: &serde_json::Value) -> Result<(), String> {
    value.as_str().filter(|text| share_rows(text).all(|row| row.is_some())).map(drop).ok_or_else(|| {
        format!("policy.{MEMORY_CLAIM_SHARE} must be words NAME=SHARE (a box or default, SHARE from 0 to 1), as \"default=0.5 node-a=0.75\"")
    })
}

/// The share `host` sets aside by: its own row, else `default`'s, else 1 (the sum).
pub(crate) fn memory_claim_share(value: Option<&serde_json::Value>, host: &str) -> f64 {
    let text = value.and_then(serde_json::Value::as_str).unwrap_or("");
    let of = |name: &str| share_rows(text).flatten().find(|(n, _)| *n == name).map(|(_, share)| share);
    of(host).or_else(|| of("default")).unwrap_or(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A young job counts by what its kind's runs held, else by its claim, and those the reading shows are pooled.
    #[test]
    fn a_young_job_counts_for_a_ram_tmp_by_what_its_kind_held() {
        use crate::node_runner::{MemoryNeedEntry, PlacementMemoryPolicy};
        const GIB: u64 = 1 << 30;
        let mut claims = NodeRunnerClaims::new(PlacementMemoryPolicy::default());
        for job in ["job_a", "job_b", "job_c", "job_d"] {
            claims.memory_needs.insert(job.into(), MemoryNeedEntry { host: "node-a".into(), need_bytes: 10 * GIB, ask_bytes: 0 });
        }
        let kinds = |peaks: &[(&str, u64)]| crate::job_tmp::Shown { pct: 200, kinds: peaks.iter().map(|(job, gib)| (job.to_string(), gib * GIB)).collect(), ..Default::default() };
        let (none, measured) = (kinds(&[]), kinds(&[("job_a", 4), ("job_b", 3), ("job_c", 4), ("job_d", 40)]));
        let room = |claims: &NodeRunnerClaims, floor, shown| claims.tmp_room_bytes("node-a", "", 0, 60 * GIB, None, floor, shown).bytes / GIB;
        assert_eq!(room(&claims, None, &none), 60 - 8 - 40, "a start the reading does not show counts whole");
        assert_eq!(room(&claims, None, &measured), 60 - 8 - 4 - 3 - 4 - 10, "or what its kind's runs held, never over its claim");
        claims.covered = ["job_a", "job_b", "job_c"].map(String::from).into();
        assert_eq!(room(&claims, None, &none), 60 - 8 - 25 - 10, "three on the reading: pooled, 10 + 14.1, beside the fourth whole");
        assert_eq!(room(&claims, None, &measured), 60 - 8 - 9 - 10, "4 + 5 pooled");
        claims.covered.clear();
        claims.claim_share = 0.5;
        assert_eq!(room(&claims, None, &none), 60 - 8 - 25, "none on the reading: the largest whole and half the others, as admission has it");
        assert_eq!(room(&claims, Some(8 * GIB), &measured), 60 - 8 - 40, "a light node's caps are each whole");
        claims.covered = ["job_a", "job_b", "job_c"].map(String::from).into();
        for held in [6, 5] { claims.note_memory_used("job_a", held * GIB); }
        assert_eq!(room(&claims, None, &measured), 60 - 8 - 8 - 10, "one that held 6 and has 5 may take 1 more: 4 + 3.2 pooled");
    }

    #[test]
    fn a_share_keeps_two_whole_and_an_unread_setting_is_the_sum() {
        let pool = |all: &[u64]| all.iter().fold(ClaimPool::default(), |mut p, &b| { p.add(b); p });
        assert_eq!([pool(&[]).shared(0.0), pool(&[7]).shared(0.0), pool(&[3, 7]).shared(0.0), pool(&[7, 3]).shared(0.5)], [0, 7, 10, 10]);
        let many = pool(&[2; 22]);
        assert_eq!([many.shared(0.0), many.shared(0.5), many.shared(1.0)], [4, 23, 44]);
        let set = serde_json::Value::from("default=0.5 node-a=0.75");
        assert_eq!([memory_claim_share(Some(&set), "node-a"), memory_claim_share(Some(&set), "node-b"), memory_claim_share(None, "node-b")], [0.75, 0.5, 1.0]);
        for bad in ["node-a", "node-a=2", "node-a=x"] {
            assert!(validate_memory_claim_share(&serde_json::Value::from(bad)).is_err(), "{bad}");
        }
        assert!(validate_memory_claim_share(&serde_json::Value::from(0.5)).is_err());
    }
}

/// The memory a node can give a new RAM tmp (`bytes`), and the two figures it comes from: what the node has now, read there
/// (`available`), and what of that its running jobs and their RAM tmps may still take (`growing`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TmpRoom { pub bytes: u64, pub available: u64, pub growing: u64 }

impl NodeRunnerClaims {
    /// The most a new RAM tmp may take on `host` beside a job of `need_bytes`: the memory read free there less the floor, or what
    /// the jobs read on the compute slice leave of it when that is less, less that job's need and what the running ones may still
    /// take. A job in `shown` grows to what it has shown with the margin, a younger one to what its kind's runs held, with neither to
    /// its claim, and a RAM tmp to what it is held to: guesses few reach, so pooled. A job the node's reading does not show yet
    /// counts beside the pool, those together by `claim_share` as admission counts rests, since starts of one moment may all grow at once.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn tmp_room_bytes(&self, host: &str, exclude_key: &str, need_bytes: u64, live_free_bytes: u64, slice_budget_bytes: Option<u64>, floor_bytes: Option<u64>, shown: &crate::job_tmp::Shown) -> TmpRoom {
        // A light node holds each job to its cap: that is its claim to the end.
        let light = floor_bytes.is_some();
        let (_, floor, _, _) = self.admission_terms(host, exclude_key, need_bytes, slice_budget_bytes, floor_bytes);
        let (mut held, mut unread, mut guesses) = (0u64, ClaimPool::default(), ClaimPool::default());
        for (key, e) in self.memory_needs.iter().filter(|(key, e)| key.as_str() != exclude_key && e.host == host) {
            let used = self.memory_used.get(key).copied().unwrap_or(0);
            held = held.saturating_add(used);
            if !self.claims_on(host, key, e, light) { continue; }
            let claim = self.claim_whole(key, e, light);
            let rest = |top: u64| top.min(claim).saturating_sub(used);
            let peak = self.memory_peak.get(key).copied();
            match shown.peaks.get(key).filter(|_| !light).zip(peak) {
                Some((kind_peak, peak)) => guesses.add(rest((peak / 100).saturating_mul(shown.pct).max(*kind_peak))),
                None => {
                    let rest = rest(shown.kinds.get(key).filter(|_| !light).map_or(claim, |&kind| kind.max(peak.unwrap_or(0))));
                    if !light && self.covered.contains(key) { guesses.add(rest); } else { unread.add(rest); }
                }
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
        let growing = unread.shared(if light { 1.0 } else { self.claim_share }).saturating_add(guesses.charged());
        let past_floor = live_free_bytes.saturating_sub(floor);
        let (left, available) = match slice_budget_bytes.map(|b| b.saturating_sub(held)) {
            Some(slice) if slice < past_floor => (slice, slice),
            _ => (past_floor, live_free_bytes),
        };
        TmpRoom { bytes: left.saturating_sub(need_bytes).saturating_sub(growing), available, growing }
    }
}
