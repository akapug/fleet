//! Duty 5: bones kernel + timers. PLAN.md names the duty and its line budget (checks/budgets.json); DECISIONS.md governs;
//! docs/duty5-bones.md is this crate's map. The clock is event-driven (`clock`): a job runs only when an input it declared
//! changed or a deadline it holds came due, so a fleet at rest costs no wakeup. Every scheduled job gen3 runs is a
//! registration here (`registry`), each naming the duty that owns its body; obligations keep gen3's settle law
//! (`kernel`); `fleet q` and `fleet jobs` read it all (`q`).

#![forbid(unsafe_code)]

pub mod afterloss;
pub mod bnw;
pub mod clock;
pub mod conflict;
pub mod dead_trigger;
pub mod cutover;
pub mod desktop_wake;
pub mod flips;
pub mod heal;
pub mod health_passes;
pub mod idleseat;
pub mod kernel;
pub mod latch;
pub mod land_passes;
pub mod lane_passes;
pub mod lanecap_sample;
pub mod loops;
pub mod ops_passes;
pub mod outbound;
pub mod precompute;
pub mod pressure;
pub mod q;
pub mod registry;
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
use std::sync::atomic::{AtomicBool, Ordering};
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
    /// `fleet q loops` (Gen3 `fleetd/bones/loops.py`): the ratings the loop tails fold, read with the probes' clocks.
    loops: Loops,
    /// `fleet q heal` (Gen3 `fleetd/bones/heal.py`): the projection the labels and inject tails fold; None while
    /// self-healing is not mounted (`heal.enabled`).
    heal: Option<heal::Fold>,
    /// Duty 4's measured checkout, bound by the front once duty 4 composes (`bind_measured`): what self-healing reads.
    measured: Arc<Mutex<Option<land_passes::Measured>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Set once `stop` ends the clock: the kernel is closed and its goal pass starts no process (gen3 ff40bdc557a2,
    /// fleetd/bones/goal.py `open_run`).
    closed: Arc<AtomicBool>,
}

impl Bones {
    /// Start the clock on a state root: read the settings, register every ledger job (none of them mounted), open the
    /// outcome record. Nothing runs until a body is mounted or an obligation opens.
    pub fn start(state_root: &Path) -> Result<Bones, String> {
        Bones::start_in(state_root, &|k: &str| std::env::var(k).ok())
    }

    /// `start` for the front: under `bones.hold_runs_until_serving` (on by default) nothing runs until the front serves
    /// (`Duty::serving`), so composing the server (each mount waits on the clock's answer) never waits on a pass's run.
    pub fn start_held(state_root: &Path) -> Result<Bones, String> {
        Bones::start_with(state_root, &|k: &str| std::env::var(k).ok(), true)
    }

