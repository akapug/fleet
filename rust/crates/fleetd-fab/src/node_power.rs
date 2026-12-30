
use crate::engine::JobEngine;
use crate::node_lifecycle::{
    live_wants, power_unsafe, wait_up, wake_argv, wake_node, want_awake, LifecycleHost, NodeAwakeState, NodeInventoryEntry,
    NodeLifecycleController, NodeLifecyclePolicy, NodeProbeSample, PowerBinding, PowerHolds, PowerState, PowerTransport,
    PowerTransportError, PowerUnsafe, ProviderOutput, WakeCandidate, WakeLedger, WorkCensusJob,
};
use crate::node_runner::{NodeRunner, SshCallOpts};
use crate::requirements::{self, Evidence};
use crate::store::{BookingState, FabStore, JobRecord, JobState, NodeBooking, NodeHold, NodeRecord, NodeStatus, StoreSnapshot};
use crate::{now_ms, FabConfig, FabError};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

/// How often the power round runs.
pub const POWER_ROUND_S: u64 = 30;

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

fn held_at(snap: &StoreSnapshot, host: &str, now: u64) -> bool {
    crate::node_drain::plain(snap, host, now).is_some()
        || snap.bookings.live_on(host, now).next().is_some()
}

/// A node that is off, or answers nobody, because somebody wants it so: who, why and until when, for a person.
/// None: it answers, or nobody said that it should be off. Beside the words: the end (ms) that was set for it.
pub(crate) fn off_on_purpose(snap: &StoreSnapshot, node: &NodeRecord, now: u64) -> Option<(String, Option<u64>)> {
    let up = node.extra.get("up").and_then(Value::as_bool) != Some(false) && node.status != NodeStatus::Sleeping;
    if up && !crate::probe::unreachable(node) { return None; }
    let said = node.extra.get("reason").and_then(Value::as_str).filter(|r| r.starts_with("asleep: ") || r.starts_with("down: "));
    let hold = crate::node_drain::plain(snap, &node.host, now);
    let power = hold.filter(|h| h.reason.starts_with(crate::node_lifecycle::POWER_HOLD_PREFIX));
    let word = if said.is_some() || power.is_some() { "off" } else { "silent, and kept" };
    let name = |who: &str| crate::sqlite_store::holder_name(who, &snap.principals);
    let until = |ms: Option<u64>| ms.map(|e| e / 1000).filter(|e| *e < crate::node_drain::NO_END_S)
        .map_or_else(|| "until somebody wakes it".to_owned(), |e| format!("until {}", crate::engine::said(e)));
    if let Some(b) = snap.bookings.holding(&node.host, now).find(|b| b.is_whole()) {
        let why = b.extra.get("purpose").and_then(Value::as_str).filter(|p| !p.is_empty()).unwrap_or("its booking");
        return Some((format!("{word} for {}: {}, {}", name(&b.owner), why.replace(';', ","), until(Some(b.expires_ms))), Some(b.expires_ms)));
    }
    if let Some(h) = power {
        let owner = h.reason.strip_prefix(crate::node_lifecycle::POWER_HOLD_PREFIX).and_then(|d| serde_json::from_str::<Value>(d).ok())
            .and_then(|d| d["owner"].as_str().map(name)).unwrap_or_else(|| "UNKNOWN".to_owned());
        return Some((format!("off for {owner}: put to sleep, {}", until(h.expires_ms)), h.expires_ms));
    }
    if let Some(h) = hold {
        let why = crate::node_lifecycle::display_maint_reason(&h.reason).replace(';', ",");
        return Some((format!("{word} for {}: {why}, {}", name(&h.holder), until(h.expires_ms)), h.expires_ms));
    }
    said.map(|why| (format!("off, {why}, {}", until(None)), None))
}

/// The live jobs that have `host`, one placed there and not launched yet included.
fn jobs_there<'a>(snap: &'a StoreSnapshot, host: &'a str) -> impl Iterator<Item = &'a JobRecord> {
    snap.jobs.values().filter(move |j| j.assigned_host.as_deref() == Some(host) && j.state.is_live())
}

/// The queued jobs that draw on `b`: the booking lets them start on its node.
fn jobs_next<'a>(global: Option<&'a Path>, snap: &'a StoreSnapshot, b: &'a NodeBooking) -> impl Iterator<Item = &'a JobRecord> + 'a {
    snap.jobs.values().filter(move |j| j.state == JobState::Accepted && j.assigned_host.is_none() && crate::engine::job_draws_booking_in(global, b, j))
}

