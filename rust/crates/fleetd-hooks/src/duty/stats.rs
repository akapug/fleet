use super::*;

#[derive(Default)]
pub(super) struct EventStats {
    pub(super) calls: u64,
    pub(super) wall_ms: f64,
    pub(super) cpu_ms: f64,
    pub(super) tokens: u64,
    pub(super) read_bytes: u64,
    pub(super) over_budget: u64,
    /// Answers whose notes ran past what the harness hands the model (`hooks.answer_max_chars`, crate::answer_limit).
    pub(super) over_limit: u64,
}

pub const TOKEN_BUDGET_KEY: &str = "fleetd.hook_token_budget";
pub const TOKEN_CHARS_KEY: &str = "fleetd.hook_token_chars_per_token";

pub const CLIENT_MAX_BIRTHS_KEY: &str = "hooks.client_max_births_per_call";
/// Default shipped bound for [`CLIENT_MAX_BIRTHS_KEY`] (matches `shipped_fleet.json`).
pub const DEFAULT_CLIENT_MAX_BIRTHS: u64 = 4;

pub(super) fn client_max_births_per_call(settings: &BTreeMap<String, Value>) -> u64 {
    settings.get(CLIENT_MAX_BIRTHS_KEY).and_then(Value::as_u64).filter(|&n| n >= 1).unwrap_or(DEFAULT_CLIENT_MAX_BIRTHS)
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct ClientBirthReading {
    pub(super) pid: u32,
    pub(super) processes: u64,
    pub(super) threads: u64,
    pub(super) total: u64,
    pub(super) bound: u64,
    pub(super) ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<String>,
}

#[derive(Default)]
pub(super) struct ClientBirthStats {
    pub(super) measured: u64,
    pub(super) over_bound: u64,
    pub(super) max_births: u64,
    pub(super) last: Option<ClientBirthReading>,
}

impl ClientBirthReading {
    /// Read the client's tree from `proc_root`: a /proc walk, so it runs with no lock held (the stats lock is every hook
    /// call's; I/O under it made each concurrent call wait for this one's walk).
    pub(super) fn read(proc_root: &Path, pid: u32, bound: u64) -> Self {
        match process_tree_births_in(proc_root, pid) {
            Some(tree) => {
                let total = tree.total();
                let ok = total <= bound;
                let error = (!ok).then(|| format!("hook client pid {pid} birthed {total} tasks (processes={} threads={}), over {CLIENT_MAX_BIRTHS_KEY}={bound}", tree.processes, tree.threads));
                ClientBirthReading { pid, processes: tree.processes, threads: tree.threads, total, bound, ok, error }
            }
            None => {
                let error = Some(format!("hook client pid {pid} births unreadable from /proc ({CLIENT_MAX_BIRTHS_KEY}={bound})"));
                ClientBirthReading { pid, processes: 0, threads: 0, total: 0, bound, ok: false, error }
            }
        }
    }
}

impl ClientBirthStats {
    /// Count one reading already taken ([`ClientBirthReading::read`]): memory only, as everything under the stats lock is.
    pub(super) fn note(&mut self, reading: ClientBirthReading) {
        self.measured += 1;
        self.max_births = self.max_births.max(reading.total);
        if !reading.ok {
            self.over_bound += 1;
        }
        self.last = Some(reading);
    }

    pub(super) fn snapshot(&self, bound: u64) -> Value {
        let mut v = json!({"bound": bound, "measured": self.measured, "over_bound": self.over_bound, "max_births": self.max_births});
        if let (Some(last), Some(obj)) = (&self.last, v.as_object_mut()) {
            obj.insert("last".into(), json!(last));
        }
        v
    }
}

pub(super) fn estimate_tokens(text: &str, chars_per_token: i64) -> u64 {
    let per = if chars_per_token > 0 { chars_per_token as u64 } else { 4 };
    (text.chars().count() as u64).div_ceil(per)
}

pub(super) fn answer_tokens(stdout: &str, stderr: &str, chars_per_token: i64) -> u64 {
    estimate_tokens(stdout, chars_per_token) + estimate_tokens(stderr, chars_per_token)
}

pub(crate) fn token_budget(rows: Option<&Value>, event: &str) -> Option<i64> {
    rows.and_then(Value::as_array)?
        .iter()
        .filter_map(|row| {
            let text = match row {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let (name, rest) = text.split_once('=')?;
            (!name.is_empty() && name == event).then(|| rest.trim().parse::<i64>().ok()).flatten()
        })
        .next_back()
}

#[derive(Default)]
pub(super) struct RungStats {
    pub(super) calls: u64,
    pub(super) wall_ms: f64,
    pub(super) max_ms: f64,
    pub(super) read_bytes: u64,
    pub(super) max_read_bytes: u64,
}

impl RungStats {
    pub(super) fn add(&mut self, wall_ms: f64, read_bytes: u64) {
        self.calls += 1;
        self.wall_ms += wall_ms;
        if wall_ms > self.max_ms {
            self.max_ms = wall_ms;
        }
        self.read_bytes += read_bytes;
        if read_bytes > self.max_read_bytes {
            self.max_read_bytes = read_bytes;
        }
    }
}

#[derive(Default)]
pub(super) struct StatsInner {
    pub(super) served: u64,
    pub(super) denied: u64,
    pub(super) unavailable: u64,
    pub(super) deadline: u64,
    pub(super) failed: u64,
    pub(super) inflight_full: u64,
    pub(super) queue_full: u64,
    pub(super) after_only: u64,
    pub(super) after_only_duplicate: u64,
    pub(super) after_only_failed: u64,
    pub(super) after_only_invalid: u64,
    /// Answers settled once written, dropped because the write failed, and dropped unsettled past the bound.
    pub(super) settled: u64,
    pub(super) settle_dropped: u64,
    pub(super) settle_evicted: u64,
    /// Written answers of a call already settled (a redial of one attempt, both written): settled once.
    pub(super) settle_repeat: u64,
    pub(super) after_failed: u64,
    /// Slow-lane pieces discarded because the slow queue was saturated (`after_busy`).
    pub(super) after_busy: u64,
    pub(super) over_token_budget: u64,
    pub(super) devin_claude_copy: u64,
    /// Spells of unplaced Devin calls that outlasted `hooks.devin_unplaced_max_s` (`HooksDuty::devin_spell_over`).
    pub(super) devin_unplaced: u64,
    pub(super) adapter_here: BTreeMap<String, u64>,
    pub(super) adapter_adapted: BTreeMap<String, u64>,
    pub(super) adapter_context_dropped: BTreeMap<String, u64>,
    /// Calls of a tool the CLI has and its adapter has never heard of, by `<cli>:<tool>`.
    pub(super) adapter_unknown_tool: BTreeMap<String, u64>,
    /// Calls whose program cannot say whether a helper or the main session made them, by program ([`crate::helper`]).
    pub(super) helper_untold: BTreeMap<&'static str, u64>,
    pub(super) not_moved: BTreeMap<String, u64>,
    /// Each rule's deferrals (`not_moved:`), refused or skipped, by rule id ([`crate::deferral`]).
    pub(super) not_moved_rules: BTreeMap<String, u64>,
    pub(super) events: BTreeMap<String, EventStats>,
    pub(super) rungs: BTreeMap<String, RungStats>,
    pub(super) client_births: ClientBirthStats,
    pub(super) recent: VecDeque<(f64, f64, f64)>,
}

pub const RECENT_WALLS: usize = 512;

impl StatsInner {
    pub(super) fn note_event(&mut self, event: Event, wall_ms: f64, cpu_ms: f64, tokens: u64, budget: Option<i64>, read_bytes: u64) {
        let entry = self.events.entry(event.as_str().to_string()).or_default();
        entry.calls += 1;
        entry.wall_ms += wall_ms;
        entry.cpu_ms += cpu_ms;
        entry.tokens += tokens;
        entry.read_bytes += read_bytes;
        if budget.is_some_and(|budget| i128::from(tokens) > i128::from(budget)) {
            entry.over_budget += 1;
            self.over_token_budget += 1;
        }
    }

    pub(super) fn note_wall(&mut self, age_s: f64, wall_ms: f64, cpu_ms: f64) {
        if self.recent.len() >= RECENT_WALLS {
            self.recent.pop_front();
        }
        self.recent.push_back((age_s, wall_ms, cpu_ms));
    }

    pub(super) fn note_rungs(&mut self, timings: &[RungTiming]) {
        for t in timings {
            // A known rung is found by reference: no allocation per rung per call under the lock.
            match self.rungs.get_mut(&t.id) {
                Some(entry) => entry.add(t.wall_ms, t.read_bytes),
                None => self.rungs.entry(t.id.clone()).or_default().add(t.wall_ms, t.read_bytes),
            }
        }
    }

    pub(super) fn note_not_moved(&mut self, detail: &str) {
        let reason = detail
            .split_once(NOT_MOVED_PREFIX)
            .map(|(_, rest)| rest.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        *self.not_moved.entry(reason.to_string()).or_insert(0) += 1;
    }

    /// One rule's deferral of an answered call: counted by its cause, as a whole-call one is, and by the rule.
    pub(super) fn note_deferral(&mut self, deferral: &crate::deferral::Deferral) {
        *self.not_moved.entry(deferral.cause.clone()).or_insert(0) += 1;
        *self.not_moved_rules.entry(deferral.rule.clone()).or_insert(0) += 1;
    }

    pub(super) fn snapshot(&self, inflight: usize, apart: &ApartStats, started: Option<f64>, client_births_bound: u64) -> Value {
        let events: Map<String, Value> = self
            .events
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    json!({
                        "calls": v.calls,
                        "wall_ms": round4(v.wall_ms),
                        "cpu_ms": round4(v.cpu_ms),
                        "tokens": v.tokens,
                        "read_bytes": v.read_bytes,
                        "over_budget": v.over_budget,
                        "over_limit": v.over_limit,
                    }),
                )
            })
            .collect();
        let rungs: Map<String, Value> = self
            .rungs
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    json!({
                        "calls": v.calls,
                        "wall_ms": round4(v.wall_ms),
                        "max_ms": round4(v.max_ms),
                        "read_bytes": v.read_bytes,
                        "max_read_bytes": v.max_read_bytes,
                    }),
                )
            })
            .collect();
        json!({
            "served": self.served,
            "denied": self.denied,
            "unavailable": self.unavailable,
            "deadline": self.deadline,
            "failed": self.failed,
            "inflight": inflight,
            "inflight_full": self.inflight_full,
            "queue_full": self.queue_full,
            "abandoned": apart.abandoned_total,
            "abandoned_running": apart.abandoned_running,
            "abandoned_rejected": apart.rejected_total,
            "apart_threads_made": apart.threads_made,
            "apart_settling": apart.settling,
            "apart_reclaimed": apart.reclaimed_total,
            // A chain's wait for a rule lane (hooks.rulehost.pool_size): in its event's wall, in no rung's.
            "lane_wait": {
                "asks": apart.lane_asks,
                "waited": apart.lane_waited,
                "total_ms": round4(apart.lane_wait_us as f64 / 1000.0),
                "max_ms": round4(apart.lane_wait_max_us as f64 / 1000.0),
            },
            "after_only": self.after_only,
            "after_only_duplicate": self.after_only_duplicate,
            "after_only_failed": self.after_only_failed,
            "after_only_invalid": self.after_only_invalid,
            "settled": self.settled,
            "settle_dropped": self.settle_dropped,
            "settle_evicted": self.settle_evicted,
            "settle_repeat": self.settle_repeat,
            "after_failed": self.after_failed,
            "after_busy": self.after_busy,
            "over_token_budget": self.over_token_budget,
            "devin_claude_copy": self.devin_claude_copy,
            "devin_unplaced": self.devin_unplaced,
            "adapter_here": self.adapter_here,
            "adapter_adapted": self.adapter_adapted,
            "adapter_context_dropped": self.adapter_context_dropped,
            "adapter_unknown_tool": self.adapter_unknown_tool,
            "helper_untold": self.helper_untold,
            "not_moved": self.not_moved,
            "not_moved_rules": self.not_moved_rules,
            "events": Value::Object(events),
            "rungs": Value::Object(rungs),
            "client_births": self.client_births.snapshot(client_births_bound),
            "pid": std::process::id(),
            "at": UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0),
            "started": started,
        })
    }
}

