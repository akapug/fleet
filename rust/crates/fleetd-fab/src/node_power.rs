//! The daemon's node power owner: gen3's monitor `power` round (fabd/node_lifecycle.py `autosleep_round`, wired at
//! fabd/server.py:294 and run by fabd/engine.py `_monitor_loop`) and its autowake (fabd/executors.py `_want_awake`,
//! asked by `place` for a queued job no awake node took and by `check_wants` for a `fab want`), over the engine store
//! and the node runner. The decisions are node_lifecycle's; this module gives them the daemon's facts.
//!
//! - The transition hold is a `node-power:` row in the engine store's `node_holds` (`StoreHolds`), the table dispatch
//!   reads, so a sleeping node takes no work (gen3 `admission_held`), and a booking or maintenance hold keeps a node on.
//! - A node is dark when its last probe found it down (`up` false), when it is quarantined, or when this fabd put it to
//!   sleep; it is placeable again once ssh reads its boot id after a wake (gen3 `_wait_up` `probe_note(node, True)`) or a
//!   probe finds it up.
//! - The round runs on its own thread (`fabd-power`), never `fabd-dispatch`; no store lock is held across ssh or a
//!   provider. Each wake runs on its own `fabd-autowake` thread, as gen3's did.

use crate::engine::JobEngine;
use crate::node_lifecycle::{
    live_wants, power_unsafe, wait_up, wake_argv, wake_node, want_awake, LifecycleHost, NodeAwakeState, NodeInventoryEntry,
    NodeLifecycleController, NodeLifecyclePolicy, NodeProbeSample, PowerBinding, PowerHolds, PowerState, PowerTransport,
    PowerTransportError, PowerUnsafe, ProviderOutput, WakeCandidate, WakeLedger, WorkCensusJob,
};
use crate::node_runner::{NodeRunner, SshCallOpts};
use crate::requirements::{self, Evidence};
use crate::store::{FabStore, JobRecord, NodeHold, NodeRecord, NodeStatus, StoreSnapshot};
use crate::{now_ms, FabConfig, FabError};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// How often the power round runs. gen3 ran it on each monitor round (`monitor.poll_s`, 5 s) over probes its node cache
/// kept; here each round reads a quiet autowake node over ssh, so it runs every 30 s, well inside `autowake_after_s`
/// (180 s) and `autosleep_idle_s` (3600 s).
pub const POWER_ROUND_S: u64 = 30;

/// A fresh capacity read (gen3 `node_lifecycle.capacity`: the boot id, the online CPUs and the 1-minute load).
pub const PROBE_SH: &str = "cat /proc/sys/kernel/random/boot_id && getconf _NPROCESSORS_ONLN && cut -d' ' -f1 /proc/loadavg\n";

type Store = Arc<Mutex<Box<dyn FabStore>>>;

fn lock(store: &Store) -> Result<std::sync::MutexGuard<'_, Box<dyn FabStore>>, FabError> {
    store.lock().map_err(|_| FabError::internal("store lock poisoned"))
}
fn lock_unsafe(store: &Store) -> Result<std::sync::MutexGuard<'_, Box<dyn FabStore>>, PowerUnsafe> {
    lock(store).map_err(|e| PowerUnsafe::new(e.message))
}
fn epoch_ms(epoch_s: i64) -> u64 { u64::try_from(epoch_s).unwrap_or(0).saturating_mul(1000) }
fn now_epoch_s() -> i64 { i64::try_from(now_ms() / 1000).unwrap_or(0) }
fn on_executor(node: &NodeRecord, executor: &str) -> bool { node.executor.as_deref() == Some(executor) }
fn is_down_or_maint(node: &NodeRecord) -> bool { matches!(node.status, NodeStatus::Down | NodeStatus::Maintenance) }
fn job_wait_ms(job: &JobRecord) -> u64 { if job.queued_ms > 0 { job.queued_ms } else { job.created_ms } }

