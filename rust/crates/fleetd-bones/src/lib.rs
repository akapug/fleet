//! Duty 5: bones kernel + timers.

#![forbid(unsafe_code)]

#[cfg(test)]
#[path = "../../../testsupport/census_row.rs"]
mod census_row;
pub mod afterloss;
pub mod bnw;
pub mod clock;
pub mod dead_trigger;
pub mod desktop_wake;
pub mod flips;
pub mod heal;
pub mod holder;
pub mod health_passes;
pub mod kernel;
pub mod latch;
pub mod land_passes;
pub mod lane_passes;
pub mod lanecap_sample;
pub mod loops;
pub mod ops_passes;
pub mod outbound;
pub mod panehost;
pub mod precompute;
pub mod pressure;
pub mod q;
pub mod registry;
pub mod rollout;
mod rollout_alias;
pub mod row_block;
pub mod say;
pub mod seat_passes;
pub mod sensors;
pub mod settings;
pub mod stack_pass;
pub mod tails;
pub mod threads;
pub mod trace;
pub mod waits;
pub mod work_passes;

use clock::{hold, Book, Command, JobBook, Mount, Outcome, Shared};
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use kernel::{Held, Kernel, Obligation, RemedyFn, Settle, State};
use loops::Loops;
use registry::Registration;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// The duty this crate owns, as PLAN.md names it.
pub const DUTY: &str = "bones kernel + timers";

/// The `cli.run` verbs this duty answers (their CLI ledger rows name duty 5: ledger/duty5.jsonl).
pub const VERBS: [&str; 3] = ["q", "jobs", "heal"];

/// The clock's counters, for a reader that is not `fleet q clock`.
#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub wakeups: u64,
    pub runs: u64,
    pub clock_cpu: Option<Duration>,
}

/// The kernel running in this server: the clock thread, the registrations and the obligations.
pub struct Bones {
    root: std::path::PathBuf,
    shared: Arc<Shared>,
    kernel: Arc<Kernel>,
    regs: Vec<Registration>,
    loops: Loops,
    heal: Option<heal::Fold>,
    /// Duty 4's measured checkout, bound by the front once duty 4 composes (`bind_measured`): what self-healing reads.
    measured: Arc<Mutex<Option<land_passes::Measured>>>,
    /// Duty 2's seat-scoped mood clause (`moodsub::mount`), bound via `bind_pulse_mood` for `fleet q pulse`.
    pulse_mood: Arc<Mutex<Option<loops::SeatClause>>>,
    /// Why a seat cannot answer now (duty 2's rest, archive and roster), bound via `bind_away`: whom a duty asks (holder.rs).
    away: Arc<Mutex<Option<holder::Away>>>,
    keeper: Arc<Mutex<Option<holder::Keeper>>>,
    /// Keyed DM door for `retro-complete` breach pages (`bind_retro_tell`), bound by the front.
    retro_tell: Arc<Mutex<Option<bnw::Tell>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// Cheap in-memory reader of a clock job's newest pass sub-step timings (`Ctx::time_part`).
pub type PassPartsRead = Arc<dyn Fn(&str) -> Vec<clock::PartSpent> + Send + Sync>;

impl Bones {
    /// Start the clock on a state root: read the settings, register every ledger job (none of them mounted), open the
    /// outcome record. Nothing runs until a body is mounted or an obligation opens.
    pub fn start(state_root: &Path) -> Result<Bones, String> {
        Bones::start_in(state_root, &|k: &str| std::env::var(k).ok())
    }

    /// `start` for the front: nothing runs until the front serves (`Duty::serving`), so composing the server (each
    /// mount waits on the clock's answer) never waits on a pass's run.
    pub fn start_held(state_root: &Path) -> Result<Bones, String> {
        Bones::start_with(state_root, &|k: &str| std::env::var(k).ok(), true)
    }