pub(super) struct InflightGuard<'a>(pub(super) &'a AtomicUsize);

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) fn interpreter() -> Value {
    let executable = fleetd_infra::proc::own_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    json!({"version": "rust", "free_threaded": false, "gil": false, "threads_inherit_context": false, "ok": true,
           "executable": executable, "line": format!("rust fleetd-hooks {}", env!("CARGO_PKG_VERSION"))})
}

/// One staged answer: its settle token, the settlement, the seat/refusal its live delivery notes, and
/// the after-work journal key its `pending` row was marked under (`Some` only while `afterfx_staged`
/// holds the answer — the drain leaves those keys alone until `settled` says delivered or not).
pub(super) type StagedEntry = (String, Settlement, Option<String>, Option<String>, Option<String>, Option<crate::settle::prompt::HintReservation>);

/// One after-work key's apply slot (`afterfx_inflight`'s value): a second settle of the same key waits on `finished`/`cv` rather than running beside the holder.
#[derive(Default)]
pub(super) struct AfterfxApply {
    pub(super) finished: Mutex<bool>,
    pub(super) cv: Condvar,
}

/// What [`HooksDuty::claim_afterfx`] answered: the slot this caller now holds (its guard's drop
/// signals waiters and frees the key), or that another apply held it and has finished — the caller
/// re-reads the once-gates before claiming again.
pub(super) enum AfterfxClaim<'a> {
    Held(AfterfxHeld<'a>),
    Waited,
}