/// The node's hold or booking in force at `now` (ms): gen3 `runner.holds()` reads both from `node_holds`.
fn held_at(snap: &StoreSnapshot, host: &str, now: u64) -> bool {
    snap.node_holds.get(host).is_some_and(|h| h.expires_ms.is_none_or(|e| e > now))
        || snap.bookings.get(host).is_some_and(|b| b.is_live_at(now))
}

/// The `node-power:` transition hold on the engine store's `node_holds`. Its holder is empty, as gen3's row reads back
/// (sqlite_store gen3_hold), so no submitter's work passes it; it has no end until `node.up` or a confirmed OFF.
pub struct StoreHolds { store: Store }

impl StoreHolds {
    pub fn new(store: Store) -> Self { Self { store } }
}

impl PowerHolds for StoreHolds {
    fn is_admission_held(&self, _executor_id: &str, node_id: &str, now_s: i64) -> Result<bool, FabError> {
        Ok(held_at(lock(&self.store)?.snapshot(), node_id, epoch_ms(now_s)))
    }

    fn acquire_power_hold(&self, executor_id: &str, node_id: &str, token: &str, now_s: i64) -> Result<(), PowerUnsafe> {
        let mut guard = lock_unsafe(&self.store)?;
        if held_at(guard.snapshot(), node_id, epoch_ms(now_s)) {
            return Err(PowerUnsafe::new("node is held; verify readiness with node.up before another transition"));
        }
        guard.snapshot_mut().node_holds.insert(node_id.to_owned(), NodeHold {
            host: node_id.to_owned(), holder: String::new(), reason: token.to_owned(), created_ms: now_ms(), expires_ms: None,
            extra: BTreeMap::from([("executor".to_owned(), json!(executor_id))]),
        });
        guard.commit().map_err(|e| PowerUnsafe::new(format!("transition hold not recorded: {}", e.message)))
    }

    fn verify_power_hold(&self, _executor_id: &str, node_id: &str, token: &str) -> Result<(), PowerUnsafe> {
        match lock_unsafe(&self.store)?.snapshot().node_holds.get(node_id) {
            Some(h) if h.reason == token => Ok(()),
            _ => Err(PowerUnsafe::new("transition hold custody changed")),
        }
    }

    fn release_power_hold_exact(&self, _executor_id: &str, node_id: &str, token: &str) -> Result<bool, PowerUnsafe> {
        let mut guard = lock_unsafe(&self.store)?;
        if !guard.snapshot().node_holds.get(node_id).is_some_and(|h| h.reason == token) { return Ok(false); }
        guard.snapshot_mut().node_holds.remove(node_id);
        guard.commit().map_err(|e| PowerUnsafe::new(format!("transition hold release not recorded: {}", e.message)))?;
        Ok(true)
    }

    fn hold_reason(&self, _executor_id: &str, node_id: &str) -> Result<Option<String>, FabError> {
        Ok(lock(&self.store)?.snapshot().node_holds.get(node_id).map(|h| h.reason.clone()))
    }
}

/// The real transport: power providers as processes (`run_provider_process`), node reads over the node runner's ssh.
pub struct RunnerTransport { runner: Arc<NodeRunner>, timeout: Duration }
impl RunnerTransport {
    pub fn new(runner: Arc<NodeRunner>, timeout_s: u64) -> Self { Self { runner, timeout: fleetd_infra::time::safe_duration_secs(timeout_s.max(1) as f64) } }
}
impl PowerTransport for RunnerTransport {
    fn run_provider(&self, argv: &[String], node: &str, timeout_s: u64) -> Result<ProviderOutput, PowerUnsafe> {
        crate::node_lifecycle::run_provider_process(argv, node, timeout_s)
    }
    fn ssh_exec(&self, node: &str, script: &str) -> Result<ProviderOutput, PowerTransportError> {
        let out = self.runner.ssh(node, script, &[], SshCallOpts { timeout: Some(self.timeout), ..SshCallOpts::default() })
            .map_err(|e| PowerTransportError::NodeUnreachable(e.message))?;
        Ok(ProviderOutput { exit_code: out.rc, stdout: out.stdout })
    }
}