    /// `start` with the process environment read through `env` (the fab home, the machine user).
    pub fn start_in(state_root: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<Bones, String> {
        Bones::start_with(state_root, env, false)
    }

    pub fn compose(state_root: &Path) -> Result<Bones, String> {
        Bones::compose_in(state_root, &|k: &str| std::env::var(k).ok())
    }

    /// `compose` with the process environment read through `env`.
    pub fn compose_in(state_root: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<Bones, String> {
        Bones::build(state_root, env, false, true, None)
    }

    /// `start` for the front with `retro-complete`'s paging door already bound before the clock starts
    /// (zero race even when `held` is false).
    pub fn start_with_retro_tell(state_root: &Path, held: bool, retro_tell: bnw::Tell) -> Result<Bones, String> {
        Bones::build(state_root, &|k: &str| std::env::var(k).ok(), held, false, Some(retro_tell))
    }

    fn start_with(state_root: &Path, env: &dyn Fn(&str) -> Option<String>, held: bool) -> Result<Bones, String> {
        Bones::build(state_root, env, held, false, None)
    }

    /// The one build behind `start*` and `compose*`: `muted` books the shared half with no clock thread (clock::compose);
    /// otherwise the clock starts held back until the front serves when `held`.
    fn build(
        state_root: &Path,
        env: &dyn Fn(&str) -> Option<String>,
        held: bool,
        muted: bool,
        retro_tell: Option<bnw::Tell>,
    ) -> Result<Bones, String> {
        let settings = settings::Settings::load(state_root)?;
        let regs = registry::registrations()?;
        let services = registry::job_services()?;
        let mut jobs = BTreeMap::new();
        for r in &regs {
            let own = matches!(r.kind.as_str(), "kernel-clock" | "kernel-settle");
            jobs.insert(
                r.id.clone(),
                JobBook {
                    duty: r.duty(),
                    kind: r.kind.clone(),
                    doc: r.prior_source.clone().unwrap_or_default(),
                    mounted: own,
                    ledgered: true,
                    inputs: Vec::new(),
                    runs: 0,
                    last: None,
                    last_act: None,
                    cases_seen: 0,
                    cases_acted: 0,
                    unacted_cases: 0,
                    unacted_detail: None,
                    cost: Default::default(),
                    worker: Default::default(),
                    due: None,
                    period: None,
                    mounted_at: None,
                    queryable: false,
                    look: r.looks(),
                    offload: r.offloads(),
                    more: None,
                    no_body: r.no_body(&services),
                },
            );
        }
        let now = Instant::now();
        let book = Book {
            jobs,
            inputs: BTreeMap::new(),
            ring: VecDeque::new(),
            seq: 0,
            wakeups: 0,
            runs: 0,
            clock_tid: None,
            started: now,
            rested_at: now,
            rest_cpu_from: None,
            error: None,
            running: Default::default(),
        };
        let outcomes = state_root.join(settings::OUTCOMES_FILE);
        let lock_wait = (settings::OUTCOMES_LOCK_WAIT, settings::OUTCOMES_LOCK_POLL);
        let kernel = Arc::new(Kernel::open(
            outcomes,
            kernel::registered_remedies(&regs),
            lock_wait,
        ));
        let live = settings::Live::new(state_root, &settings);
        let (shared, thread) = if muted {
            (clock::compose(settings, live, book)?, None)
        } else {
            let (shared, thread) = clock::start(settings, live, book, held)?;
            (shared, Some(thread))
        };
        let reader_settings = loops::settings_from(
            &shared.settings.values,
            (settings::OUTCOMES_LOCK_WAIT, settings::OUTCOMES_LOCK_POLL),
        );
        let machine = loops::machine_user(env);
        let fab = fleetd_infra::fabhome::fab_home_in(env).map(|h| h.join("_global"));
        let fold = shared.settings.heal_enabled.then(tails::Fold::default);
        let healing = shared.settings.heal_enabled.then(heal::Fold::default);
        let loops = Loops::new(state_root.to_path_buf(), fab.clone(), reader_settings.clone(), fold.clone()).live(shared.live.clone());
        let bones = Bones {
            root: state_root.to_path_buf(),
            shared,
            kernel,
            regs,
            loops,
            heal: healing.clone(),
            measured: Arc::new(Mutex::new(None)),
            pulse_mood: Arc::new(Mutex::new(None)),
            away: Arc::default(),
            keeper: Arc::default(),
            retro_tell: Arc::new(Mutex::new(retro_tell)),
            thread: Mutex::new(thread),
        };
        tails::mount(&bones, fold.as_ref(), healing.as_ref(), fab.as_deref(), machine.as_deref(), &reader_settings)?;
        work_passes::mount_retro(&bones)?;
        bones.mount(clock::FILE_WATCH, clock::file_watch(clock::WATCH_REVALIDATE))?;
        Ok(bones)
    }

    pub fn bind_measured(&self, measured: land_passes::Measured) {
        *hold(&self.measured) = Some(measured);
        if hold(&self.shared.book).jobs.get("timer:kernel:deferred:heal").is_some_and(|j| j.mounted) {
            let _ = self.ask("timer:kernel:deferred:heal");
        }
    }

    /// The bound measured checkout, None before the front binds it.
    pub fn measured(&self) -> Option<land_passes::Measured> {
        hold(&self.measured).clone()
    }

    pub fn note_test_front_gated(&self, ids: &[&str]) {
        let mut book = hold(&self.shared.book);
        for id in ids {
            if let Some(j) = book.jobs.get_mut(*id) {
                j.no_body = Some(Outcome::NotMounted("".into()));
            }
        }
    }

    /// Shared live cell for the measured checkout so `DeferredHeal` sees bindings made after `heal::mount`.
    pub(crate) fn measured_cell(&self) -> Arc<Mutex<Option<land_passes::Measured>>> {
        Arc::clone(&self.measured)
    }

    pub fn bind_pulse_mood(&self, clause: loops::SeatClause) {
        *hold(&self.pulse_mood) = Some(clause);
    }

    /// Bind duty 2's answer to why a seat cannot answer now; unbound, every named seat is asked.
    pub fn bind_away(&self, away: holder::Away) {
        *hold(&self.away) = Some(away);
    }

    /// Bind duty 2's answer to whose a path is; unbound, a duty no setting names a seat for is the lead's.
    pub fn bind_keeper(&self, keeper: holder::Keeper) {
        *hold(&self.keeper) = Some(keeper);
    }

    /// Bind the keyed DM door used when a `retro-complete/<id>` duty breaches without a close row.
    pub fn bind_retro_tell(&self, tell: bnw::Tell) {
        *hold(&self.retro_tell) = Some(tell);
    }

    /// Shared live cell for `retro-complete`'s paging door so `mount_retro` sees bindings made after start.
    pub(crate) fn retro_tell_cell(&self) -> Arc<Mutex<Option<bnw::Tell>>> {
        Arc::clone(&self.retro_tell)
    }

    /// Whom a duty asks, over this kernel's settings file and the `bind_away` and `bind_keeper` answers, each read at the ask.
    pub fn duties(&self) -> holder::Duties {
        let (away, keeper) = (Arc::clone(&self.away), Arc::clone(&self.keeper));
        holder::Duties::new(&self.root, Arc::new(move |seat: &str| {
            let away = hold(&away).clone();
            away.and_then(|f| f(seat))
        }), Arc::new(move |path: &str| {
            let keeper = hold(&keeper).clone();
            keeper.and_then(|f| f(path))
        }))
    }

    /// Shared live cell for the pulse mood clause so `mount_pulse` sees bindings made before or after it.
    pub(crate) fn pulse_mood_cell(&self) -> Arc<Mutex<Option<loops::SeatClause>>> {
        Arc::clone(&self.pulse_mood)
    }

    /// Cheap in-memory reader of the newest pass's named sub-step timings for `job` (`Ctx::time_part`).
    pub fn pass_parts_reader(&self) -> PassPartsRead {
        let shared = Arc::clone(&self.shared);
        Arc::new(move |job: &str| {
            clock::hold(&shared.pass_records)
                .iter()
                .rev()
                .find(|r| r.name == job && !r.parts.is_empty())
                .map(|r| r.parts.clone())
                .unwrap_or_default()
        })
    }

    /// Mount a body on a ledger registration (its owner's call). A job the ledger does not hold, or one mounted already,
    /// is refused: one owner per job, and the clock and the ledger never disagree.
    pub fn mount(&self, id: &str, m: Mount) -> Result<(), String> {
        self.mounter().mount(id, m)
    }

    pub fn mounter(&self) -> Mounter {
        Mounter { shared: Arc::clone(&self.shared) }
    }

    /// Mount a projection: a body `fleet q <name>` reads (`Body::query`).
    pub fn mount_trace(&self, sources: trace::Sources) -> Result<(), String> {
        let body = trace::View::new(sources, Arc::clone(&self.shared), &self.root);
        self.project("trace", 5, Mount { inputs: Vec::new(), due_in: None, at_start: false, doc: trace::DOC.into(), body: Box::new(body) })
    }

    pub fn project(&self, name: &str, duty: u8, m: Mount) -> Result<(), String> {
        if q::BUILT_IN.contains(&name) {
            return Err(format!("{name} is the kernel's own read"));
        }
        let id = format!("q:{name}");
        if hold(&self.shared.book).jobs.contains_key(&id) {
            return Err(format!("projection {name} is owned already"));
        }
        mount_body(&self.shared, &id, m, Some(("projection", Some(duty), false)))
    }

    /// Run a job now, its trigger `asked`. A registration with no body mounted answers not_implemented with its duty.
    /// A muted kernel (`compose`) has no clock to run it: the ask refuses rather than answer a run that never comes.
    pub fn ask(&self, id: &str) -> Result<(), String> {
        if !hold(&self.shared.book).jobs.contains_key(id) {
            return Err(format!("{id}: no such job"));
        }
        if self.shared.muted {
            return Err(format!("{id}: the kernel is not mounted (Bones::compose)"));
        }
        self.shared.command(Command::Ask(id.to_string()))
    }

    pub fn post(&self, kind: &str, key: &str, data: Value) -> Result<(), String> {
        self.poster().post(kind, key, data)
    }

    /// A handle another duty keeps to post events (`Bones::post`) from its own threads.
    pub fn poster(&self) -> Poster {
        Poster { shared: Arc::clone(&self.shared) }
    }

    pub fn emit(&self, etype: &str, key: &str, data: Value) -> Result<(), String> {
        // The event goes to the jobs that declared its kind with its key and data (Command::Heard, the width lane's one
        // event path: Bones::post and ctx.emit), never as a bare kind.
        let event = hold(&self.shared.book).emit(self.shared.settings.ring_events, etype.into(), key.into(), data, "kernel");
        self.shared.command(Command::Heard(vec![event]))
    }

    /// Mount a remedy body. One owner per name.
    pub fn remedy(&self, name: &str, idempotent: bool, f: RemedyFn) -> Result<(), String> {
        self.kernel.remedy(name, idempotent, f)
    }

    /// Shared `say(kind, about, to, text, still)` episode ledger in the obligation kernel.
    pub fn say_book(&self) -> say::SayBook {
        self.kernel.say_book()
    }

    /// Open an obligation, once per id (an id open already answers false and changes nothing). It is settled when its
    /// deadline comes due or one of its inputs moves.
    pub fn obligate(&self, ob: Obligation) -> Result<bool, String> {
        self.opener().obligate(ob)
    }

    /// A handle a job keeps to open obligations itself (a subscription's fire), on the clock thread or off it.
    pub fn opener(&self) -> Opener {
        Opener {
            shared: Arc::clone(&self.shared),
            kernel: Arc::clone(&self.kernel),
        }
    }

    /// The heal projection the tails fold, or None while `heal.enabled` is off.
    pub fn healing(&self) -> Option<&heal::Fold> {
        self.heal.as_ref()
    }

    /// The state root this kernel was started on.
    pub fn state_root(&self) -> &Path {
        &self.root
    }

    /// The settings as the file stands at each read, for a body or a closure that outlives its mount (`settings::Live`).
    pub fn live(&self) -> settings::Live {
        self.shared.live.clone()
    }

    /// The settings the clock started with, never read again: right for a mount's own shape only (`live` for the rest).
    pub fn settings(&self) -> &settings::Settings {
        &self.shared.settings
    }

    pub fn job_costs(&self) -> impl Fn() -> stack_pass::hub::Totals + Send + Sync + 'static {
        let shared = Arc::clone(&self.shared);
        move || {
            hold(&shared.book)
                .jobs
                .iter()
                .map(|(id, j)| (id.clone(), (j.cost.cpu.as_secs_f64(), j.cost.calls, j.cost.first.as_secs_f64())))
                .collect()
        }
    }

    /// Mounted periodic jobs' last completion, mount time, failure reason, and armed interval, off the clock's book:
    /// what the stack's hub look judges `timed passes` from (`stack_pass::hub`).
    pub fn timed_passes(&self) -> impl Fn() -> Vec<stack_pass::hub::TimedPass> + Send + Sync + 'static {
        let shared = Arc::clone(&self.shared);
        move || {
            hold(&shared.book)
                .jobs
                .iter()
                .filter_map(|(id, j)| {
                    if !j.mounted
                        || j.queryable
                        || matches!(j.kind.as_str(), "obligation" | "projection" | "kernel-clock" | "kernel-settle")
                    {
                        return None;
                    }
                    let period_s = j.period?.as_secs_f64();
                    if !period_s.is_finite() || period_s <= 0.0 {
                        return None;
                    }
                    let last_at = j.last.as_ref().map(|r| kernel::secs(r.at));
                    let started_at = j.mounted_at.map(kernel::secs);
                    let failed = j.last.as_ref().and_then(|r| match &r.outcome {
                        Outcome::Failed(why) => Some(why.clone()),
                        _ => None,
                    });
                    Some(stack_pass::hub::TimedPass {
                        id: id.clone(),
                        last_at,
                        started_at,
                        failed,
                        period_s,
                    })
                })
                .collect()
        }
    }

