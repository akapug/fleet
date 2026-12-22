use super::{Charge, CpuCharge, Evidence, EvidenceSource};
use crate::store::{AttemptRecord, JobRecord, NodeRecord};

impl CpuCharge {
    /// The engine supplies fresh raw busy cores and live grants on this host, each with
    /// its guaranteed width in cores and the current attempt lookup, if available.
    pub(crate) fn from_live_grants<'a>(
        node: &NodeRecord,
        busy_cores: Option<f64>,
        grants: impl IntoIterator<Item = (&'a JobRecord, u32, Option<&'a AttemptRecord>)>,
    ) -> Self {
        let through = busy_cores.and_then(|_| crate::probe::idle_window_covered_at_ms(node));
        let (mut gross, mut covered, mut floor) = (0, 0, 0);
        for (job, minimum, attempt) in grants {
            let width = u64::from(job.allocated_cores) * 1000;
            gross += width;
            floor += u64::from(minimum) * 1000;
            // Coverage says the sample saw the start, not how much CPU the job used.
            // A resize changes the live width, not the attempt's original core count.
            if attempt.zip(through).is_some_and(|(a, at)| {
                a.started_ms < at
                    && a.job_id == job.job_id
                    && a.host == node.host
                    && job.assigned_host.as_ref() == Some(&node.host)
                    && job.current_attempt_id.as_ref() == Some(&a.attempt_id)
            }) {
                covered += width;
            }
        }
        let evidence = through.map_or_else(Evidence::unknown, |at| Evidence {
            source: EvidenceSource::Measured,
            covered_through_ms: Some(at),
            slot_or_attempt: None,
        });
        Self { grants: Charge::new(gross, covered, floor, evidence), busy_cores }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::{decide, release_at, BlockerKind, CpuTerms, DiskTerms, MemTerms, Resource, ShadowLedger};
    use crate::engine::DiskClaim;
    use crate::store::{JobState, NodeStatus};
    use serde_json::json;

    const GIB: u64 = 1 << 30;

    fn node() -> NodeRecord {
        let mut node: NodeRecord = serde_json::from_value(json!({
            "host":"n", "total_cores":32, "status":NodeStatus::Online, "labels":{},
            "last_seen_ms":110, "disk_total_bytes":0, "disk_used_bytes":0, "gc_runs":0,
            "measured_at_ms":110
        })).unwrap();
        node.extra.insert(crate::probe::IDLE_WINDOW_START_MS_KEY.into(), json!({"start_ms":100,"at_ms":110}));
        node
    }

    fn grant(id: &str, width: u32, start: u64) -> (JobRecord, AttemptRecord) {
        let attempt_id = format!("{id}-1");
        let job = serde_json::from_value(json!({
            "job_id":id, "project":"p", "repo":"r", "submitted_by":"s", "command":[], "env":{},
            "state":JobState::Running, "min_cores":1, "max_cores":16, "allocated_cores":width,
            "strict":false, "exclude_hosts":[], "land_priority":false, "assigned_host":"n",
            "current_attempt_id":attempt_id, "attempt_count":1, "artifacts":[], "created_ms":1, "updated_ms":2
        })).unwrap();
        let attempt = AttemptRecord {
            attempt_id, job_id: id.into(), attempt_num: 1, host: "n".into(), cores: 16,
            state: JobState::Running, exit_code: None, reason: None, log_path: None,
            started_ms: start, finished_ms: None, extra: Default::default(),
        };
        (job, attempt)
    }

    #[test]
    fn mixed_starts_cover_only_grants_before_probe_launch() {
        let (old, a) = grant("old", 5, 99);
        let (equal, b) = grant("equal", 3, 100);
        let (late, c) = grant("late", 2, 101);
        let cpu = CpuCharge::from_live_grants(&node(), Some(0.125), [
            (&old, 3, Some(&a)), (&equal, 1, Some(&b)), (&late, 2, Some(&c)),
        ]);
        assert_eq!(cpu.busy_cores, Some(0.125));
        let g = cpu.grants;
        assert_eq!((g.gross(), g.covered(), g.unpaid(), g.guaranteed_min()), (10000, 5000, 5000, 6000));
        assert_eq!(g.evidence, Evidence { source: EvidenceSource::Measured, covered_through_ms: Some(100), slot_or_attempt: None });
    }

    #[test]
    fn only_the_bound_attempt_can_cover_a_grant() {
        let (job, a) = grant("live", 4, 99);
        for attempt in [None, Some(AttemptRecord { host: "other".into(), ..a.clone() }),
            Some(AttemptRecord { job_id: "other".into(), ..a.clone() }),
            Some(AttemptRecord { attempt_id: "previous".into(), ..a.clone() })] {
            let cpu = CpuCharge::from_live_grants(&node(), Some(8.0), [(&job, 2, attempt.as_ref())]);
            assert_eq!(cpu.grants.unpaid(), 4000, "{attempt:?}");
        }
    }

    #[test]
    fn joint_replay_counts_every_resource_once_even_without_examples() {
        let (job, attempt) = grant("running", 6, 99);
        // No fresh busy sample: a prior start cannot pay for any grant. The host also
        // cannot preserve the guaranteed four cores beside the new job's two.
        let cpu = CpuTerms {
            charge: CpuCharge::from_live_grants(&node(), None, [(&job, 4, Some(&attempt))]),
            min_cores: 2, room_seen: 8.0, schedulable: 5, grants_counted: false,
        };
        let mem = MemTerms { need: 24 * GIB, source: EvidenceSource::Declared, live_free: None,
            floor: 8 * GIB, free_need: 32 * GIB, over_slice: false, claims_whole: 0, slice_budget: None };
        let disk = DiskTerms {
            claim: DiskClaim { claim: 54 * GIB, high_water: None, slot_now: None, unpaid: 54 * GIB },
            source: EvidenceSource::Learned, slot: None, free: None, unread: true, others: 0,
            keep: 0, placement_floor: 0, reserve: 0, pin_hold: 0, warm_beside: None,
        };
        let d = decide("waiting", "n", 7, Some(&cpu), Some(&mem), Some(&disk), &|r, k, deficit| {
            assert_eq!((r, k, deficit), (Resource::Cpu, BlockerKind::GuaranteeBroken, 1000));
            Some(40_110)
        });
        assert_eq!(d.blockers().len(), 4);
        assert_eq!(d.clears_at_ms(), None, "a forecast cannot supply a missing reading");
        for limit in [0, 1] {
            let mut ledger = ShadowLedger::new(limit);
            ledger.record(true, &d);
            ledger.record(true, &d);
            let doc = ledger.doc();
            assert_eq!(doc["counts"], json!({
                "live_admits_decision_blocks.cpu": 2,
                "live_admits_decision_blocks.memory": 2,
                "live_admits_decision_blocks.disk": 2,
            }));
            for class in doc["counts"].as_object().unwrap().keys() {
                let examples = doc["examples"][class].as_array().unwrap();
                assert_eq!(examples.len(), limit);
                if limit > 0 { assert_eq!(examples[0], json!(d)); }
            }
        }
    }

    #[test]
    fn joint_replay_admits_only_after_all_three_resources_fit() {
        // A probe launched at 100 and returned at 110. Only the second grant is still
        // unpaid. A 40 s release is a forecast, not room to start the waiting job.
        let (old, a) = grant("old", 6, 99);
        let (new, b) = grant("new", 3, 101);
        let cpu = CpuTerms {
            charge: CpuCharge::from_live_grants(&node(), Some(4.25), [(&old, 4, Some(&a)), (&new, 2, Some(&b))]),
            min_cores: 2, room_seen: 4.75, schedulable: 8, grants_counted: false,
        };
        let mem = MemTerms { need: 24 * GIB, source: EvidenceSource::Declared, live_free: Some(28 * GIB),
            floor: 8 * GIB, free_need: 32 * GIB, over_slice: false, claims_whole: 0, slice_budget: None };
        // The running lease already holds its slot; only its remaining 3 GiB count here.
        // Slot 1 nets the waiting job from 54 to 4 GiB. Never deduct it again from free.
        let disk = DiskTerms {
            claim: DiskClaim { claim: 54 * GIB, high_water: None, slot_now: Some(51 * GIB), unpaid: 4 * GIB },
            source: EvidenceSource::WarmReuse, slot: Some("slot 1".into()), free: Some(16 * GIB), unread: false,
            others: 3 * GIB, keep: 11 * GIB, placement_floor: 0, reserve: 0, pin_hold: 0, warm_beside: None,
        };
        let waiting = decide("waiting", "n", 8, Some(&cpu), Some(&mem), Some(&disk), &|r, kind, deficit| {
            assert_eq!(kind, BlockerKind::Short);
            let releases = match r {
                Resource::Cpu => vec![(40_110, 3000)],
                Resource::Memory => vec![(60_110, 4 * GIB)],
                Resource::Disk => vec![(50_110, 3 * GIB)],
            };
            release_at(deficit, releases)
        });
        assert!(!waiting.admit());
        assert_eq!(waiting.clears_at_ms(), Some(60_110));
        let blocked: Vec<_> = waiting.blockers().iter().map(|b| (b.resource, b.need, b.have, b.release_at_ms)).collect();
        assert_eq!(blocked, [
            (Resource::Cpu, 5000, 4000, Some(40_110)),
            (Resource::Memory, 32 * GIB, 28 * GIB, Some(60_110)),
            (Resource::Disk, 18 * GIB, 16 * GIB, Some(50_110)),
        ]);
        // A new snapshot now fits at the exact limits, not on a timer or a proposed resize.
        let cpu = CpuTerms { room_seen: 5.0, ..cpu };
        let mem = MemTerms { live_free: Some(32 * GIB), ..mem };
        let disk = DiskTerms { free: Some(18 * GIB), ..disk };
        let fits = decide("waiting", "n", 9, Some(&cpu), Some(&mem), Some(&disk), &|_, _, _| panic!("no deficit"));
        assert!(fits.admit());
        assert_eq!(fits.snapshot_seq, 9);
        let g = fits.cpu.unwrap().grants;
        assert_eq!((g.gross(), g.covered(), g.unpaid(), g.guaranteed_min()), (9000, 6000, 3000, 6000));
        let k = fits.disk.unwrap().charge;
        assert_eq!((k.gross(), k.covered(), k.unpaid()), (54 * GIB, 50 * GIB, 4 * GIB));
        assert_eq!(k.evidence.slot_or_attempt.as_deref(), Some("slot 1"));
    }

    #[test]
    fn unknown_busy_or_time_leaves_grant_unpaid_and_floor_intact() {
        let (job, a) = grant("live", 4, 99);
        for (node, busy) in [(node(), None), (NodeRecord { measured_at_ms: None, ..node() }, Some(0.0))] {
            let cpu = CpuCharge::from_live_grants(&node, busy, [(&job, 3, Some(&a))]);
            assert_eq!(cpu.busy_cores, busy);
            assert_eq!(cpu.grants, Charge::new(4000, 0, 3000, Evidence::unknown()));
        }
    }
}