/// The `node-power:` transition hold on the engine store's `node_holds`.
pub struct StoreHolds { store: Store, asker: Option<Asker>, fleet_global: Option<PathBuf> }

/// Who asks a manual transition, as the client says it: the booking it names (`id`) and its seat and session (`from`).
struct Asker { actor: String, id: Option<String>, from: Value }

impl StoreHolds {
    /// For a transition nobody asked (the round): every booking keeps its node on.
    pub fn new(store: Store) -> Self { Self { store, asker: None, fleet_global: None } }

    fn with_global(mut self, fleet_global: Option<PathBuf>) -> Self {
        self.fleet_global = fleet_global;
        self
    }

    fn asked_by(store: Store, fleet_global: Option<PathBuf>, actor: &str, params: &Value) -> Self {
        let id = params.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_owned);
        Self { store, asker: Some(Asker { actor: actor.to_owned(), id, from: params["from"].clone() }), fleet_global }
    }

    /// The one booking of the node, if the asker may sleep the node inside it: whole, active, standing to its end whether
    /// or not anything runs (`asked_whole`), and its own by the test `fab book end` asks. That verb always names the booking;
    /// a sleep that names none is not told apart from another seat's of the same principal, so there `made_by` is not enough.
    fn own_whole<'a>(&self, snap: &'a StoreSnapshot, node: &str, now: u64) -> Option<&'a NodeBooking> {
        let asker = self.asker.as_ref()?;
        let mut live = snap.bookings.live_on(node, now);
        let (b, None) = (live.next()?, live.next()) else { return None };
        let g = self.fleet_global.as_deref();
        let own = match asker.id.as_deref() {
            Some(id) => b.key() == id && b.is_own_of_in(g, &asker.actor, &asker.from),
            None => b.held_by_in(g, &asker.actor) || b.made_from_in(g, &asker.from),
        };
        (own && b.state == BookingState::Active && b.is_whole() && b.asked_whole() && !b.is_yielded()).then_some(b)
    }

    /// Everything that holds `node`, each with how it ends, and the jobs still there.
    fn held_words(&self, snap: &StoreSnapshot, node: &str, now: u64) -> String {
        let zone = fleetd_infra::time::Zone::local();
        let at = |ms: u64| i64::try_from(ms / 1000).unwrap_or(i64::MAX);
        let clock = |ms: u64| zone.day_clock(at(ms), zone.date_at(at(now)));
        // A hold read back after a restart keeps no start.
        let since = |h: &NodeHold| if h.created_ms == 0 { "since before fabd last started".to_owned() } else { format!("since {}", clock(h.created_ms)) };
        let until = |h: &NodeHold| h.expires_ms.map_or_else(String::new, |e| format!(" until {}", clock(e)));
        let under = snap.under_holds.get(node).into_iter().flatten();
        let holds = snap.node_holds.get(node).into_iter().chain(under).chain(snap.red_holds.get(node)).filter(|h| crate::node_drain::live(h, now));
        let mut said: Vec<String> = holds.map(|h| {
            let why = crate::node_lifecycle::display_maint_reason(&h.reason);
            if h.reason.starts_with(crate::node_lifecycle::POWER_HOLD_PREFIX) {
                format!("a power change is under way {} (fab up {node} ends it once the node is on and ready)", since(h))
            } else if h.reason.starts_with("node-reboot:") {
                format!("a planned restart is under way {}; it ends with the restart", since(h))
            } else if crate::node_drain::gen_of(h).is_some() {
                format!("drained by {}{}: {why} (fab node return {node} ends it)", h.holder, until(h))
            } else {
                format!("held by {}{}: {why} (its setter ends it: fab maint {node} clear)", h.holder, until(h))
            }
        }).collect();
        let live: Vec<&NodeBooking> = snap.bookings.live_on(node, now).collect();
        said.extend(live.iter().map(|b| {
            let what = if b.is_yielded() { "booked, its cores given back,".to_owned() }
                else if b.is_whole() { "booked whole".to_owned() }
                else if b.holds_cards_only() { "booked for its cards".to_owned() }
                else { format!("booked in part ({})", [(b.booked_cores(), "cores"), (b.booked_mem_gb(), "GB of memory")].iter().filter_map(|(n, unit)| Some(format!("{} {unit}", (*n)?))).collect::<Vec<_>>().join(", ")) };
            // The asker made it, for a name it did not say it is: its id tells its own from another seat's.
            let g = self.fleet_global.as_deref();
            let yours = self.asker.as_ref().filter(|a| a.id.is_none() && live.len() == 1 && b.is_whole() && !b.is_yielded() && b.made_by(&a.actor) && !b.held_by_in(g, &a.actor) && !b.made_from_in(g, &a.from))
                .map_or_else(String::new, |_| format!("; if it is yours, fab sleep {node} --id {} sleeps it and keeps the booking", b.key()));
            format!("{what} by {} until {} (fab book {node} end --id {} ends it{yours})", crate::seat_lineage::current_name(g, &b.owner), clock(b.expires_ms), b.key())
        }));
        let running = jobs_there(snap, node).count();
        if running > 0 { said.push(format!("{running} job{} still run{} there", if running == 1 { "" } else { "s" }, if running == 1 { "s" } else { "" })); }
        // A queued job that draws on the booking is held off by nothing but the sleep itself.
        let next = live.iter().flat_map(|b| jobs_next(self.fleet_global.as_deref(), snap, b)).count();
        if next > 0 { said.push(format!("{next} queued job{} of its booking would start there (fab cancel JOB ends one)", if next == 1 { "" } else { "s" })); }
        said.join("; ")
    }
}