    pub fn job(&self, id: &str) -> Option<JobBook> {
        hold(&self.shared.book).jobs.get(id).cloned()
    }

    pub fn held(&self, id: &str) -> Option<Held> {
        hold(&self.kernel.held).get(id).cloned()
    }

    /// Every retained obligation in the kernel (pruned to `bones.retain_days`), as `(id, Held)`.
    pub fn held_obligations(&self) -> Vec<(String, Held)> {
        self.kernel.prune(self.shared.settings.retain);
        hold(&self.kernel.held)
            .iter()
            .map(|(id, h)| (id.clone(), h.clone()))
            .collect()
    }

    pub fn stat(&self) -> Stat {
        let book = hold(&self.shared.book);
        Stat {
            wakeups: book.wakeups,
            runs: book.runs,
            clock_cpu: book.clock_tid.and_then(fleetd_infra::proc::task_cpu),
        }
    }

    pub fn registrations(&self) -> &[Registration] {
        &self.regs
    }

    /// Answer one `cli.run` verb of this duty: `q`, `jobs` or `heal`.
    pub fn cli(&self, words: &[String]) -> CliAnswer {
        self.cli_as(words, None)
    }

    /// Answer one `cli.run` verb of this duty as `by` (the proved acting seat name, for `fleet heal judge`).
    pub fn cli_as(&self, words: &[String], by: Option<&str>) -> CliAnswer {
        q::cli(&self.shared, &self.kernel, &self.regs, &self.keeper, (&self.loops, self.heal.as_ref()), words, by)
    }

