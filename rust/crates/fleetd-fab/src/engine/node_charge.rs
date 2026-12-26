//! What a node's running jobs are charged of its hot disk together, for placement and for the refusal that says it.

use super::*;

/// What the jobs of one node are charged together (`CLAIM_POOLED`).
#[derive(Default)]
struct DiskPool { sum: u64, most: u64, squares: f64 }

impl DiskPool {
    fn add(&mut self, bytes: u64) {
        (self.sum, self.most, self.squares) = (self.sum.saturating_add(bytes), self.most.max(bytes), self.squares + (bytes as f64).powi(2));
    }
    fn charged(&self, pooled: bool) -> u64 {
        if !pooled { return self.sum; }
        let rest = (self.squares - (self.most as f64).powi(2)).max(0.0).sqrt().ceil() as u64;
        self.most.saturating_add(rest).min(self.sum)
    }
}

impl JobEngine {
    fn pools_claims(&self, snap: &StoreSnapshot) -> bool {
        self.live_setting(snap, CLAIM_POOLED).and_then(Value::as_bool).unwrap_or(DEFAULT_CLAIM_POOLED)
    }

    /// What a node keeps free for one of its jobs that still writes all it was placed on after quiet readings: the most
    /// any one of them gave up, no more than node.expected_disk_gb.
    pub(super) fn kept_for_one(&self, given_up: u64) -> u64 { given_up.min(self.expected_disk_bytes()) }

    /// `volume`: only the jobs whose rooms that volume of the node holds (ScratchVolume::of); the two are never summed.
    pub(super) fn disk_claims_summary(&self, store: &dyn FabStore, host: &str, exclude_key: &str, now: u64, volume: ScratchVolume) -> (u64, u64, usize) {
        let dp = self.disk_policy.lock().map(|g| g.clone()).unwrap_or_else(|_| self.config.disk_policy.clone());
        if !dp.disk_claims {
            return (0, 0, 0);
        }
        let (mut total, mut reserve, mut claimers, mut given_up) = (DiskPool::default(), 0u64, 0usize, 0u64);
        let snap = store.snapshot();
        // Hot-store slot_now readings belong strictly to the hot tier; never credit them against overflow volume claims.
        let slot_now = (volume == ScratchVolume::Hot).then(|| self.slot_now_on(snap, host)).flatten();
        let raise = if self.live_setting(snap, MEASURED_CLAIM).and_then(Value::as_bool).unwrap_or(DEFAULT_MEASURED_CLAIM) { self.expected_disk_bytes() } else { 0 };
        let live = self.live_job_ids(snap);
        for job in live.iter(snap) {
            if job.assigned_host.as_deref() != Some(host) || job.job_id == exclude_key { continue; }
            // A spilled land gate's room is the overflow volume's claim; its warm slot's refill in place is the hot store's.
            let (unpaid, whole) = if ScratchVolume::of(job) == volume { let c = self.charged_disk(snap, job, slot_now.as_ref(), now); given_up = given_up.max(c.given_up); (c.unpaid, c.claim) }
                else if volume == ScratchVolume::Hot { let c = ScratchVolume::hot_claim(job, slot_now.as_ref(), raise); (c, c) } else { continue };
            if unpaid > 0 {
                claimers += 1;
            }
            total.add(unpaid);
            // Whole, what it wrote included: that came out of the reserve. Taking only the unpaid part off it grew the reserve
            // back as the job wrote, beside a free space that already lacked those bytes.
            if self.serves_first(job) {
                reserve = reserve.saturating_add(whole);
            }
        }
        (total.charged(self.pools_claims(snap)).saturating_add(self.kept_for_one(given_up)), reserve, claimers)
    }