impl PowerHolds for StoreHolds {
    fn is_admission_held(&self, _executor_id: &str, node_id: &str, now_s: i64) -> Result<bool, FabError> {
        Ok(held_at(lock(&self.store)?.snapshot(), node_id, epoch_ms(now_s)))
    }

    fn acquire_power_hold(&self, executor_id: &str, node_id: &str, token: &str, now_s: i64) -> Result<String, PowerUnsafe> {
        use crate::node_drain::{gen_of, live, running_jobs, KIND_KEY};
        use crate::node_lifecycle::{carry_drain, held_refusal, inside_booking, is_sleep};
        let mut guard = lock_unsafe(&self.store)?;
        let now = epoch_ms(now_s);
        // Else a drain under a hold that ran out would count as another's hold under itself.
        crate::node_drain::rise(guard.snapshot_mut(), node_id, now);
        let snap = guard.snapshot();
        let held = || held_refusal(self.held_words(snap, node_id, now));
        let booked = snap.bookings.live_on(node_id, now).next().is_some();
        let mut extra = BTreeMap::from([("executor".to_owned(), json!(executor_id))]);
        let token = if booked {
            // Its caller's own whole booking stands as it is: it still fences the node once this transition's hold ends.
            let own = self.own_whole(snap, node_id, now).filter(|_| is_sleep(token)).ok_or_else(held)?;
            if crate::node_drain::holds_on(snap, node_id, now).next().is_some() || jobs_there(snap, node_id).next().is_some()
                || jobs_next(self.fleet_global.as_deref(), snap, own).next().is_some() {
                return Err(held());
            }
            inside_booking(token, &own.key())
        } else if let Some(h) = crate::node_drain::plain(snap, node_id, now) {
            let generation = gen_of(h).filter(|_| is_sleep(token)).ok_or_else(held)?;
            // Another's hold under the drain (a desk user's reserve) keeps the node's power on, as it would alone.
            if snap.under_holds.get(node_id).is_some_and(|u| u.iter().any(|u| live(u, now)))
                || !matches!(h.extra.get(KIND_KEY).and_then(Value::as_str), Some("drain" | "maintain"))
                || running_jobs(snap, node_id).next().is_some() {
                return Err(held());
            }
            extra.insert("prior_drain_gen".to_owned(), json!(generation));
            carry_drain(token, h)?
        } else { token.to_owned() };
        guard.snapshot_mut().node_holds.insert(node_id.to_owned(), NodeHold {
            host: node_id.to_owned(), holder: String::new(), reason: token.clone(), created_ms: now_ms(), expires_ms: None, extra,
        });
        guard.commit().map_err(|e| PowerUnsafe::new(format!("transition hold not recorded: {}", e.message)))?;
        Ok(token)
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
        if let Some(drain) = crate::node_lifecycle::prior_drain(token)? {
            guard.snapshot_mut().node_holds.insert(node_id.to_owned(), drain);
        } else {
            crate::node_drain::end(guard.snapshot_mut(), node_id, |h| h.reason == token, now_ms());
        }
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
/// drain (JobEngine::place_among).
pub(crate) fn can_autosleep(node: &NodeRecord, policy: &NodeLifecyclePolicy) -> bool {
    policy.autosleep_enabled && cap_on(node, "autowake")
}
fn cap_secs(node: &NodeRecord, key: &str) -> Option<f64> {
    cap(node, key).and_then(Value::as_f64).filter(|f| f.is_finite())
}
/// The seconds a job must have waited before `node` takes it, while it has waited fewer: `node` is an overflow node (`spill_lpc` over 0) that may sleep.
pub(crate) fn sleeps_first(node: &NodeRecord, policy: &NodeLifecyclePolicy, waited_s: u64) -> Option<f64> {
    if JobEngine::node_spill_lpc(node) <= 0.0 || !can_autosleep(node, policy) { return None; }
    Some(cap_secs(node, "autowake_after_s").unwrap_or(policy.autowake_after_s)).filter(|after| (waited_s as f64) < *after)
}
/// `sleeps_first`, for a job that some node of a class before `node`'s could take: `able` are the nodes that could.
pub(crate) fn kept_to_sleep<'a>(node: &NodeRecord, policy: &NodeLifecyclePolicy, waited_s: u64, mem_need: u64, mut able: impl Iterator<Item = &'a NodeRecord>) -> Option<f64> {
    let after = sleeps_first(node, policy, waited_s)?;
    let class = JobEngine::node_spill_lpc(node);
    able.any(|n| JobEngine::node_spill_lpc(n) < class && (n.memory_total_bytes == 0 || n.memory_total_bytes >= mem_need)).then_some(after)
}
pub fn candidates<'a>(snap: &'a StoreSnapshot, job: &JobRecord, executor: &str) -> Vec<&'a NodeRecord> {
    let requires = requirements::recorded(&job.extra);
    snap.nodes.values()
        .filter(|n| on_executor(n, executor))
        .filter(|n| !job.exclude_hosts.iter().any(|h| h == &n.host))
        .filter(|n| match job.pin_host.as_deref() {
            Some(pin) if pin == n.host => true,
            Some(_) if crate::engine::pin_binds_hard(job.strict, &job.extra) => false,
            _ => JobEngine::node_auto_place(n),
        })
        .filter(|n| n.total_cores == 0 || n.total_cores >= job.min_cores)
        .filter(|n| requires.iter().all(|r| requirements::evidence(n, r) != Evidence::Unsupported))
        .collect()
}