    pub fn job_beats(&self, now_s: f64) -> q::JobBeats {
        q::job_beats(&self.shared, &self.kernel, &self.regs, &self.keeper, now_s)
    }

    /// Inventory this resident's mounted projections, registered sources, and unclassified files
    /// under `self.root` and `fab_global` without following symlinks (`fab projections`).
    pub fn projections_inventory(&self, fab_global: &Path) -> Value {
        q::projections_inventory(&self.shared, &self.root, fab_global)
    }

    /// Start the runs a held clock (`start_held`) kept back; a clock started open has none, and a second open is a no-op.
    pub fn open(&self) {
        let _ = self.shared.command(Command::Open);
    }

    /// End the clock thread and wait for it.
    pub fn stop(&self) {
        if let Some(t) = hold(&self.thread).take() {
            if self.shared.command(Command::Stop).is_ok() {
                let _ = t.join();
            }
        }
    }
}

/// Mounts a body on a ledger registration for a job that holds it (`Bones::mounter`): one owner per job, as `Bones::mount`.
#[derive(Clone)]
pub struct Mounter {
    shared: Arc<Shared>,
}

impl Mounter {
    /// Mount a body on a ledger registration. A job the ledger does not hold, or one mounted already, is refused.
    pub fn mount(&self, id: &str, m: Mount) -> Result<(), String> {
        {
            let book = hold(&self.shared.book);
            match book.jobs.get(id) {
                None => return Err(format!("{id}: no such job in ledger/duty5.jsonl")),
                Some(j) if j.mounted => return Err(format!("{id} is mounted already")),
                Some(j) if matches!(j.no_body, Some(Outcome::Dropped(_))) => {
                    return Err(format!("{id} is dropped by the owner: it takes no body"));
                }
                Some(_) => {}
            }
        }
        mount_body(&self.shared, id, m, None)
    }