/// A held after-work slot: dropping it marks the apply finished — waking same-key waiters — and
/// frees the key for the next claim. Drop runs even on a panic inside the apply, so a waiter never
/// sleeps on a dead holder.
pub(super) struct AfterfxHeld<'a> {
    pub(super) duty: &'a HooksDuty,
    pub(super) key: String,
    pub(super) apply: Arc<AfterfxApply>,
}

impl Drop for AfterfxHeld<'_> {
    fn drop(&mut self) {
        *self.apply.finished.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.apply.cv.notify_all();
        self.duty
            .afterfx_inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

/// Bounded FIFO-evicting key set with O(1) lookup, insert, and eviction.
/// Keeps `HooksDuty::after_seen` and `HooksDuty::after_done` lock holds O(1) on every post-answer
/// `settled()` call instead of scanning `after_seen_cap` (4096) heap strings linearly under a
/// global mutex while `handle_policy()` continues admitting new connections.
#[derive(Default)]
pub(super) struct RingSet {
    pub(super) order: VecDeque<Arc<str>>,
    pub(super) index: HashSet<Arc<str>>,
}

impl RingSet {
    pub(super) fn contains(&self, key: &str) -> bool {
        self.index.contains(key)
    }

    pub(super) fn insert(&mut self, key: &str, cap: usize) -> bool {
        if self.index.contains(key) {
            return false;
        }
        let arc: Arc<str> = Arc::from(key);
        self.index.insert(Arc::clone(&arc));
        self.order.push_back(arc);
        let cap = cap.max(1);
        while self.order.len() > cap {
            if let Some(old) = self.order.pop_front() {
                self.index.remove(&old);
            }
        }
        true
    }

    pub(super) fn len(&self) -> usize {
        self.order.len()
    }

    pub(super) fn heap_bytes(&self) -> u64 {
        let slots = self
            .order
            .capacity()
            .saturating_add(self.index.capacity())
            .saturating_mul(std::mem::size_of::<Arc<str>>());
        let strings: usize = self
            .order
            .iter()
            .map(|s| s.len().saturating_add(2 * std::mem::size_of::<usize>()))
            .sum();
        slots.saturating_add(strings) as u64
    }
}


impl HooksDuty {
    pub(super) fn handle_stats(&self) -> Result<Value, Refusal> {
        Ok(self.stats())
    }

    pub fn stats(&self) -> Value {
        let inflight = self.inflight.load(Ordering::SeqCst);
        let apart = self.host.apart_stats();
        let bound = client_max_births_per_call(&self.host.config().settings);
        let after_waiting = self.after_pool().short_snapshot();
        let after_slow_waiting = self.after_pool().slow_snapshot();
        let rungs_table = self.host.rungs_table_json();
        let friction_tick = self
            .friction_tick_report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        // process_started queries the OS process clock before taking the lock every hook call takes.
        let started = process_started();
        let mut stats = {
            let st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            st.snapshot(inflight, &apart, started, bound)
        };
        if let Some(out) = stats.as_object_mut() {
            out.insert("rules".into(), fleetd_store::store_jit::owner_stats(&self.host.config().global_dir));
            out.insert("interpreter".into(), interpreter());
            out.insert("after_waiting".into(), after_waiting);
            out.insert("after_slow_waiting".into(), after_slow_waiting);
            out.insert("fire_observation".into(), self.fire_observer.stats());
            out.insert(
                "afterfx_inflight".into(),
                json!(self.afterfx_inflight.lock().unwrap_or_else(|e| e.into_inner()).len()),
            );
            out.insert("rungs_table".into(), rungs_table);
            out.insert("friction_tick".into(), json!(friction_tick));
            let tail = self.tail_summary();
            out.insert("tail_fronts".into(), tail);
            let made = self.host.engine_counts();
            out.insert("rulehost_made".into(), json!({"runtimes": made.runtimes, "worlds": made.worlds, "modules": made.modules, "fact_hosts": made.fact_hosts}));
            out.insert("heap_census".into(), crate::quickjs::hooks_heap_census(self.host.engine_heap_census()));
            out.insert("synced_replaces".into(), json!(fleetd_infra::fs::synced_replaces()));
            out.insert("memory_duplicates_cache".into(), crate::facts::memory::cache_stats());
            let (bodies, bytes) = fleetd_store::settings::products::settings_doc_read_stats();
            let (global_bodies, global_bytes) =
                fleetd_store::settings::products::settings_doc_read_stats_for(&self.host.config().global_dir);
            out.insert(
                "settings_doc_reads".into(),
                json!({"bodies": bodies, "bytes": bytes, "global_bodies": global_bodies, "global_bytes": global_bytes}),
            );
        }
        stats
    }

    /// Whether door notes still reach seats (`door_index::health`), for duty 5's `door notes` row.
    pub fn door_notes(&self) -> fleetd_bones::stack_pass::hub::DoorNotes {
        crate::door_index::health(&self.host.config().global_dir, &self.host.live_settings(), crate::tailmeter::epoch_now())
    }

    /// The front's tail meter summary (`hook.stats` `tail_fronts`), read by duty 5's `hook steady-state p99` bar.
    pub fn tail_summary(&self) -> Value {
        self.tail.lock().unwrap_or_else(|e| e.into_inner()).summary(crate::tailmeter::epoch_now())
    }

    pub fn recent_calls(&self) -> (f64, Vec<(f64, f64, f64)>) {
        let st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        (self.started.elapsed().as_secs_f64(), st.recent.iter().copied().collect())
    }

    pub(super) fn note_tail(&self, wall_ms: f64, handed_back: bool) {
        let age_s = self.started.elapsed().as_secs_f64();
        self.tail.lock().unwrap_or_else(|e| e.into_inner()).note(crate::tailmeter::epoch_now(), age_s, wall_ms, handed_back);
    }

    pub(super) fn record_unavailable(&self, detail: Option<&str>) {
        let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        st.unavailable += 1;
        if let Some(d) = detail {
            if d.contains(NOT_MOVED_PREFIX) {
                st.note_not_moved(d);
            }
        }
    }
}