fn cap<'a>(node: &'a NodeRecord, key: &str) -> Option<&'a Value> {
    node.extra.get(key).or_else(|| node.extra.get("capabilities").and_then(|c| c.get(key)))
}
fn cap_on(node: &NodeRecord, key: &str) -> bool {
    match cap(node, key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        _ => false,
    }
}
/// Whether autosleep may turn `node` off once it is quiet: the inventory lets fab wake it (`autowake`) and
/// `node.autosleep_enabled` is on, the two tests `autosleep_round` starts from. Placement keeps such a node free to
/// drain (placement.pack_sleepable_last).
pub(crate) fn can_autosleep(node: &NodeRecord, policy: &NodeLifecyclePolicy) -> bool {
    policy.autosleep_enabled && cap_on(node, "autowake")
}
fn cap_secs(node: &NodeRecord, key: &str) -> Option<f64> {
    cap(node, key).and_then(Value::as_f64).filter(|f| f.is_finite())
}

/// The nodes of `executor` that could ever take `job` (gen3 `NodeRunner.candidates`): not excluded for it, its pinned
/// host if it names one, else a node that takes unpinned work, with the threads it asks and every facility it requires
/// that the node does not lack. A dark node's facilities stay unknown until it is probed, so unknown is no refusal.
pub fn candidates<'a>(snap: &'a StoreSnapshot, job: &JobRecord, executor: &str) -> Vec<&'a NodeRecord> {
    let requires = requirements::recorded(&job.extra);
    snap.nodes.values()
        .filter(|n| on_executor(n, executor))
        .filter(|n| !job.exclude_hosts.iter().any(|h| h == &n.host))
        .filter(|n| match job.pin_host.as_deref() { Some(pin) => pin == n.host, None => JobEngine::node_auto_place(n) })
        .filter(|n| n.total_cores == 0 || n.total_cores >= job.min_cores)
        .filter(|n| requires.iter().all(|r| requirements::evidence(n, r) != Evidence::Unsupported))
        .collect()
}

/// The daemon as node_lifecycle sees it for one executor (`LifecycleHost`), for the power round or for one caller's
/// `fab sleep`, `fab down` or `fab up`.
struct PowerHost<'a> {
    owner: &'a NodePower, executor: &'a str, binding: &'a PowerBinding,
    /// The principal the server already authorized for `node.power` (gen3 `Server._operator`); None for the round.
    caller: Option<&'a str>,
}

impl PowerTransport for PowerHost<'_> {
    fn run_provider(&self, argv: &[String], node: &str, timeout_s: u64) -> Result<ProviderOutput, PowerUnsafe> {
        self.owner.transport.run_provider(argv, node, timeout_s)
    }
    fn ssh_exec(&self, node: &str, script: &str) -> Result<ProviderOutput, PowerTransportError> {
        self.owner.transport.ssh_exec(node, script)
    }
}