    /// Wake a mounted job now (`Command::Ask`) from a handle that outlives `&Bones`.
    pub(crate) fn ask(&self, id: &str) -> Result<(), String> {
        if !hold(&self.shared.book).jobs.get(id).is_some_and(|j| j.mounted) {
            return Err(format!("{id}: not mounted"));
        }
        if self.shared.muted {
            return Err(format!("{id}: the kernel is not mounted (Bones::compose)"));
        }
        self.shared.command(Command::Ask(id.to_string()))
    }
}

/// Posts the server's own events into the kernel (`Bones::poster`).
#[derive(Clone)]
pub struct Poster {
    shared: Arc<Shared>,
}

impl Poster {
    /// `Bones::post`: the event into the ring at once, then handed to the jobs that declared its kind at the clock's turn.
    pub fn post(&self, kind: &str, key: &str, data: Value) -> Result<(), String> {
        let event = hold(&self.shared.book).emit(self.shared.settings.ring_events, kind.into(), key.into(), data, "front");
        self.shared.command(Command::Heard(vec![event]))
    }
}

/// Opens obligations for a job that holds it (`Bones::opener`). From the clock thread the mount is taken at the clock's
/// next turn, never waited on: the clock cannot answer a mount while it runs the job that asked.
#[derive(Clone)]
pub struct Opener {
    shared: Arc<Shared>,
    kernel: Arc<Kernel>,
}

impl Opener {
    /// Shared `say(kind, about, to, text, still)` episode ledger in the obligation kernel.
    pub fn say_book(&self) -> say::SayBook {
        self.kernel.say_book()
    }