/// The daemon as node_lifecycle sees it for one executor (`LifecycleHost`), for the power round or for one caller's
/// `fab sleep`, `fab down` or `fab up`.
struct PowerHost<'a> {
    owner: &'a NodePower, executor: &'a str, binding: &'a PowerBinding,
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
    /// The round runs as `node.autosleep_principal`; a verb as the caller the server authorized.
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

    fn work_census(&self, now_s: i64) -> Result<Vec<WorkCensusJob>, PowerUnsafe> {
        let guard = lock_unsafe(&self.owner.store)?;
        let (snap, now) = (guard.snapshot(), epoch_ms(now_s));
        Ok(snap.jobs.values().filter(|j| j.state.is_live()).map(|j| {
            let could = candidates(snap, j, self.executor);
            WorkCensusJob {
                job_id: j.job_id.clone(), state: j.state, has_spec: true,
                executor_id: Some(self.executor.to_owned()), selected_node_id: j.assigned_host.clone(),
                candidate_nodes: could.iter().filter(|n| self.owner.needs_on(snap, n, j, now)).map(|n| n.host.clone()).collect(),
            }
        }).collect())
    }
}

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
    fleet_global: Option<PathBuf>,
    store: Store, holds: StoreHolds, engine: Weak<JobEngine>,
    transport: Arc<dyn PowerTransport + Send + Sync>,
    awake: Mutex<BTreeMap<String, NodeAwakeState>>, ledger: Mutex<WakeLedger>,
    waking: Mutex<BTreeSet<String>>, stopped: AtomicBool,
    wake: Arc<(Mutex<bool>, Condvar)>,
}

impl Drop for NodePower {
    fn drop(&mut self) { self.stop(); }
}