    /// A refusal for disk with every figure it was judged on (`placement_disk`), and what its sentence says of the claims.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_disk_refusal(&self, store: &dyn FabStore, host: &str, free_bytes: u64, needs: &PlacementNeeds<'_>, keep_bytes: u64, min_free_gb: u64, dp: &compiler_use::DiskClaimPolicy, now: u64) -> (Value, String) {
        let cap = self.config.disk_refusal_claims_max;
        let (mut gross, mut pool, mut read, mut unread, mut given_up, mut wrote) = (0u64, DiskPool::default(), 0u64, 0u64, 0u64, 0u64);
        let mut sources: BTreeMap<String, u64> = BTreeMap::new();
        let mut claims: Vec<Value> = Vec::new();
        let snap = store.snapshot();
        let slot_now = self.slot_now_on(snap, host);
        let live = self.live_job_ids(snap);
        for job in live.iter(snap) {
            if job.assigned_host.as_deref() != Some(host) || job.job_id == needs.exclude_key || ScratchVolume::of(job) != ScratchVolume::Hot { continue; }
            let c = self.charged_disk(snap, job, slot_now.as_ref(), now);
            let g = c.claim;
            gross = gross.saturating_add(g);
            pool.add(c.unpaid);
            given_up = given_up.max(c.given_up);
            // What it was last read to hold: the reading unpaid_disk credits when fresh, beside its claim.
            let reading = job.extra.get("disk_reading").and_then(|v| serde_json::from_value::<DiskReading>(v.clone()).ok())
                .filter(|r| job.current_attempt_id.as_deref() == Some(r.attempt.as_str()));
            let written = reading.as_ref().map(|r| r.obs.total());
            let age_s = reading.as_ref().map(|r| now.saturating_sub(r.at_ms) / 1000);
            if written.is_some() { read += 1 } else { unread += 1 }
            let src = if c.slot_now.is_some() { "warm slot as leased, held now" } else if g != job.scratch_bytes && !job.extra.contains_key(SLOT_LEASE_KEY) { "measured attempt peak" } else { job.extra.get("disk_claim_source").and_then(Value::as_str).unwrap_or("ask (not placed by this fabd)") }.to_owned();
            *sources.entry(src.clone()).or_insert(0) += 1;
            let kind = job.extra.get("kind").and_then(Value::as_str).unwrap_or("default");
            let cmd = job.command.join(" ");
            let cmd_trim: String = cmd.chars().take(120).collect();
            wrote = wrote.saturating_add(reading.as_ref().map_or(0, |r| r.obs.room_bytes.saturating_add(r.obs.target_bytes.unwrap_or(0).saturating_sub(r.obs.lease_bytes.unwrap_or(0)))));
            claims.push(json!({ "key": job.job_id, "job_id": job.job_id, "kind": kind, "command": cmd_trim, "source": src, "claim_bytes": g, "unpaid_bytes": c.unpaid, "prior_bytes": job.scratch_bytes, "written_bytes": written, "written_age_s": age_s, "high_water_bytes": c.high_water, "slot_now_bytes": c.slot_now }));
        }
        let held = claims.len();
        let claims_cut = held.saturating_sub(cap);
        claims.truncate(cap);
        let need_source = if let Some(fam) = needs.scratch_family { format!("family p90 {fam}") } else if needs.scratch_need > needs.scratch_ask { "kind end use".to_owned() } else { "ask".to_owned() };
        // Claims off (placement.disk_claims): admission charges none of them (disk_claims_summary), so neither does its
        // refusal, which still names every holder and what it claims.
        let for_one = if dp.disk_claims { self.kept_for_one(given_up) } else { 0 };
        let unpaid = if dp.disk_claims { pool.charged(self.pools_claims(snap)).saturating_add(for_one) } else { 0 };
        let mut src_note = if !dp.disk_claims || sources.is_empty() { String::new() } else {
            let s: Vec<String> = sources.iter().map(|(k, v)| format!("{v} {k}")).collect();
            format!("; claimed on {}", s.join(", "))
        };
        if dp.disk_claims && gross > unpaid {
            src_note.push_str(&format!("; {} MB of those claims already written, past their kinds' p90 or not all to come at once, not charged (placement.disk_claim_credits_written, {CLAIM_POOLED})", (gross - unpaid) / compiler_use::MIB));
        }
        let credit = self.live_setting(snap, CREDITS_WRITTEN).and_then(Value::as_bool).unwrap_or(DEFAULT_CREDITS_WRITTEN);
        // What must be free for the job to start here; the land reserve's refusal, whose bar is higher, writes its own.
        let floor_bytes = if needs.meets_floor_on(host) { min_free_gb.saturating_add(dp.expected_disk_gb).saturating_mul(crate::BYTES_PER_GIB) } else { 0 };
        let required = needs.scratch_need.saturating_add(keep_bytes).saturating_add(unpaid).max(floor_bytes);
        let rec = json!({
            "host": host, "free_bytes": free_bytes, "required_bytes": required, "need_bytes": needs.scratch_need, "ask_bytes": needs.scratch_ask,
            "need_source": need_source, "warm_slot": needs.warm_on(host).map(|w| json!({ "slot": w.slot, "held_bytes": w.held })), "keep_bytes": keep_bytes, "min_free_gb": min_free_gb,
            "admission_reserve_bytes": dp.admission_reserve_bytes, "claimed_gross_bytes": gross,
            // claims_written: the loaded setting, which the release fence reads and nothing nets by; written_credit: whether
            // placement charges each claim less what its job wrote (placement.disk_claim_credits_written, unpaid_disk).
            "claimed_unpaid_bytes": unpaid, "claimed_written_bytes": wrote, "kept_for_one_bytes": for_one, "claims_written": dp.disk_claims_written, "written_credit": credit,
            "held": held, "readings": { "read": read, "unread": unread },
            "sources": sources, "claims": claims, "claims_cut": claims_cut,
        });
        (rec, src_note)
    }
}