    pub fn say(
        &self,
        kind: &str,
        about: &str,
        to: &str,
        text: &str,
        still: &say::Still,
        deliver: impl FnMut(&say::Delivery<'_>) -> Result<(), String>,
    ) -> Result<say::SayOutcome, String> {
        self.kernel.say(kind, about, to, text, still, deliver)
    }

    /// An obligation is as old as what it is about, not as the process that opened it (a restart opens it anew).
    pub fn opened_since(&self, id: &str, at: std::time::SystemTime) {
        if let Some(held) = hold(&self.kernel.held).get_mut(id) {
            held.opened_at = held.opened_at.min(at);
        }
    }

    /// [`Opener::obligate`], over a discharged obligation of the same id that is still held for the record: for an id
    /// that names a standing subject, whose next report is a new debt. An open or breached one is left as it is.
    pub fn obligate_over_discharged(&self, ob: Obligation) -> Result<bool, String> {
        kernel::drop_discharged(&self.kernel, &ob.id);
        self.obligate(ob)
    }

    /// Open an obligation, once per id (an id open already answers false and changes nothing). It is settled when its
    /// deadline comes due or one of its inputs moves.
    pub fn obligate(&self, ob: Obligation) -> Result<bool, String> {
        if kernel::is_open(&self.kernel, &ob.id) {
            return Ok(false);
        }
        let opened_at = clock::now_system_time();
        hold(&self.kernel.held).insert(
            ob.id.clone(),
            Held {
                owner: ob.owner.clone(),
                deadline: ob.deadline,
                opened_at,
                remedy: ob.remedy.clone(),
                why: ob.why.clone(),
                state: State::Open,
                closed_at: None,
                result: None,
            },
        );
        let due_in = ob
            .deadline
            .duration_since(opened_at)
            .unwrap_or(Duration::ZERO);
        let settle = Settle {
            kernel: Arc::clone(&self.kernel),
            id: ob.id.clone(),
            owner: ob.owner,
            remedy: ob.remedy.clone(),
            args: ob.args,
            why: ob.why.clone(),
            keep_breached: ob.keep_breached,
            revisable: ob.revisable,
            deadline: ob.deadline,
            discharge: ob.discharge,
            tries: 0,
        };
        let m = Mount {
            inputs: ob.inputs,
            due_in: Some(due_in),
            at_start: false,
            doc: ob.why,
            body: Box::new(settle),
        };
        let mut book = hold(&self.shared.book);
        book.emit(
            self.shared.settings.ring_events,
            "obligation.opened".into(),
            ob.id.clone(),
            serde_json::json!({"id": ob.id, "remedy": ob.remedy}),
            "kernel",
        );
        drop(book);
        mount_body(
            &self.shared,
            &format!("obligation:{}", ob.id),
            m,
            Some(("obligation", Some(5), false)),
        )?;
        Ok(true)
    }

    /// The kernel's record of an obligation, open or closed.
    pub fn held(&self, id: &str) -> Option<Held> {
        hold(&self.kernel.held).get(id).cloned()
    }

    pub fn reown(&self, id: &str, owner: &str) {
        if let Some(h) = hold(&self.kernel.held).get_mut(id) {
            h.owner = owner.to_string();
        }
    }

    /// `reown` an obligation still open on another seat: its recovery asks the seat its own page asks.
    pub(crate) fn follow(&self, id: &str, owner: &str) {
        if self.held(id).is_some_and(|h| h.state == State::Open && h.owner != owner) {
            self.reown(id, owner);
        }
    }
}

/// Book a body under `id` and hand its inputs to the clock. Off the clock thread this waits for the clock's answer; on it
/// (a job opening an obligation) the clock takes the mount at its next turn, so the answer is not waited for.
fn mount_body(
    shared: &Shared,
    id: &str,
    m: Mount,
    new: Option<(&str, Option<u8>, bool)>,
) -> Result<(), String> {
    let queryable = id.starts_with("q:");
    {
        let mut book = hold(&shared.book);
        let job = book.jobs.entry(id.to_string()).or_insert_with(|| JobBook {
            duty: new.and_then(|n| n.1),
            kind: new.map_or("job", |n| n.0).to_string(),
            doc: String::new(),
            mounted: false,
            ledgered: new.is_some_and(|n| n.2),
            inputs: Vec::new(),
            runs: 0,
            last: None,
            last_act: None,
            cases_seen: 0,
            cases_acted: 0,
            unacted_cases: 0,
            unacted_detail: None,
            cost: Default::default(),
            worker: Default::default(),
            due: None,
            period: None,
            mounted_at: None,
            queryable,
            look: false,
            offload: false,
            more: None,
            no_body: None,
        });
        job.mounted = true;
        job.mounted_at = Some(clock::now_system_time());
        job.doc = m.doc.clone();
    }
    hold(&shared.bodies).insert(id.to_string(), Arc::new(Mutex::new(m.body)));
    if shared.muted {
        let ids: Vec<String> = m.inputs.iter().map(|i| i.id()).collect();
        let mut book = hold(&shared.book);
        if let Some(job) = book.jobs.get_mut(id) {
            job.inputs = ids;
            job.period = m.due_in;
            job.due = m.due_in.and_then(|d| clock::now_system_time().checked_add(d));
        }
        for input in &m.inputs {
            book.inputs.entry(input.id()).or_default().jobs.push(id.to_string());
        }
        return Ok(());
    }
    // A body nothing triggers (no input, no deadline, no start run: a projection read on demand) never wakes the clock.
    if m.inputs.is_empty() && m.due_in.is_none() && !m.at_start {
        return Ok(());
    }
    let (reply, answer) = mpsc::channel();
    shared.command(Command::Mount {
        id: id.to_string(),
        inputs: m.inputs,
        due_in: m.due_in,
        at_start: m.at_start,
        reply,
    })?;
    let on_clock = hold(&shared.book).clock_tid.is_some_and(|t| fleetd_infra::proc::thread_id() == Some(t));
    if on_clock {
        return Ok(());
    }
    let asked = std::time::Instant::now();
    let answered = answer.recv().map_err(|_| "the bones clock is not running".to_string())?;
    let waited = asked.elapsed();
    if waited >= SLOW {
        eprintln!("fleetd-bones: mount {id} waited {:.2} s for the clock's answer", waited.as_secs_f64());
    }
    answered
}

/// A mount wait or a run this long is said on stderr: a start held behind the clock names what held it.
const SLOW: std::time::Duration = std::time::Duration::from_millis(500);

/// Duty 5 on the front's seam: its verbs ride `cli.run`; it answers no op of its own yet.
impl Duty for Bones {
    fn number(&self) -> u8 {
        5
    }

