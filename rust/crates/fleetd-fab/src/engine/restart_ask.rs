//! What a restarted fabd asks its nodes of the attempts the last process ran, before it serves its first call
//! (`JobEngine::recover_orphans`). Every node is asked at once now, for as many attempts at a time as it takes
//! (`node.adopt_ssh_per_node`): a restart waits for its slowest node.

use super::{JobEngine, PersistedAttempt, PersistedStopTarget};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Mutex;

/// A job the last process left: its id, what to stop on its node, and the attempt to adopt instead if it still runs.
pub(super) type Plan = (String, Option<PersistedStopTarget>, Option<String>);

#[derive(Default)]
pub(super) struct Answers {
    /// Jobs whose attempt still runs or has ended with its exit code kept.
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
        let at_once = self.config.extra.get("node.adopt_ssh_per_node").and_then(super::Value::as_u64)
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
            if matches!(self.executor.probe_persisted_attempt(host, attempt, executor.as_deref()), Ok(PersistedAttempt::Alive | PersistedAttempt::Exited(_))) {
                told(&|a| { a.adopt.insert(job.clone()); });
                return;
            }
            told(&|a| a.failed_probes.push(job.clone()));
        }
        let stopped = keys.iter().all(|k| self.executor.cancel_persisted_attempt(host, k, executor.as_deref()).is_ok());
        told(&|a| { a.stop_confirmed.insert(job.clone(), stopped); });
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