impl LifecycleHost for PowerHost<'_> {
    /// The round runs as `node.autosleep_principal`; a verb as the caller the server authorized. Either way
    /// `PowerCustody::bound` then asks that it is the binding's `power.operator` (gen3 `Power.bound`).
    fn is_operator(&self, principal: &str) -> bool {
        !principal.is_empty() && (principal == self.owner.policy.autosleep_principal || self.caller == Some(principal))
    }

    fn inventory(&self) -> Vec<NodeInventoryEntry> {
        let Ok(guard) = lock(&self.owner.store) else { return Vec::new() };
        guard.snapshot().nodes.values().filter(|n| on_executor(n, self.executor)).map(|n| NodeInventoryEntry {
            host: n.host.clone(), autowake: cap_on(n, "autowake"), excluded: false,
            autosleep_idle_s: cap_secs(n, "autosleep_idle_s"), autowake_after_s: cap_secs(n, "autowake_after_s"),
        }).collect()
    }

    fn power_binding(&self) -> Option<&PowerBinding> { Some(self.binding) }
    /// Dispatch reads the store's `node_holds` for every placement (`JobEngine::node_unusable`), where `StoreHolds` puts
    /// the transition hold.
    fn node_power_fenced(&self) -> bool { true }

    fn probe_node(&self, node: &str) -> Result<NodeProbeSample, PowerTransportError> {
        let out = self.owner.transport.ssh_exec(node, PROBE_SH)?;
        let mut lines = out.stdout.lines().map(str::trim);
        let (boot_id, cpus, load) = (lines.next().unwrap_or(""), lines.next().unwrap_or(""), lines.next().unwrap_or(""));
        if out.exit_code != 0 {
            return Err(PowerTransportError::NodeUnreachable(format!("{node} capacity read failed (rc {})", out.exit_code)));
        }
        Ok(NodeProbeSample { boot_id: boot_id.to_owned(), online_cpus: cpus.parse().unwrap_or(0), load: load.parse().unwrap_or(f64::NAN) })
    }

    /// Every live job (gen3 `work_waiting`: ACCEPTED, DISPATCHED, RUNNING, UNKNOWN, CANCEL_REQUESTED) with the node it
    /// holds and the nodes of this executor it could use.
    fn work_census(&self) -> Result<Vec<WorkCensusJob>, PowerUnsafe> {
        let guard = lock_unsafe(&self.owner.store)?;
        let snap = guard.snapshot();
        Ok(snap.jobs.values().filter(|j| j.state.is_live()).map(|j| WorkCensusJob {
            job_id: j.job_id.clone(), state: j.state, has_spec: true,
            executor_id: Some(self.executor.to_owned()), selected_node_id: j.assigned_host.clone(),
            candidate_nodes: candidates(snap, j, self.executor).into_iter().map(|n| n.host.clone()).collect(),
        }).collect())
    }
}

/// The planned power verbs (gen3 `node.sleep`, `node.down`, `node.up`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerVerb {
    Sleep,
    /// `no_poweroff` keeps the node on behind its hold (`fab down --no-poweroff`).
    Down { no_poweroff: bool },
    Up,
}

/// The node power owner: one per daemon, over every executor whose fabd.json entry carries a `power` table.
pub struct NodePower {
    policy: NodeLifecyclePolicy, bindings: Vec<(String, PowerBinding)>, demand_dir: PathBuf,
    store: Store, holds: StoreHolds, engine: Weak<JobEngine>,
    transport: Arc<dyn PowerTransport + Send + Sync>,
    awake: Mutex<BTreeMap<String, NodeAwakeState>>, ledger: Mutex<WakeLedger>,
    waking: Mutex<BTreeSet<String>>, stopped: AtomicBool,
}

impl NodePower {
    /// The owner for `config`, or None when no executor names a power binding (nothing to sleep or wake). gen3's demand
    /// dir is `<state root>/demand` (fabd/executors.py NodeRunner).
    pub fn from_config(config: &FabConfig, store: Store, engine: &Arc<JobEngine>, transport: Arc<dyn PowerTransport + Send + Sync>) -> Option<Self> {
        let bindings: Vec<(String, PowerBinding)> = config.extra.get("executors").and_then(Value::as_object)?
            .iter()
            .filter_map(|(id, ex)| match serde_json::from_value::<PowerBinding>(ex.get("power")?.clone()) {
                Ok(b) => Some((id.clone(), b)),
                Err(e) => {
                    // gen3 Power.bound refuses every transition on such a table; say so once, at start.
                    eprintln!("fabd: executors.{id}.power is not a power binding ({e}): its nodes never sleep or wake");
                    None
                }
            })
            .collect();
        (!bindings.is_empty()).then(|| Self {
            policy: config.node_lifecycle.clone(), bindings, demand_dir: config.data_dir.join("demand"),
            holds: StoreHolds::new(Arc::clone(&store)), store, engine: Arc::downgrade(engine), transport,
            awake: Mutex::new(BTreeMap::new()), ledger: Mutex::new(WakeLedger::default()),
            waking: Mutex::new(BTreeSet::new()), stopped: AtomicBool::new(false),
        })
    }