    /// `start` with the process environment read through `env` (the fab home, the machine user).
    pub fn start_in(state_root: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<Bones, String> {
        Bones::start_with(state_root, env, false)
    }

    /// The kernel's shared half with NO clock (gen3 ff40bdc557a2 `compose(kernel=False)`): a composed test or tool
    /// front mounts no kernel unless it asks, so its first pass never reads the tree it runs from and no bones-clock
    /// or bones-look thread outlives the composition. Mounts are booked and answered at once; nothing runs. The served
    /// front asks by name (`fleetd_front::duties_at_kernel_if(.., true)`), as does a test that reads the kernel.
    pub fn compose(state_root: &Path) -> Result<Bones, String> {
        Bones::compose_in(state_root, &|k: &str| std::env::var(k).ok())
    }

    /// `compose` with the process environment read through `env`.
    pub fn compose_in(state_root: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<Bones, String> {
        Bones::build(state_root, env, false, true)
    }

    fn start_with(state_root: &Path, env: &dyn Fn(&str) -> Option<String>, held: bool) -> Result<Bones, String> {
        Bones::build(state_root, env, held, false)
    }

    /// The one build behind `start*` and `compose*`: `muted` books the shared half with no clock thread (clock::compose);
    /// otherwise the clock starts, held back under `bones.hold_runs_until_serving` when `held`.
    fn build(
        state_root: &Path,
        env: &dyn Fn(&str) -> Option<String>,
        held: bool,
        muted: bool,
    ) -> Result<Bones, String> {
        let settings = settings::Settings::load(state_root)?;
        let held = held && settings.hold_runs_until_serving;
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
                    doc: r.gen3_source.clone().unwrap_or_default(),
                    mounted: own,
                    ledgered: true,
                    inputs: Vec::new(),
                    runs: 0,
                    last: None,
                    cost: Default::default(),
                    due: None,
                    period: None,
                    mounted_at: None,
                    queryable: false,
                    look: r.looks(),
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
        let outcomes = state_root.join(&settings.outcomes_file);
        let lock_wait = (settings.outcomes_lock_wait, settings.outcomes_lock_poll);
        let kernel = Arc::new(Kernel::open(
            outcomes,
            kernel::registered_remedies(&regs),
            lock_wait,
        ));
        let (shared, thread) = if muted {
            (clock::compose(settings, book)?, None)
        } else {
            let (shared, thread) = clock::start(settings, book, held)?;
            (shared, Some(thread))
        };
        let reader_settings = loops::settings_from(
            &shared.settings.values,
            (
                shared.settings.outcomes_lock_wait,
                shared.settings.outcomes_lock_poll,
            ),
        );
        let machine = loops::machine_user(env);
        let fab = fleetd_infra::fabhome::fab_home_in(env).map(|h| h.join("_global"));
        // The loop ratings ride self-healing (gen3 live.py mounts loops under heal.enabled); the loop tails fold them.
        let fold = shared.settings.heal_enabled.then(tails::Fold::default);
        let healing = shared.settings.heal_enabled.then(heal::Fold::default);
        let loops = Loops::new(state_root.to_path_buf(), fab.clone(), reader_settings.clone(), fold.clone());
        let bones = Bones {
            root: state_root.to_path_buf(),
            shared,
            kernel,
            regs,
            loops,
            heal: healing.clone(),
            measured: Arc::new(Mutex::new(None)),
            thread: Mutex::new(thread),
            closed: Arc::new(AtomicBool::new(false)),
        };
        tails::mount(&bones, fold.as_ref(), healing.as_ref(), fab.as_deref(), machine.as_deref(), &reader_settings)?;
        // gen3 live.py mounts retro-complete on every resident with a global dir (fleetd/bones/retrocomplete.py); its
        // ledger is written by the store's miss and owner-correction doors (fleetd-store store_miss_ledger.rs).
        work_passes::mount_retro(&bones)?;
        // gen3 watched.py REVALIDATE_S: the clock re-stats its watched files for a move no inotify event says.
        bones.mount(clock::FILE_WATCH, clock::file_watch(bones.settings().secs("fleetd.watch_revalidate_s")))?;
        Ok(bones)
    }

    /// Bind duty 4's measured checkout (fleetd-gates watch.rs `measured`), the one place duty 5's self-healing reads the
    /// keeper's judge logs, the land ledger and the code that runs from (gen3 live.py `healing`).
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

    /// Record the bodies this front deliberately does not mount because they are gated on an installed release
    /// (`phase::own_release_root()`, fleetd-front compose), so `fleet jobs` answers them with the gate they wait on
    /// instead of a duty debt (task/13744). A front a test starts calls this once, at compose, with the ids its gated
    /// mount blocks would have mounted; an installed release's front never does (it mounts them). An id the ledger does
    /// not hold is ignored, so a rename in the front cannot fail a start.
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

    /// Mount a body on a ledger registration (its owner's call). A job the ledger does not hold, or one mounted already,
    /// is refused: one owner per job, and the clock and the ledger never disagree.
    pub fn mount(&self, id: &str, m: Mount) -> Result<(), String> {
        self.mounter().mount(id, m)
    }

    /// A handle a job keeps to mount a ledger registration later (gen3 `Deferred`: a source that resolves what it reads,
    /// a git call, on the kernel's first pass, never at compose). From the clock thread the mount is taken at the clock's
    /// next turn.
    pub fn mounter(&self) -> Mounter {
        Mounter { shared: Arc::clone(&self.shared) }
    }

    /// Mount a projection: a body `fleet q <name>` reads (`Body::query`). Its owner is the duty that folds it.
    /// Mount `fleet q trace` (gen3 fleetd/trace.py:428 `mount`, run by fleetd/bones/live.py:829-833): a projection nothing
    /// triggers, reading the resident's bound `sources` and this kernel's ring at each call.
    pub fn mount_trace(&self, sources: trace::Sources) -> Result<(), String> {
        let body = trace::View::new(sources, Arc::clone(&self.shared));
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

    /// The server's own event (a task write, a chat post, a land, a seat's width read at its turn): into the ring, and
    /// handed with its key and data to every job that declared `Input::Event(kind)`, which runs (gen3 kernel.py `emit`).
    pub fn post(&self, kind: &str, key: &str, data: Value) -> Result<(), String> {
        self.poster().post(kind, key, data)
    }

    /// A handle another duty keeps to post events (`Bones::post`) from its own threads.
    pub fn poster(&self) -> Poster {
        Poster { shared: Arc::clone(&self.shared) }
    }

    /// An event on the kernel's ring as the kernel's own (gen3 `Kernel.emit` from off the pump, e.g. a source or a
    /// test): it lands in `fleet q events` and every job that declared `Input::Event(<etype>)` runs. A body emitting
    /// inside its run uses `Ctx::emit` instead.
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

    /// The settings the clock runs under, read once at start.
    pub fn settings(&self) -> &settings::Settings {
        &self.shared.settings
    }

    /// Each job's CPU seconds and calls so far, off the clock's book (gen3 kernel `cost`), as `fleet q clock` names the
    /// jobs: what the stack's hub look judges the clock's own cost from (`stack_pass::wake`).
    pub fn job_costs(&self) -> impl Fn() -> BTreeMap<String, (f64, u64)> + Send + Sync + 'static {
        let shared = Arc::clone(&self.shared);
        move || hold(&shared.book).jobs.iter().map(|(id, j)| (id.clone(), (j.cost.cpu.as_secs_f64(), j.cost.calls))).collect()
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
        if words.len() >= 2 && words[0] == "q" && words[1] == "rust-alone" {
            if self.closed.load(Ordering::SeqCst) {
                return CliAnswer::refuse(1, "the kernel closed: its goal pass starts no process".to_string());
            }
            let max_age_s = work_passes::rust_alone::rust_alone_max_age_s(
                self.shared.settings.values.get("bones.goal.rust_alone_board_max_age_s"),
            );
            let git: &work_passes::rust_alone::GitRun = &work_passes::rust_alone::system_git();
            let now = clock::now_utc().as_unix_f64();
            return match work_passes::rust_alone::rust_alone_tally(Some(&self.root), now, git, max_age_s) {
                Ok(Some(tally)) => CliAnswer::out(0, vec![tally.to_string()]),
                Ok(None) => CliAnswer::out(0, vec!["rust-alone: no scoreboard published".into()]),
                Err(why) => CliAnswer::refuse(1, format!("rust-alone: UNKNOWN: {why}")),
            };
        }
        q::cli(&self.shared, &self.kernel, &self.regs, (&self.loops, self.heal.as_ref()), words, by)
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
        self.closed.store(true, Ordering::SeqCst);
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
    /// Open an obligation, once per id (an id open already answers false and changes nothing). It is settled when its
    /// deadline comes due or one of its inputs moves.
    pub fn obligate(&self, ob: Obligation) -> Result<bool, String> {
        if kernel::is_open(&self.kernel, &ob.id) {
            return Ok(false);
        }
        hold(&self.kernel.held).insert(
            ob.id.clone(),
            Held {
                owner: ob.owner.clone(),
                deadline: ob.deadline,
                remedy: ob.remedy.clone(),
                why: ob.why.clone(),
                state: State::Open,
                closed_at: None,
                result: None,
            },
        );
        let due_in = ob
            .deadline
            .duration_since(clock::now_system_time())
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

    /// Move an open obligation to a new owner (gen3 `ob.owner = seat`: a new lead takes the open ones).
    pub fn reown(&self, id: &str, owner: &str) {
        if let Some(h) = hold(&self.kernel.held).get_mut(id) {
            h.owner = owner.to_string();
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
            cost: Default::default(),
            due: None,
            period: None,
            mounted_at: None,
            queryable,
            look: false,
            more: None,
            no_body: None,
        });
        job.mounted = true;
        job.mounted_at = Some(clock::now_system_time());
        job.doc = m.doc.clone();
    }
    hold(&shared.bodies).insert(id.to_string(), Arc::new(Mutex::new(m.body)));
    if shared.muted {
        // No clock takes the mount's inputs (clock::compose, gen3 ff40bdc557a2): the job's declared inputs are booked
        // so `fleet q jobs`/`sources` read them, and nothing is subscribed, armed or run.
        let ids: Vec<String> = m.inputs.iter().map(|i| i.id()).collect();
        let mut book = hold(&shared.book);
        if let Some(job) = book.jobs.get_mut(id) {
            job.inputs = ids;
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

    /// `q` and `jobs` read; `heal judge` writes to `loop-outcomes.jsonl` (gen3 `ops.WRITES`).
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

/// `cli.run` write classifier for duty 5: only `fleet heal judge` writes (gen3 `ops.WRITES`).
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
