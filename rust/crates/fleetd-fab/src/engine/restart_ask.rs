//! What a restarted fabd asks its nodes of the attempts the last process ran, before it serves its first call
//! (`JobEngine::recover_orphans`). Every node is asked at once now, for as many attempts at a time as it takes
//! (`node.adopt_ssh_per_node`): a restart waits for its slowest node.

use super::{stop_was_unconfirmed, JobEngine, JobState, PersistedAttempt, PersistedStopTarget, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Mutex;

/// A job the last process left: its id, what to stop on its node, and the attempt to adopt instead if it still runs.
pub(super) type Plan = (String, Option<PersistedStopTarget>, Option<String>);

#[derive(Default)]
pub(super) struct Answers {
    /// Jobs whose attempt still runs, has ended with its exit code kept, or is on a node that gave no answer.
    pub adopt: BTreeSet<String>,
    /// For each other job on a node, whether the node confirmed that nothing of it runs.
    pub stop_confirmed: BTreeMap<String, bool>,
    pub failed_probes: Vec<String>,
}

impl JobEngine {
    pub(super) fn ask_nodes(&self, plans: &[Plan]) -> Answers {
        let mut nodes: BTreeMap<&str, VecDeque<&Plan>> = BTreeMap::new();
        for plan in plans {
            if let Some((host, ..)) = &plan.1 { nodes.entry(host).or_default().push_back(plan); }
        }
        let at_once = self.config.extra.get("node.adopt_ssh_per_node").and_then(Value::as_u64)
            .unwrap_or(crate::node_runner::DEFAULT_ADOPT_SSH_PER_NODE).max(1);
        let answers = Mutex::new(Answers::default());
        std::thread::scope(|scope| {
            for queue in nodes.into_values() {
                let askers = u64::try_from(queue.len()).unwrap_or(u64::MAX).min(at_once);
                let queue = std::sync::Arc::new(Mutex::new(queue));
                for _ in 0..askers {
                    let (answers, own) = (&answers, std::sync::Arc::clone(&queue));
                    let ask = move || while let Some(plan) = own.lock().ok().and_then(|mut q| q.pop_front()) { self.ask_node(plan, answers); };
                    // No thread to be had: this one asks, one after the other.
                    if std::thread::Builder::new().name("fabd-restart-ask".into()).spawn_scoped(scope, ask.clone()).is_err() { ask(); }
                }
            }
        });
        let mut answers = answers.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
        answers.failed_probes.sort();
        answers
    }

    fn ask_node(&self, (job, target, adoptable): &Plan, answers: &Mutex<Answers>) {
        let Some((host, keys, executor)) = target else { return };
        let told = |note: &dyn Fn(&mut Answers)| note(&mut answers.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        if let Some(attempt) = adoptable {
            match self.executor.probe_persisted_attempt(host, attempt, executor.as_deref()) {
                Ok(PersistedAttempt::Alive | PersistedAttempt::Exited(_)) | Err(crate::FabError { code: crate::ErrorCode::Unavailable, .. }) => {
                    told(&|a| { a.adopt.insert(job.clone()); });
                    return;
                }
                _ => {}
            }
            told(&|a| a.failed_probes.push(job.clone()));
        }
        let stopped = keys.iter().all(|k| self.executor.cancel_persisted_attempt(host, k, executor.as_deref()).is_ok());
        told(&|a| { a.stop_confirmed.insert(job.clone(), stopped); });
    }

    /// `host` has answered its probe. What it left open while it was silent (`stop_unconfirmed`) is settled by the road
    /// every lost run takes (`Executor::adopt_attempt`): one that goes on is taken over, one that ended gives its exit,
    /// and one that is gone, as after a reboot, goes back to the queue. A cancel asked meanwhile ends.
    pub fn settle_silent(&self, host: &str) {
        if self.is_draining() { return; }
        let (mut lost, mut cancelled, mut changed) = (Vec::new(), Vec::new(), Vec::new());
        {
            let Ok(guard) = self.lock_store() else { return };
            let snap = guard.snapshot();
            let boot = snap.nodes.get(host).and_then(crate::probe::boot_id_of).filter(|b| !b.trim().is_empty());
            for job in self.live_job_ids(snap).iter(snap) {
                if job.assigned_host.as_deref() != Some(host) { continue; }
                let Some(attempt) = job.current_attempt_id.clone() else { continue };
                // A run its node knows by another key too is not taken over (`reconcile_jobs` asks for that one, and stops it).
                if self.persisted_stop_target(snap, job).is_none_or(|(_, keys, _)| keys != [attempt.as_str()]) { continue; }
                if matches!(job.state, JobState::Running | JobState::CancelRequested) {
                    if let Some(now) = &boot {
                        let start = snap.attempts.get(&attempt).filter(|a| a.host == host && a.job_id == job.job_id)
                            .and_then(|a| a.extra.get("contention")).and_then(|c| c.get("node_boot_id")).and_then(Value::as_str);
                        if start.is_some_and(|old| !old.trim().is_empty() && old != now) {
                            changed.push((job.job_id.clone(), attempt.clone(), now.clone()));
                        }
                    }
                }
                if !stop_was_unconfirmed(job) || self.attempts_in_flight.lock().map_or(true, |set| set.contains(&attempt)) { continue; }
                match job.state {
                    JobState::Unknown => lost.push((job.job_id.clone(), Some(attempt), host.to_owned())),
                    JobState::CancelRequested => cancelled.push(job.job_id.clone()),
                    _ => {}
                }
            }
        }
        // A stuck SSH session can outlive the computer. Do not adopt beside it: prove the
        // remote launch was on another boot, then fence its callback in the same commit.
        for (id, attempt, boot) in changed {
            if self.executor.lost_to_reboot(host, &attempt, &boot) {
                if let Err(e) = self.settle_reboot(host, &id, &attempt, &boot) { eprintln!("fabd: {host}: cannot settle {id} after reboot: {e}"); }
            }
        }
        if lost.is_empty() && cancelled.is_empty() { return; }
        eprintln!("fabd: {host} answers again: asked for the runs of {:?}, and to stop those of {cancelled:?}", lost.iter().map(|(id, ..)| id).collect::<Vec<_>>());
        if let Err(e) = self.adopt_lost(lost) { eprintln!("fabd: {host}: its runs stay UNKNOWN until its next answer: {e}"); }
        for id in cancelled {
            if let Err(e) = self.cancel_job(&id) { eprintln!("fabd: {host}: {id} is not stopped yet: {e}"); }
        }
    }

    fn settle_reboot(&self, host: &str, id: &str, attempt: &str, boot: &str) -> Result<(), crate::FabError> {
        let mut guard = self.lock_store()?;
        let snap = guard.snapshot();
        if self.is_draining() || snap.nodes.get(host).and_then(crate::probe::boot_id_of).as_deref() != Some(boot)
            || !snap.jobs.get(id).is_some_and(|j| matches!(j.state, JobState::Running | JobState::CancelRequested)
                && j.current_attempt_id.as_deref() == Some(attempt) && j.assigned_host.as_deref() == Some(host)) { return Ok(()); }
        let ts = super::now_ms();
        Self::close_lost_run(guard.snapshot_mut(), id, attempt, host, false, "node rebooted", &self.config, ts);
        Self::end_differing_incremental(guard.snapshot_mut(), id, &self.config);
        crate::fabtest_trial::finish(guard.snapshot_mut(), id, &self.config);
        self.sync_active_job(guard.snapshot(), id, false);
        Self::advance_bookings(guard.snapshot_mut(), &self.active_jobs, &self.freed_hosts, ts, &self.config);
        self.commit_store(guard.as_mut())?;
        self.unplace_job_claims(id);
        if let Ok(mut quiet) = self.job_quiet.lock() { quiet.remove(attempt); }
        self.dispatch_wake.ring();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::active_job_index_tests::{make_job, make_node, test_config, MemStore};
    use super::super::{ExecutionOutput, ExecutionRequest, Executor, FabStore, JobEngine, JobState, PersistedAttempt, StoreSnapshot};
    use super::*;
    use crate::FabError;
    use std::sync::{atomic::AtomicBool, Arc, Condvar};
    use std::time::Duration;

    const NODES: [&str; 3] = ["node-a", "node-b", "node-c"];

    /// Each node's answer comes only once every node has been asked.
    #[derive(Default)]
    struct TogetherOnly { asked: Mutex<(BTreeSet<String>, bool)>, more: Condvar }

    impl Executor for TogetherOnly {
        fn execute(&self, _: &ExecutionRequest) -> Result<ExecutionOutput, FabError> { Err(FabError::internal("nothing is launched here")) }
        fn cancel_attempt(&self, _: &str) -> Result<bool, FabError> { Ok(false) }
        fn resize_attempt(&self, _: &str, cores: u32) -> Result<u32, FabError> { Ok(cores) }
        fn probe_persisted_attempt(&self, host: &str, _: &str, _: Option<&str>) -> Result<PersistedAttempt, FabError> {
            let mut asked = self.asked.lock().unwrap();
            asked.0.insert(host.to_owned());
            self.more.notify_all();
            let (mut asked, _) = self.more.wait_timeout_while(asked, Duration::from_secs(10), |a| a.0.len() < NODES.len() && !a.1).unwrap();
            if asked.0.len() == NODES.len() { return Ok(PersistedAttempt::Alive); }
            asked.1 = true;
            Err(FabError::internal(format!("{host} was asked while the others waited")))
        }
    }

    #[test]
    fn a_restart_asks_every_node_at_once() {
        let mut snap = StoreSnapshot::new("dom", 1, "inst".to_owned());
        for host in NODES {
            snap.nodes.insert(host.into(), make_node(host, 64));
            for n in 0..6 { let id = format!("{host}-{n}"); snap.jobs.insert(id.clone(), make_job(&id, "p", "alice", JobState::Running, Some(host), 1)); }
        }
        let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::new(AtomicBool::new(false))))));
        let engine = JobEngine::new(test_config("restart-ask"), store, Arc::new(TogetherOnly::default()));
        let report = engine.recover_orphans().unwrap();
        assert_eq!((report["pending_adoption"].as_array().unwrap().len(), &report["unconfirmed_probes"]), (18, &serde_json::json!([])), "{report}");
    }
}