impl NodePower {
    /// The owner for `config`, or None when no executor names a power binding (nothing to sleep or wake).
    pub fn from_config(config: &FabConfig, store: Store, engine: &Arc<JobEngine>, transport: Arc<dyn PowerTransport + Send + Sync>) -> Option<Self> {
        let bindings: Vec<(String, PowerBinding)> = config.extra.get("executors").and_then(Value::as_object)?
            .iter()
            .filter_map(|(id, ex)| match serde_json::from_value::<PowerBinding>(ex.get("power")?.clone()) {
                Ok(b) => Some((id.clone(), b)),
                Err(e) => {
                    eprintln!("fabd: executors.{id}.power is not a power binding ({e}): its nodes never sleep or wake");
                    None
                }
            })
            .collect();
        let fleet_global = config.fleet_global_dir().map(Path::to_path_buf);
        (!bindings.is_empty()).then(|| Self {
            policy: config.node_lifecycle.clone(), bindings, demand_dir: config.data_dir.join("demand"),
            holds: StoreHolds::new(Arc::clone(&store)).with_global(fleet_global.clone()), fleet_global, store, engine: Arc::downgrade(engine), transport,
            awake: Mutex::new(BTreeMap::new()), ledger: Mutex::new(WakeLedger::default()),
            waking: Mutex::new(BTreeSet::new()), stopped: AtomicBool::new(false),
            wake: Arc::new((Mutex::new(false), Condvar::new())),
        })
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Ok(mut stopped) = self.wake.0.lock() {
            *stopped = true;
            self.wake.1.notify_all();
        }
    }
    fn controller<'a>(&self, executor: &str, holds: &'a StoreHolds) -> NodeLifecycleController<'a> {
        NodeLifecycleController::new(executor, holds, self.demand_dir.clone(), self.policy.clone())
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
            || crate::probe::unreachable(node)
            || self.engine.upgrade().is_some_and(|e| e.is_quarantined(&node.host))
    }

    /// Whether `job`, which could run on `node` (`candidates`), needs that node on. An overflow node that may sleep is needed
    /// only by what runs on it and by a queued job placement would start there (JobEngine::wants_overflow_node); any other
    /// node by every such job, a pinned one on its pin alone.
    fn needs_on(&self, snap: &StoreSnapshot, node: &NodeRecord, job: &JobRecord, now: u64) -> bool {
        if JobEngine::node_spill_lpc(node) <= 0.0 || !can_autosleep(node, &self.policy) {
            return job.pin_host.as_deref().is_none_or(|pin| pin == node.host);
        }
        job.assigned_host.as_deref() == Some(node.host.as_str())
            || self.engine.upgrade().is_none_or(|e| e.wants_overflow_node(snap, job, node, now))
    }

    pub fn power_round(&self, epoch: i64) -> Vec<String> {
        let (mut reports, mut slept) = (Vec::new(), Vec::new());
        for (executor, binding) in &self.bindings {
            let host = PowerHost { owner: self, executor, binding, caller: None };
            let ctrl = self.controller(executor, &self.holds);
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

    pub fn wake_round(&self, epoch: i64) -> Vec<String> {
        let Ok(snap) = self.store.lock().map(|g| g.snapshot().live_work()) else { return Vec::new() };
        let now = epoch_ms(epoch);
        let wants = live_wants(&self.demand_dir, epoch, self.policy.demand_ttl_s, true).map(|w| w.demands).unwrap_or_default();
        let Ok(mut ledger) = self.ledger.lock() else { return Vec::new() };
        let mut queued: Vec<&JobRecord> = snap.jobs.values()
            .filter(|j| j.state == crate::store::JobState::Accepted && j.assigned_host.is_none() && j.displaced_by.is_none())
            .collect();
        queued.sort_by(|a, b| a.line_since_ms().cmp(&b.line_since_ms()).then_with(|| a.job_id.cmp(&b.job_id)));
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
                let could = candidates(&snap, job, executor);
                let nodes: Vec<WakeCandidate> = could.iter().filter(|n| self.needs_on(&snap, n, job, now)).map(|n| candidate(n)).collect();
                if !nodes.iter().any(|c| c.dark) { continue; }
                waiting.insert(job.job_id.clone());
                let queued_s = i64::try_from(job.entered_ms() / 1000).unwrap_or(epoch);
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

    /// Autowake `node` and wait for its boot id. Only a wake actually sent spends the retry window.
    pub fn run_wake(&self, node: &str, sleep: &mut dyn FnMut(Duration) -> bool) -> Result<(), String> {
        let binding = self.bindings.iter().map(|(_, b)| b).find(|b| b.nodes.iter().any(|n| n == node));
        // A hold can arrive between wake_round and this worker. Never carry the store lock into the provider.
        let blocked = {
            let guard = lock(&self.store).map_err(|e| e.message)?;
            let snap = guard.snapshot();
            held_at(snap, node, now_ms()) || snap.nodes.get(node).is_none_or(is_down_or_maint)
        };
        if blocked {
            if let Ok(mut ledger) = self.ledger.lock() { ledger.sent.remove(node); }
            return Err(format!("{node} is now held, down, in maintenance or absent; no autowake sent"));
        }
        if let Err(why) = wake_node(binding, node, &self.policy, self.transport.as_ref(), sleep, &mut |line| eprintln!("fabd: autowake: {line}")) {
            if let Ok(mut ledger) = self.ledger.lock() { ledger.failed.insert(node.to_owned()); }
            return Err(why);
        }
        if let Ok(mut ledger) = self.ledger.lock() { ledger.failed.remove(node); }
        self.mark_awake(node, binding);
        Ok(())
    }

    /// Whether some executor's `power.nodes` lists `node`: without it every power verb refuses.
    pub(crate) fn has_switch(&self, node: &str) -> bool { self.bindings.iter().any(|(_, b)| b.nodes.iter().any(|n| n == node)) }

    fn binding_for(&self, executor: Option<&str>, node: &str) -> Option<(&str, &PowerBinding)> {
        match executor {
            Some(id) => self.bindings.iter().find(|(e, _)| e == id),
            None => self.bindings.iter().find(|(_, b)| b.nodes.iter().any(|n| n == node)).or_else(|| self.bindings.first()),
        }.map(|(e, b)| (e.as_str(), b))
    }

    pub fn operate(&self, caller: &str, executor: Option<&str>, node: &str, verb: PowerVerb, params: &Value) -> Result<Value, FabError> {
        let (executor, binding) = self.binding_for(executor, node).ok_or_else(|| power_unsafe("executor has no node power owner"))?;
        let host = PowerHost { owner: self, executor, binding, caller: Some(caller) };
        let holds = StoreHolds::asked_by(Arc::clone(&self.store), self.fleet_global.clone(), caller, params);
        let ctrl = self.controller(executor, &holds);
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

    fn mark_awake(&self, node: &str, binding: Option<&PowerBinding>) {
        if let Some(binding) = binding {
            binding.record_sleep(self.transport.as_ref(), self.policy.ssh_timeout_s, "seen", node);
        }
        let Some(engine) = self.engine.upgrade() else { return };
        engine.unquarantine_node(node);
        self.update_node(node, &[("up", json!(true)), ("probe_state", json!("UP")), ("no_answer", json!(false)), ("sampled_at", json!(now_ms() / 1000))], |rec| {
            rec.extra.remove("reason");
            rec.extra.remove(crate::probe::PRIOR_UNREACHABLE);
            if rec.status == NodeStatus::Sleeping { rec.status = NodeStatus::Online; }
        });
        if let Ok(mut awake) = self.awake.lock() { if let Some(st) = awake.get_mut(node) { st.asleep_since = None; } }
        engine.ring_dispatch();
    }

    /// Wait `d`, waking at once if the daemon stops: false once it is stopping.
    fn pause(&self, d: Duration) -> bool {
        let Ok(guard) = self.wake.0.lock() else { return false };
        let Ok((stopped, _)) = self.wake.1.wait_timeout_while(guard, d, |s| !*s) else { return false };
        !*stopped && !self.stopped.load(Ordering::SeqCst)
    }

    /// The `fabd-power` loop: a wake round, then a power round, every `POWER_ROUND_S` until the daemon drains or drops.
    pub fn spawn(this: &Arc<Self>) -> std::io::Result<std::thread::JoinHandle<()>> {
        let weak = Arc::downgrade(this);
        let wake = Arc::clone(&this.wake);
        std::thread::Builder::new().name("fabd-power".to_owned()).spawn(move || loop {
            {
                let Some(owner) = weak.upgrade() else { return };
                if owner.stopped.load(Ordering::SeqCst) { return; }
                let epoch = now_epoch_s();
                for node in owner.wake_round(epoch) { Self::spawn_wake(&owner, node); }
                for line in owner.power_round(epoch) { eprintln!("{line}"); }
            }
            let Ok(guard) = wake.0.lock() else { return };
            let Ok((stopped, _)) = wake.1.wait_timeout_while(guard, Duration::from_secs(POWER_ROUND_S), |s| !*s) else { return };
            if *stopped { return; }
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