    /// The kernel's resident state: every mounted body's own census and the clock's book (crate::clock), the held
    /// obligations and their recorded outcomes, the loop ratings and self-healing's fold.
    fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        use fleetd_infra::heap::Reading;
        let mut out = self.shared.census();
        out.extend(self.kernel.census());
        if let Some(fold) = self.loops.fold() {
            out.push(Reading::new("bones.loops", "loops/ratings.rs:LoopState", "loops.window (pruned each fold)").read(&fold, |r, state| {
                let (entries, bytes) = state.census();
                r.entries(entries).bytes(bytes)
            }));
        }
        if let Some(heal) = &self.heal {
            out.push(
                Reading::new("bones.heal", "heal.rs:HealState", "heal.window_days")
                    .read(heal, |r, state| r.entries(state.census_entries()).bytes(fleetd_infra::heap::bytes_of(state))),
            );
        }
        out
    }

    fn ops(&self) -> &[&'static str] {
        &[]
    }

    fn verbs(&self) -> &[&'static str] {
        &VERBS
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        match call.op {
            WORDS_OP => {
                let by = call.caller_text("name").filter(|n| !n.is_empty());
                Ok(self.cli_as(&call.words(), by).to_value())
            }
            _ => Err(Refusal::new("unsupported_operation")),
        }
    }

    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(words_write as Writes)
    }

    fn stop(&self) {
        Bones::stop(self);
    }

    fn serving(&self) {
        Bones::open(self);
    }

    /// Warm once the start pass has run (clock.rs `Shared::warming`): the front marks its phase record warm only then,
    /// so a hook that meets a ready front frozen in its start pass waits it out as a start (go/client sock.Starting).
    fn warm(&self) -> bool {
        !self.shared.warming.load(std::sync::atomic::Ordering::Acquire)
    }
}

fn words_write(request: &Map<String, Value>) -> bool {
    fleetd_infra::duty::words(request).is_some_and(|w| {
        w.len() >= 2 && w[0] == "heal" && w[1] == "judge" && !fleetd_infra::argv::asks_help(&w)
    })
}

impl Drop for Bones {
    fn drop(&mut self) {
        self.stop();
    }
}