    pub fn stop(&self) { self.stopped.store(true, Ordering::SeqCst); }
    fn controller(&self, executor: &str) -> NodeLifecycleController<'_> {
        NodeLifecycleController::new(executor, &self.holds, self.demand_dir.clone(), self.policy.clone())
    }
    fn claim_waking(&self, node: &str) -> bool { self.waking.lock().is_ok_and(|mut w| w.insert(node.to_owned())) }
    fn clear_waking(&self, node: &str) { if let Ok(mut w) = self.waking.lock() { w.remove(node); } }
    fn update_node(&self, node: &str, fields: &[(&str, Value)], f: impl FnOnce(&mut NodeRecord)) {
        let Ok(mut guard) = self.store.lock() else { return };
        let Some(rec) = guard.snapshot_mut().nodes.get_mut(node) else { return };
        for (k, v) in fields { rec.extra.insert((*k).to_owned(), v.clone()); }
        f(rec);
        let _ = guard.commit();
    }

    fn dark(&self, node: &NodeRecord) -> bool {
        node.status == NodeStatus::Sleeping
            || node.extra.get("up") == Some(&Value::Bool(false))
            || self.engine.upgrade().is_some_and(|e| e.is_quarantined(&node.host))
    }

    /// One autosleep round (gen3 `autosleep_round`) over each bound executor. A node it turned OFF is marked dark and
    /// quarantined, so no placement reaches it before it is woken; a node this fabd put to sleep that a probe has since
    /// found up (woken by hand) is placeable again. -> the lines to report.
    pub fn power_round(&self, epoch: i64) -> Vec<String> {
        let (mut reports, mut slept) = (Vec::new(), Vec::new());
        for (executor, binding) in &self.bindings {
            let host = PowerHost { owner: self, executor, binding, caller: None };
            let ctrl = self.controller(executor);
            let Ok(mut awake) = self.awake.lock() else { return reports };
            match ctrl.autosleep_round(&host, &self.policy.autosleep_principal, epoch, &mut awake) {
                Ok((_, lines)) => reports.extend(lines),
                Err(e) => reports.push(format!("fabd: power round on {executor}: {}", e.message)),
            }
            slept.extend(awake.iter().filter(|(_, st)| st.asleep_since == Some(epoch)).map(|(n, _)| n.clone()));
        }
        let Some(engine) = self.engine.upgrade() else { return reports };
        for node in &slept {
            self.mark_asleep(node, epoch, "asleep: fab autosleep");
            reports.push(format!("fabd: node {node} is asleep (node.autosleep_idle_s idle)"));
        }
        // Lock order: the awake map is never held across the store lock here (autosleep_round takes the store under it).
        let Ok(asleep) = self.awake.lock().map(|awake| {
            awake.iter().filter_map(|(n, st)| st.asleep_since.filter(|&s| s < epoch).map(|s| (n.clone(), s))).collect::<Vec<_>>()
        }) else { return reports };
        let Ok(back) = self.store.lock().map(|guard| {
            // A node this fabd put to sleep that a probe has since found up (woken by hand) is placeable again.
            asleep.into_iter().filter_map(|(node, since)| {
                let n = guard.snapshot().nodes.get(&node)?;
                if n.extra.get("up") != Some(&Value::Bool(true)) || n.extra.get("sampled_at")?.as_i64()? <= since { return None; }
                Some((node, since, n.executor.clone()))
            }).collect::<Vec<_>>()
        }) else { return reports };
        for (node, since, executor) in back {
            {
                let Ok(mut awake) = self.awake.lock() else { return reports };
                let Some(st) = awake.get_mut(&node).filter(|st| st.asleep_since == Some(since)) else { continue };
                st.asleep_since = None;
                engine.unquarantine_node(&node);
            }
            if let Some((_, binding)) = self.binding_for(executor.as_deref(), &node) {
                binding.record_sleep(self.transport.as_ref(), self.policy.ssh_timeout_s, "seen", &node);
            }
        }
        reports
    }

    /// One autowake judgment (gen3 `_want_awake` for each queued job no awake node took, and `check_wants` for each
    /// live `fab want`) -> the nodes to wake now. A want naming a node judges that node alone; any other judges every
    /// node, and only while no awake node has its cores free.
    pub fn wake_round(&self, epoch: i64) -> Vec<String> {
        let Ok(snap) = self.store.lock().map(|g| g.snapshot().clone()) else { return Vec::new() };
        let now = epoch_ms(epoch);
        let wants = live_wants(&self.demand_dir, epoch, self.policy.demand_ttl_s, true).map(|w| w.demands).unwrap_or_default();
        let Ok(mut ledger) = self.ledger.lock() else { return Vec::new() };
        let mut queued: Vec<&JobRecord> = snap.jobs.values()
            .filter(|j| j.state == crate::store::JobState::Accepted && j.assigned_host.is_none() && j.displaced_by.is_none())
            .collect();
        queued.sort_by(|a, b| job_wait_ms(a).cmp(&job_wait_ms(b)).then_with(|| a.job_id.cmp(&b.job_id)));
        let used = |host: &str| -> u32 {
            snap.jobs.values().filter(|j| j.assigned_host.as_deref() == Some(host) && j.state.is_live()).map(|j| j.allocated_cores).sum()
        };
        let (mut waiting, mut wake) = (BTreeSet::new(), Vec::new());
        for (executor, binding) in &self.bindings {
            let candidate = |n: &NodeRecord| WakeCandidate {
                host: n.host.clone(),
                autowake: cap_on(n, "autowake") && binding.nodes.iter().any(|b| b == &n.host),
                dark: self.dark(n),
                held: held_at(&snap, &n.host, now) || is_down_or_maint(n),
                threads: (n.total_cores > 0).then_some(n.total_cores),
                autowake_after_s: cap_secs(n, "autowake_after_s"),
            };
            for &job in &queued {
                let nodes: Vec<WakeCandidate> = candidates(&snap, job, executor).into_iter().map(candidate).collect();
                if !nodes.iter().any(|c| c.dark) { continue; }
                waiting.insert(job.job_id.clone());
                let queued_s = i64::try_from(job_wait_ms(job) / 1000).unwrap_or(epoch);
                if let Some(host) = want_awake(&mut ledger, &self.policy, &nodes, &job.job_id, job.min_cores, epoch, Some(epoch - queued_s)) {
                    wake.push(host);
                }
            }
            for want in &wants {
                let nodes: Vec<&NodeRecord> = match snap.nodes.get(&want.label).filter(|n| on_executor(n, executor)) {
                    Some(n) => vec![n],
                    None => snap.nodes.values().filter(|n| on_executor(n, executor) && JobEngine::node_auto_place(n)).collect(),
                };
                // A down or maintenance node has no room to give, as it is never a wake candidate (`candidate` above).
                if nodes.iter().any(|n| !self.dark(n) && !held_at(&snap, &n.host, now) && !is_down_or_maint(n) && n.total_cores.saturating_sub(used(&n.host)) >= want.cores) {
                    continue;
                }
                let key = format!("want:{}", want.label);
                waiting.insert(key.clone());
                let nodes: Vec<WakeCandidate> = nodes.into_iter().map(candidate).collect();
                if let Some(host) = want_awake(&mut ledger, &self.policy, &nodes, &key, want.cores, epoch, Some(epoch - want.first)) {
                    wake.push(host);
                }
            }
        }
        ledger.keep_only(&waiting);
        wake.sort();
        wake.dedup();
        wake
    }

    /// Wake `node` and wait for it (gen3 `NodeRunner.wake`): Ok once ssh reads its boot id, when it is marked awake
    /// (`mark_awake`); Err says why not (the caller reports it, and the next wake waits `node.autowake_retry_s`).
    pub fn run_wake(&self, node: &str, sleep: &mut dyn FnMut(Duration) -> bool) -> Result<(), String> {
        let binding = self.bindings.iter().map(|(_, b)| b).find(|b| b.nodes.iter().any(|n| n == node));
        wake_node(binding, node, &self.policy, self.transport.as_ref(), sleep, &mut |line| eprintln!("fabd: autowake: {line}"))?;
        self.mark_awake(node, binding);
        Ok(())
    }

    /// The executor named, else the one whose `power.nodes` lists `node`, else the first (gen3 takes the default
    /// executor, whose `Power.bound` then says the node is not covered).
    fn binding_for(&self, executor: Option<&str>, node: &str) -> Option<(&str, &PowerBinding)> {
        match executor {
            Some(id) => self.bindings.iter().find(|(e, _)| e == id),
            None => self.bindings.iter().find(|(_, b)| b.nodes.iter().any(|n| n == node)).or_else(|| self.bindings.first()),
        }.map(|(e, b)| (e.as_str(), b))
    }

    /// `fab sleep`, `fab down` and `fab up` (gen3 `NodePowerOps._power` and `op_node_up`) for `caller`, whom the server
    /// already authorized for `node.power`: node_lifecycle's transition over the same holds, census, providers and
    /// `power.operator` binding as the round. A node turned OFF is marked dark as autosleep marks it; a verified `up`
    /// marks it awake. Dispatch is rung either way, since a refused sleep released the hold it took.
    pub fn operate(&self, caller: &str, executor: Option<&str>, node: &str, verb: PowerVerb) -> Result<Value, FabError> {
        let (executor, binding) = self.binding_for(executor, node).ok_or_else(|| power_unsafe("executor has no node power owner"))?;
        let host = PowerHost { owner: self, executor, binding, caller: Some(caller) };
        let ctrl = self.controller(executor);
        let epoch = now_epoch_s();
        let done = match verb {
            PowerVerb::Sleep => ctrl.node_sleep(&host, Some(caller), node, epoch),
            PowerVerb::Down { no_poweroff } => ctrl.node_down(&host, Some(caller), node, no_poweroff, epoch),
            PowerVerb::Up => ctrl.node_up(&host, Some(caller), node),
        };
        if let Ok(out) = &done {
            match verb {
                PowerVerb::Up => self.mark_awake(node, Some(binding)),
                PowerVerb::Sleep if out.state == PowerState::Off => self.mark_asleep(node, epoch, "asleep: fab sleep"),
                PowerVerb::Down { .. } if out.state == PowerState::Off => self.mark_asleep(node, epoch, "down: fab down"),
                _ => {}
            }
        }
        if let Some(engine) = self.engine.upgrade() { engine.ring_dispatch(); }
        let out = done?;
        Ok(json!({ "ok": true, "node": node, "state": out.state, "held": out.held }))
    }

    /// `fab wake` (gen3 `op_node_wake` over `NodeRunner.wake`): the executor's `power.wake`, then the wait for ssh, on the
    /// caller's connection. A node with no wake to send is NOT_FOUND (gen3 `Unplaceable`); one sent a wake that never
    /// answered is `up: false`, with why in `said`. A node autowake is already waking is not sent a second wake: this
    /// call waits for it with the autowake. Holds are not asked: gen3's wake is the operator's own act, and a held node
    /// it wakes still takes no work until its hold ends (a `node-power:` hold only through `fab up`).
    pub fn wake_now(&self, executor: Option<&str>, node: &str) -> Result<Value, FabError> {
        let binding = self.binding_for(executor, node).map(|(_, b)| b);
        wake_argv(binding, node).map_err(FabError::not_found)?;
        let mut said = Vec::new();
        let up = {
            let mut say = |line: String| said.push(line);
            let mut sleep = |d: Duration| self.pause(d);
            let res = if self.claim_waking(node) {
                let sent = wake_node(binding, node, &self.policy, self.transport.as_ref(), &mut sleep, &mut say);
                self.clear_waking(node);
                sent
            } else {
                say(format!("fab: {node} is already being woken; waiting for it"));
                wait_up(node, &self.policy, self.transport.as_ref(), &mut sleep, &mut say, &format!("{node} was being woken but ssh never came up"))
            };
            if let Err(why) = &res { say(format!("fab: {why}")); }
            res.is_ok()
        };
        if up { self.mark_awake(node, binding); }
        Ok(json!({ "ok": true, "node": node, "up": up, "said": said }))
    }

    /// The nodes this fabd turned OFF and has not seen up since (`mark_asleep`). Waits for a power round in progress, which
    /// takes the store's lock under this one: never call it holding the store's.
    pub fn asleep_nodes(&self) -> BTreeSet<String> {
        self.awake.lock().map(|awake| awake.iter().filter(|(_, st)| st.asleep_since.is_some()).map(|(n, _)| n.clone()).collect()).unwrap_or_default()
    }

    /// A node this fabd turned OFF: quarantined with no end, its probe facts read down, and remembered asleep, so no
    /// placement reaches it before a wake, `fab up` or a probe finds it up.
    fn mark_asleep(&self, node: &str, epoch: i64, reason: &str) {
        if let Some(engine) = self.engine.upgrade() { engine.quarantine_node(node, u64::MAX); }
        self.update_node(node, &[("up", json!(false)), ("probe_state", json!("UNREACHABLE")), ("reason", json!(reason))], |_| {});
        if let Ok(mut awake) = self.awake.lock() { awake.entry(node.to_owned()).or_default().asleep_since = Some(epoch); }
    }

    /// A node ssh has just answered for (a wake) or `fab up` verified (gen3 `probe_note(node, True)`): no longer
    /// quarantined, its probe facts read up, a `sleeping` status back to `online`, no longer remembered asleep, and
    /// placement rung.
    fn mark_awake(&self, node: &str, binding: Option<&PowerBinding>) {
        if let Some(binding) = binding {
            binding.record_sleep(self.transport.as_ref(), self.policy.ssh_timeout_s, "seen", node);
        }
        let Some(engine) = self.engine.upgrade() else { return };
        engine.unquarantine_node(node);
        self.update_node(node, &[("up", json!(true)), ("probe_state", json!("UP")), ("no_answer", json!(false)), ("sampled_at", json!(now_ms() / 1000))], |rec| {
            rec.extra.remove("reason");
            if rec.status == NodeStatus::Sleeping { rec.status = NodeStatus::Online; }
        });
        if let Ok(mut awake) = self.awake.lock() { if let Some(st) = awake.get_mut(node) { st.asleep_since = None; } }
        engine.ring_dispatch();
    }

    /// Wait `d`, in steps short enough to stop with the daemon: false once it is stopping.
    fn pause(&self, d: Duration) -> bool {
        let until = std::time::Instant::now() + d;
        while std::time::Instant::now() < until {
            if self.stopped.load(Ordering::SeqCst) { return false; }
            std::thread::sleep(Duration::from_millis(250).min(until.saturating_duration_since(std::time::Instant::now())));
        }
        !self.stopped.load(Ordering::SeqCst)
    }

    /// The `fabd-power` loop: a wake round, then a power round, every `POWER_ROUND_S` until the daemon drains or drops.
    pub fn spawn(this: &Arc<Self>) -> std::io::Result<std::thread::JoinHandle<()>> {
        let weak = Arc::downgrade(this);
        std::thread::Builder::new().name("fabd-power".to_owned()).spawn(move || loop {
            {
                let Some(owner) = weak.upgrade() else { return };
                if owner.stopped.load(Ordering::SeqCst) { return; }
                let epoch = now_epoch_s();
                for node in owner.wake_round(epoch) { Self::spawn_wake(&owner, node); }
                for line in owner.power_round(epoch) { eprintln!("{line}"); }
            }
            for _ in 0..POWER_ROUND_S {
                std::thread::sleep(Duration::from_secs(1));
                if weak.upgrade().is_none_or(|o| o.stopped.load(Ordering::SeqCst)) { return; }
            }
        })
    }

    fn spawn_wake(owner: &Arc<Self>, node: String) {
        if !owner.claim_waking(&node) { return; }
        let (worker, host) = (Arc::clone(owner), node.clone());
        let spawned = std::thread::Builder::new().name("fabd-autowake".to_owned()).spawn(move || {
            let mut sleep = |d: Duration| worker.pause(d);
            if let Err(why) = worker.run_wake(&host, &mut sleep) { eprintln!("fabd: autowake of {host}: {why}"); }
            worker.clear_waking(&host);
        });
        if let Err(e) = spawned {
            eprintln!("fabd: autowake of {node}: no thread: {e}");
            owner.clear_waking(&node);
        }
    }
}
