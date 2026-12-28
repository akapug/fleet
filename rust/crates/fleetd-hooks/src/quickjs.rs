//! Embedded QuickJS TypeScript rule engine (`rquickjs-sys`).

use std::alloc::{alloc, alloc_zeroed, dealloc, realloc, Layout};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{c_char, c_int, c_void, CString};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, TryLockError, Weak};
use std::time::{Duration, Instant};

use fleetd_infra::time::thread_cpu;

use rquickjs_sys as q;
use serde_json::{Map, Value};

use crate::facts::Scalars;
use crate::host::{
    Compiled, Descriptor, Effect, Engine, FactHost, Fault, Json, Line, RuleVerdict, ScriptOutcome,
};
use crate::strip;
use crate::Call;

const PRELUDE: &str = include_str!("prelude.js");

/// Alignment and header size for `std::alloc`-backed QuickJS allocations. The header holds the payload length and the
/// block's links in its heap's list of live blocks ([`Heap::head`]), so a runtime's drop frees whatever QuickJS left
/// allocated past `JS_FreeRuntime` ([`Heap::reclaim`]); 32 bytes keeps the payload at `max_align_t` on 64-bit Linux.
const ALLOC_HEADER: usize = 32;
const ALLOC_ALIGN: usize = 16;
const LINK_PREV: usize = 8;
const LINK_NEXT: usize = 16;

/// How many VM polls pass between two invocations of the QuickJS interrupt hook.
const STEPS_PER_POLL: u64 = 10_000;

/// How a QuickJS context is furnished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Intrinsics {
    /// Restricted set for rules: BaseObjects, RegExp, JSON, MapSet, Promise (for ES module eval;
    /// `prelude.js` deletes `Math.random`, `Promise`, and `queueMicrotask`). No `Date` or `eval`.
    Rules,
    /// Full QuickJS context (`JS_NewContext`), kept only for diagnostics/benchmarks.
    Full,
}

pub const WALL_BUDGET_KEY: &str = "hooks.rulehost.wall_budget_us";
pub const STEP_BUDGET_KEY: &str = "hooks.rulehost.max_steps";
/// The patterns a world keeps compiled (prelude.js `compiledOnce`): a rule's `new RegExp(text, flags)` compiles once per
/// world, not once per call. 0 turns the cache off: the world keeps the built-in RegExp, unwrapped (the rollback).
pub const REGEXP_CACHE_KEY: &str = "hooks.rulehost.regexp_cache_max";
/// How long past a call's cap a lane keeps the rule thread it stopped waiting for before abandoning it
/// ([`QuickJsLimits::cap_settle_ms`]); 0 is a value, the rollback.
pub const CAP_SETTLE_KEY: &str = "hooks.rulehost.cap_settle_ms";
/// Milliseconds of CPU one rule file may take to load when the server starts ([`QuickJsLimits::start_load_us`]).
pub const START_LOAD_KEY: &str = "hooks.rulehost.start_load_cpu_ms";
/// How the error of a load its CPU limit stopped begins: the host tries such a load once more, and no other failed load.
pub const LOAD_PAST_WALL: &str = "the load was stopped: past its wall budget";
pub const SETTLE_WALL_US: u64 = 1_000_000;

/// Configurable resource limits for QuickJS compilation and execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuickJsLimits {
    pub memory_bytes: usize,
    pub stack_bytes: usize,
    /// CPU time one rule may run, in microseconds, on the clock of the thread that runs it.
    pub wall_us: u64,
    pub settle_wall_us: u64,
    /// Step budget (0 disables the step cap).
    pub steps: u64,
    /// Multiplier applied to `wall_us` during rule compilation.
    pub compile_wall_multiplier: u64,
    /// Floor (in microseconds) for rule compilation wall time.
    pub compile_min_wall_us: u64,
    /// CPU microseconds one rule file may take to load at the server's start ([`START_LOAD_KEY`]), on the clock of the
    /// thread that loads it; never less than a load at any other time gets.
    pub start_load_us: u64,
    /// Maximum serialized JSON byte length of a single fact answer.
    pub max_fact_json_bytes: usize,
    /// Bytes one fact answer may take in the runtime as QuickJS holds it plus the UTF-8 copy the prelude's `JSON.parse`
    /// makes of it (`fact_weight`); 0 is half of `memory_bytes`.
    pub fact_weight_bytes: usize,
    /// Bytes of UTF-8 the command text may be.
    pub command_bytes: usize,
    /// Grace past `wall_us` before abandoning the rule's worker thread, in microseconds (`host.rs:58`).
    pub grace_us: u64,
    /// Maximum still-running abandoned threads before refusing new threads (`host.rs:61`).
    pub max_abandoned: u64,
    /// Patterns built from text one world keeps compiled ([`REGEXP_CACHE_KEY`]); the cache empties when full. 0 leaves the
    /// world's RegExp the engine's own, the path before the cache.
    pub regexp_cache_max: usize,
    /// Milliseconds past a call's cap ([`crate::apart::call_cap`]) a lane keeps the rule thread it stopped waiting for
    /// (SETTLING) before abandoning it ([`CAP_SETTLE_KEY`]). The caller answers at the cap either way; a thread that
    /// hands itself back inside the settle is reused, not abandoned. 0 is the rollback: abandon at the cap.
    pub cap_settle_ms: u64,
    /// Milliseconds ahead of a call's cap that QuickJS's interrupt stops a polling rule (default 5 ms), so it
    /// answers on its own thread before the caller stops waiting (as `wall_us` sits ahead of `wall_us + grace_us`).
    pub js_interrupt_lead_ms: u64,
}

impl Default for QuickJsLimits {
    fn default() -> Self {
        Self {
            memory_bytes: 16 << 20,
            stack_bytes: 256 << 10,
            wall_us: 50_000,
            settle_wall_us: SETTLE_WALL_US,
            steps: 0,
            compile_wall_multiplier: 20,
            compile_min_wall_us: 100_000,
            start_load_us: 15_000_000,
            max_fact_json_bytes: 4 << 20,
            fact_weight_bytes: 0,
            command_bytes: 2 << 20,
            grace_us: 20_000,
            max_abandoned: 4,
            // said-done's eight setting patterns and the module patterns the rules build from text, with room to spare;
            // each kept program counts against the world's `memory_bytes`.
            regexp_cache_max: 64,
            cap_settle_ms: 50,
            js_interrupt_lead_ms: 5,
        }
    }
}

impl QuickJsLimits {
    /// The CPU wall one rule runs under: a settle pack's own, else the rule wall.
    pub fn wall_for(&self, descriptor: &crate::host::Descriptor) -> u64 {
        if descriptor.phase == "settle" { self.settle_wall_us.max(self.wall_us) } else { self.wall_us }
    }

    /// The bytes one fact answer may weigh in the runtime ([`Self::fact_weight_bytes`]): the setting, else half the runtime.
    pub fn fact_weight_cap(&self) -> usize {
        if self.fact_weight_bytes > 0 { self.fact_weight_bytes } else { self.memory_bytes / 2 }
    }

    pub fn from_settings(lookup: &dyn Fn(&str) -> Option<Value>) -> Self {
        Self::default().with_settings(lookup)
    }

    pub fn with_settings(self, lookup: &dyn Fn(&str) -> Option<Value>) -> Self {
        let read = |key: &str, fallback: u64| match lookup(key).and_then(|value| value.as_i64()) {
            Some(value) if value > 0 => value as u64,
            _ => fallback,
        };
        Self {
            wall_us: read(WALL_BUDGET_KEY, self.wall_us),
            steps: read(STEP_BUDGET_KEY, self.steps),
            start_load_us: read(START_LOAD_KEY, self.start_load_us / 1000).saturating_mul(1000),
            // 0 is a value here, not a missing one: it is the rollback, the built-in RegExp with no cache (prelude.js).
            regexp_cache_max: match lookup(REGEXP_CACHE_KEY).and_then(|value| value.as_u64()) {
                Some(value) => usize::try_from(value).unwrap_or(usize::MAX),
                None => self.regexp_cache_max,
            },
            cap_settle_ms: lookup(CAP_SETTLE_KEY).and_then(|value| value.as_u64()).unwrap_or(self.cap_settle_ms),
            ..self
        }
    }
}

pub type FactProvider = Arc<dyn Fn(&Call) -> Box<dyn FactHost> + Send + Sync>;

/// Configuration for [`QuickJsEngine`].
#[derive(Clone)]
pub struct QuickJsConfig {
    pub limits: QuickJsLimits,
    pub intrinsics: Intrinsics,
    pub fact_provider: Option<FactProvider>,
}

impl Default for QuickJsConfig {
    fn default() -> Self {
        Self {
            limits: QuickJsLimits::default(),
            intrinsics: Intrinsics::Rules,
            fact_provider: None,
        }
    }
}

struct CompiledModule {
    /// This compile's own number, process-wide: the key a kept world holds the module's instantiated `judge` under,
    /// so a rule compiled again (other bytes, same id) is never served from the old instance.
    serial: u64,
    file: String,
    bytecode: Vec<u8>,
}

/// What an engine has made while serving rule runs (never its load-time compiles): the work a hook call costs in
/// engine setup, counted rather than timed, so a test reads it the same on a loaded node as on an idle one.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EngineCounts {
    /// QuickJS runtimes made: one per serving thread, again only after a bound (wall, steps, memory, stack) or a
    /// pending job left one unfit.
    pub runtimes: u64,
    /// Script worlds (a context furnished and its prelude run): one per runtime, again only when a call left the
    /// world's shared built-ins changed (the prelude's `reset` reads it dirty) or its setup failed.
    pub worlds: u64,
    /// Rule modules read back from bytecode and evaluated into a world: once per rule per world.
    pub modules: u64,
    /// Fact hosts the engine's provider built ([`Engine::call_facts`]): one per hook call, whatever rules and settle
    /// packs the call runs.
    pub fact_hosts: u64,
}

/// Live heap census of QuickJS runtimes and compiled rule bytecode.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct QuickJsHeapCensus {
    /// Currently alive QuickJS runtimes (serving worker worlds plus any active transient compile runtime).
    pub runtimes: usize,
    /// Exact sum of QuickJS live allocated payload bytes across alive runtimes (`JSMemoryUsage::malloc_size` without C overhead).
    pub malloc_size: u64,
    /// Exact `ALLOC_HEADER` overhead (`malloc_count * 16`) held in `std::alloc` alongside `malloc_size`.
    pub alloc_header_bytes: u64,
    /// Exact live `std::alloc` bytes across alive runtimes (`malloc_size + alloc_header_bytes`).
    pub total_bytes: u64,
    /// Sum of configured `memory_bytes` limits across alive runtimes.
    pub bound_bytes: u64,
    /// Compiled rule modules held in the engine's bytecode table.
    pub modules: usize,
    /// Exact heap bytes of compiled rule bytecode, module metadata, and the cached prelude bytecode.
    pub module_bytes: u64,
    /// True if a non-blocking lock could not be taken during the snapshot.
    pub skipped: bool,
    /// Bytes and blocks runtimes left allocated past `JS_FreeRuntime` since the process started, freed by their heaps
    /// ([`leaked_totals`]): process-wide, whatever the engine.
    pub leaked_bytes: u64,
    pub leaked_blocks: u64,
}

/// Snapshot from `JS_ComputeMemoryUsage` on a single QuickJS runtime.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct QuickJsMemoryUsage {
    pub malloc_size: u64,
    pub malloc_count: u64,
    pub memory_used_size: u64,
    pub malloc_limit: u64,
}

/// Per-runtime atomic accounting slot, mutated exclusively by the owning thread's allocator hooks
/// and read lock-free by heap census snapshots on any thread.
struct RuntimeSlot {
    engine_id: AtomicU64,
    malloc_size: AtomicU64,
    malloc_count: AtomicU64,
    limit_bytes: u64,
}

fn live_runtimes() -> &'static Mutex<Vec<Weak<RuntimeSlot>>> {
    static LIVE: OnceLock<Mutex<Vec<Weak<RuntimeSlot>>>> = OnceLock::new();
    LIVE.get_or_init(|| Mutex::new(Vec::new()))
}

fn register_runtime_slot(slot: &Arc<RuntimeSlot>) {
    let mut slots = live_runtimes().lock().unwrap_or_else(|e| e.into_inner());
    slots.retain(|w| w.strong_count() > 0);
    slots.push(Arc::downgrade(slot));
}

fn sum_live_runtimes_of(
    lock: &Mutex<Vec<Weak<RuntimeSlot>>>,
    engine_filter: Option<u64>,
) -> (usize, u64, u64, u64, bool) {
    let guard = match lock.try_lock() {
        Ok(g) => g,
        Err(TryLockError::Poisoned(p)) => p.into_inner(),
        Err(TryLockError::WouldBlock) => return (0, 0, 0, 0, true),
    };
    let (mut runtimes, mut malloc_size, mut alloc_header_bytes, mut bound_bytes) = (0usize, 0u64, 0u64, 0u64);
    for weak in guard.iter() {
        let Some(slot) = weak.upgrade() else { continue };
        if engine_filter.is_some_and(|id| slot.engine_id.load(Ordering::Relaxed) != id) {
            continue;
        }
        runtimes += 1;
        malloc_size = malloc_size.saturating_add(slot.malloc_size.load(Ordering::Relaxed));
        let count = slot.malloc_count.load(Ordering::Relaxed);
        alloc_header_bytes = alloc_header_bytes.saturating_add(count.saturating_mul(ALLOC_HEADER as u64));
        bound_bytes = bound_bytes.saturating_add(slot.limit_bytes);
    }
    (runtimes, malloc_size, alloc_header_bytes, bound_bytes, false)
}

fn sum_live_runtimes(engine_filter: Option<u64>) -> (usize, u64, u64, u64, bool) {
    sum_live_runtimes_of(live_runtimes(), engine_filter)
}

/// Non-blocking process-wide heap census of all live QuickJS runtimes and the cached prelude bytecode.
pub fn runtime_heap_census() -> QuickJsHeapCensus {
    let (runtimes, malloc_size, alloc_header_bytes, bound_bytes, skipped) = sum_live_runtimes(None);
    let prelude_bytes = prelude_bytecode_bytes();
    QuickJsHeapCensus {
        runtimes,
        malloc_size,
        alloc_header_bytes,
        total_bytes: malloc_size.saturating_add(alloc_header_bytes),
        bound_bytes,
        modules: 0,
        module_bytes: prelude_bytes,
        skipped,
        leaked_bytes: leaked_totals().0,
        leaked_blocks: leaked_totals().1,
    }
}

/// Combined live heap census for `hook.stats` covering QuickJS runtimes/modules and disjoint hooks caches.
pub(crate) fn hooks_heap_census(engine: QuickJsHeapCensus) -> Value {
    let mut map = Map::new();
    map.insert(
        "hooks.quickjs.runtimes".into(),
        serde_json::json!({
            "entries": engine.runtimes,
            "malloc_size": engine.malloc_size,
            "alloc_header_bytes": engine.alloc_header_bytes,
            "bytes": engine.total_bytes,
            "bound_bytes": engine.bound_bytes,
            "skipped": engine.skipped,
            "leaked_bytes": engine.leaked_bytes,
            "leaked_blocks": engine.leaked_blocks,
        }),
    );
    map.insert(
        "hooks.quickjs.modules".into(),
        serde_json::json!({
            "entries": engine.modules,
            "bytes": engine.module_bytes,
            "skipped": engine.skipped,
        }),
    );
    map.insert("hooks.memory.duplicates".into(), crate::facts::memory::cache_stats());
    let mut held = crate::settle::ownerask::census();
    held.push(crate::facts::mood::seats_census_reading());
    held.extend(crate::powercompact::fallback::stats_census());
    held.extend(crate::facts::state_claim::census());
    for r in held {
        let row = serde_json::json!({"entries": r.entries, "bytes": r.bytes.unwrap_or(0), "bound": r.bound, "skipped": r.skipped.is_some()});
        map.insert(r.owner, row);
    }
    Value::Object(map)
}

#[derive(Default)]
struct Counters {
    runtimes: AtomicU64,
    worlds: AtomicU64,
    modules: AtomicU64,
    fact_hosts: AtomicU64,
}

/// Embedded QuickJS engine implementing [`crate::host::Engine`].
pub struct QuickJsEngine {
    config: QuickJsConfig,
    modules: RwLock<HashMap<String, Arc<CompiledModule>>>,
    /// This engine's number, process-wide: a thread's kept world belongs to one engine (its limits, its modules).
    id: u64,
    counts: Counters,
}

static NEXT_ENGINE: AtomicU64 = AtomicU64::new(1);
static NEXT_MODULE: AtomicU64 = AtomicU64::new(1);

/// Runtime and world configuration baked into a thread-local [`Warm`] slot.
/// Any engine whose key matches can safely reuse the thread's runtime and prelude-initialized world;
/// per-call budgets (`wall_us`, `settle_wall_us`) and fact caps (`max_fact_json_bytes`, `fact_weight_bytes`)
/// are applied on every call.
#[derive(Clone, Copy, PartialEq, Eq)]
struct WarmKey {
    memory_bytes: usize,
    stack_bytes: usize,
    intrinsics: Intrinsics,
    regexp_cache_max: usize,
    js_interrupt_lead_ms: u64,
    steps: u64,
}

/// Cap on instantiated rule modules kept in a thread-local [`World`] across engine switches.
/// QuickJS keeps every evaluated `JSModuleDef` rooted on its `JSContext` until `JS_FreeContext`,
/// so switching engines onto a world past this cap (or past a quarter of `memory_bytes`) drops
/// the world and makes a fresh context inside the kept runtime.
const WORLD_JUDGES_CAP: usize = 128;

/// What one serving thread keeps between rule runs for compatible engine configurations.
struct Warm {
    // Declared before `runtime` so it is dropped first: a world never outlives the runtime it was made in.
    world: Option<World>,
    runtime: Runtime,
    key: WarmKey,
    engine: u64,
}

thread_local! {
    static WARM: RefCell<Option<Warm>> = const { RefCell::new(None) };
    /// Serialized bytes of the fact answers the rule run on THIS thread has handed its script so far — each answer's
    /// `json.len()` summed at the fact bridge. Reset when a rule's `ask` begins; read by [`Engine::fact_answer_bytes`]
    /// on the same worker thread after `run`.
    static FACT_ANSWER_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The fact-answer bytes [`FACT_ANSWER_BYTES`] holds on this thread: the serialized size of every
/// fact answer the rule run here has been handed, this run only.
pub fn fact_answer_bytes() -> u64 {
    FACT_ANSWER_BYTES.with(std::cell::Cell::get) as u64
}

/// Reset this worker thread's warm QuickJS world after a chain finishes (releasing per-call globals,
/// `held` fact memo, and `current` scalars) and run QuickJS GC when the runtime holds over 1 MiB.
/// Called after `Up::Done` is sent so hook call latency pays 0 us.
pub(crate) fn release_idle_scratch() {
    WARM.with(|cell| {
        let Ok(mut slot) = cell.try_borrow_mut() else { return };
        let Some(warm) = slot.as_mut() else { return };
        if let Some(world) = warm.world.as_mut() {
            if !world.clear_scratch() {
                warm.world = None;
            }
        }
        if warm.runtime.heap.used.get() >= (1 << 20) {
            #[allow(unsafe_code, reason = "runs cycle GC on this thread's own idle QuickJS runtime")]
            unsafe {
                q::JS_RunGC(warm.runtime.rt);
            }
        }
    });
}

impl QuickJsEngine {
    pub fn new(config: QuickJsConfig) -> Self {
        Self {
            config,
            modules: RwLock::new(HashMap::new()),
            id: NEXT_ENGINE.fetch_add(1, Ordering::Relaxed),
            counts: Counters::default(),
        }
    }



    pub fn with_defaults() -> Self {
        Self::new(QuickJsConfig::default())
    }

    pub fn with_fact_provider(mut config: QuickJsConfig, provider: FactProvider) -> Self {
        config.fact_provider = Some(provider);
        Self::new(config)
    }

    pub fn limits(&self) -> QuickJsLimits {
        self.config.limits
    }

    fn warm_key(&self) -> WarmKey {
        WarmKey {
            memory_bytes: self.config.limits.memory_bytes,
            stack_bytes: self.config.limits.stack_bytes,
            intrinsics: self.config.intrinsics,
            regexp_cache_max: self.config.limits.regexp_cache_max,
            js_interrupt_lead_ms: self.config.limits.js_interrupt_lead_ms,
            steps: self.config.limits.steps,
        }
    }

    /// Non-blocking heap census of this engine's live QuickJS runtimes and compiled rule bytecode.
    pub fn heap_census(&self) -> QuickJsHeapCensus {
        let (runtimes, malloc_size, alloc_header_bytes, bound_bytes, mut skipped) =
            sum_live_runtimes(Some(self.id));
        let (modules, module_bytes) = match self.modules.try_read() {
            Ok(guard) => {
                let table_bytes = guard.capacity().saturating_mul(
                    std::mem::size_of::<(String, Arc<CompiledModule>)>(),
                );
                let items_bytes: usize = guard
                    .iter()
                    .map(|(k, m)| {
                        k.capacity()
                            .saturating_add(std::mem::size_of::<CompiledModule>())
                            .saturating_add(m.file.capacity())
                            .saturating_add(m.bytecode.capacity())
                    })
                    .sum();
                (
                    guard.len(),
                    (table_bytes.saturating_add(items_bytes) as u64)
                        .saturating_add(prelude_bytecode_bytes()),
                )
            }
            Err(TryLockError::Poisoned(p)) => {
                let guard = p.into_inner();
                (guard.len(), prelude_bytecode_bytes())
            }
            Err(TryLockError::WouldBlock) => {
                skipped = true;
                (0, prelude_bytecode_bytes())
            }
        };
        QuickJsHeapCensus {
            runtimes,
            malloc_size,
            alloc_header_bytes,
            total_bytes: malloc_size.saturating_add(alloc_header_bytes),
            bound_bytes,
            modules,
            module_bytes,
            skipped,
            leaked_bytes: leaked_totals().0,
            leaked_blocks: leaked_totals().1,
        }
    }
}

// ---- std::alloc-backed QuickJS heap accounting (no libc) ---------------------------------------

struct Heap {
    used: Cell<usize>,
    allocs: Cell<usize>,
    limit: Cell<usize>,
    hit: Cell<bool>,
    slot: Arc<RuntimeSlot>,
    /// The newest live block's base (its header), each header linking the one made before it and after it: every block
    /// this heap made and QuickJS has not freed, so none outlives the runtime ([`Heap::reclaim`]).
    head: Cell<*mut u8>,
}

/// What runtimes left allocated past `JS_FreeRuntime`, process-wide, freed by their heaps ([`Heap::reclaim`]): a
/// block QuickJS kept a reference to that nothing will ever release.
static LEAKED_BYTES: AtomicU64 = AtomicU64::new(0);
static LEAKED_BLOCKS: AtomicU64 = AtomicU64::new(0);

/// The bytes and blocks QuickJS runtimes left behind at their drop since the process started, each freed then: 0 and 0
/// is a QuickJS that releases what it made (`hook.stats` `heap_census`, `fleet hooks status`).
pub fn leaked_totals() -> (u64, u64) {
    (LEAKED_BYTES.load(Ordering::Relaxed), LEAKED_BLOCKS.load(Ordering::Relaxed))
}

#[allow(unsafe_code, reason = "reads and writes the link words of a block header this heap wrote")]
unsafe fn link_at(base: *mut u8, at: usize) -> *mut u8 {
    *(base.add(at) as *const *mut u8)
}

#[allow(unsafe_code, reason = "reads and writes the link words of a block header this heap wrote")]
unsafe fn set_link(base: *mut u8, at: usize, to: *mut u8) {
    *(base.add(at) as *mut *mut u8) = to;
}

impl Heap {
    /// A new block goes to the head of the live list.
    #[allow(unsafe_code, reason = "links a header this heap just wrote into its own list")]
    unsafe fn link(&self, base: *mut u8) {
        let head = self.head.get();
        set_link(base, LINK_PREV, std::ptr::null_mut());
        set_link(base, LINK_NEXT, head);
        if !head.is_null() {
            set_link(head, LINK_PREV, base);
        }
        self.head.set(base);
    }

    /// A block leaves the live list (freed, or about to move).
    #[allow(unsafe_code, reason = "unlinks a header of this heap's list from its neighbours")]
    unsafe fn unlink(&self, base: *mut u8) {
        let (prev, next) = (link_at(base, LINK_PREV), link_at(base, LINK_NEXT));
        if prev.is_null() {
            self.head.set(next);
        } else {
            set_link(prev, LINK_NEXT, next);
        }
        if !next.is_null() {
            set_link(next, LINK_PREV, prev);
        }
    }

    /// Frees every block still live, after `JS_FreeRuntime`: nothing of QuickJS can reach one then. The bytes and blocks
    /// it freed; 0 and 0 when QuickJS released all it made.
    #[allow(unsafe_code, reason = "frees the blocks this heap made that its runtime, already freed, left behind")]
    unsafe fn reclaim(&self) -> (usize, usize) {
        let (mut bytes, mut blocks) = (0usize, 0usize);
        let mut at = self.head.get();
        while !at.is_null() {
            let next = link_at(at, LINK_NEXT);
            let size = *(at as *const usize);
            self.note_free(size);
            if let Some(layout) = alloc_layout(size) {
                dealloc(at, layout);
            }
            bytes = bytes.saturating_add(size);
            blocks += 1;
            at = next;
        }
        self.head.set(std::ptr::null_mut());
        (bytes, blocks)
    }

    fn room(&self, more: usize) -> bool {
        if self.used.get().saturating_add(more) > self.limit.get() {
            self.hit.set(true);
            return false;
        }
        true
    }

    fn note_alloc(&self, bytes: usize) {
        let used = self.used.get().saturating_add(bytes);
        let allocs = self.allocs.get().saturating_add(1);
        self.used.set(used);
        self.allocs.set(allocs);
        self.slot.malloc_size.store(used as u64, Ordering::Relaxed);
        self.slot.malloc_count.store(allocs as u64, Ordering::Relaxed);
    }

    fn note_free(&self, old_size: usize) {
        let used = self.used.get().saturating_sub(old_size);
        let allocs = self.allocs.get().saturating_sub(1);
        self.used.set(used);
        self.allocs.set(allocs);
        self.slot.malloc_size.store(used as u64, Ordering::Relaxed);
        self.slot.malloc_count.store(allocs as u64, Ordering::Relaxed);
    }

    fn note_realloc(&self, old_size: usize, new_size: usize) {
        let used = self.used.get().saturating_sub(old_size).saturating_add(new_size);
        self.used.set(used);
        self.slot.malloc_size.store(used as u64, Ordering::Relaxed);
    }
}

fn alloc_layout(payload_size: usize) -> Option<Layout> {
    let total = payload_size.checked_add(ALLOC_HEADER)?;
    Layout::from_size_align(total, ALLOC_ALIGN).ok()
}

#[allow(unsafe_code, reason = "QuickJS's allocator hook: reads the Heap the runtime was made with and writes the size header ahead of the block it returns")]
unsafe extern "C" fn heap_malloc(opaque: *mut c_void, size: q::size_t) -> *mut c_void {
    let heap = &*(opaque as *const Heap);
    let bytes = size as usize;
    if !heap.room(bytes) {
        return std::ptr::null_mut();
    }
    let Some(layout) = alloc_layout(bytes) else {
        heap.hit.set(true);
        return std::ptr::null_mut();
    };
    let base = alloc(layout);
    if base.is_null() {
        return std::ptr::null_mut();
    }
    *(base as *mut usize) = bytes;
    heap.link(base);
    heap.note_alloc(bytes);
    base.add(ALLOC_HEADER) as *mut c_void
}

#[allow(unsafe_code, reason = "QuickJS's allocator hook: the zeroed twin of heap_malloc, with an overflow-checked size")]
unsafe extern "C" fn heap_calloc(
    opaque: *mut c_void,
    count: q::size_t,
    size: q::size_t,
) -> *mut c_void {
    let heap = &*(opaque as *const Heap);
    let Some(bytes) = (count as usize).checked_mul(size as usize) else {
        heap.hit.set(true);
        return std::ptr::null_mut();
    };
    if !heap.room(bytes) {
        return std::ptr::null_mut();
    }
    let Some(layout) = alloc_layout(bytes) else {
        heap.hit.set(true);
        return std::ptr::null_mut();
    };
    let base = alloc_zeroed(layout);
    if base.is_null() {
        return std::ptr::null_mut();
    }
    *(base as *mut usize) = bytes;
    heap.link(base);
    heap.note_alloc(bytes);
    base.add(ALLOC_HEADER) as *mut c_void
}

#[allow(unsafe_code, reason = "QuickJS's allocator hook: frees a block heap_malloc/heap_calloc/heap_realloc made, reading its size header")]
unsafe extern "C" fn heap_free(opaque: *mut c_void, ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    let heap = &*(opaque as *const Heap);
    let base = (ptr as *mut u8).sub(ALLOC_HEADER);
    let old_size = *(base as *const usize);
    heap.unlink(base);
    heap.note_free(old_size);
    if let Some(layout) = alloc_layout(old_size) {
        dealloc(base, layout);
    }
}

#[allow(unsafe_code, reason = "QuickJS's allocator hook: resizes a block this heap made, keeping its size header and the byte count")]
unsafe extern "C" fn heap_realloc(
    opaque: *mut c_void,
    ptr: *mut c_void,
    size: q::size_t,
) -> *mut c_void {
    if ptr.is_null() {
        return heap_malloc(opaque, size);
    }
    if size == 0 {
        heap_free(opaque, ptr);
        return std::ptr::null_mut();
    }
    let heap = &*(opaque as *const Heap);
    let new_size = size as usize;
    let base = (ptr as *mut u8).sub(ALLOC_HEADER);
    let old_size = *(base as *const usize);
    if new_size > old_size && !heap.room(new_size - old_size) {
        return std::ptr::null_mut();
    }
    let (Some(old_layout), Some(new_total)) = (
        alloc_layout(old_size),
        new_size.checked_add(ALLOC_HEADER),
    ) else {
        heap.hit.set(true);
        return std::ptr::null_mut();
    };
    // Out of the list while it may move; a failed move leaves the old block where it was, linked again.
    heap.unlink(base);
    let new_base = realloc(base, old_layout, new_total);
    if new_base.is_null() {
        heap.link(base);
        return std::ptr::null_mut();
    }
    heap.link(new_base);
    *(new_base as *mut usize) = new_size;
    heap.note_realloc(old_size, new_size);
    new_base.add(ALLOC_HEADER) as *mut c_void
}

#[allow(unsafe_code, reason = "QuickJS's allocator hook: reads the size header of a block this heap made")]
unsafe extern "C" fn heap_usable(ptr: *const c_void) -> q::size_t {
    if ptr.is_null() {
        return 0;
    }
    let base = (ptr as *const u8).sub(ALLOC_HEADER);
    (*(base as *const usize)) as q::size_t
}

// ---- wall-time & step interrupt budget ---------------------------------------------------------

struct Budget {
    /// On this thread's CPU clock (`thread_cpu`).
    deadline: Cell<Option<Duration>>,
    tripped: Cell<bool>,
    /// The call's wall cap (`apart::call_cap`), so JS interrupts promptly instead of burning CPU on an abandoned thread.
    call_cap: Cell<Option<Instant>>,
    /// How far ahead of `call_cap` the interrupt stops the rule ([`QuickJsLimits::js_interrupt_lead_ms`]).
    interrupt_lead: Duration,
    call_late: Cell<bool>,
    steps_left: Cell<Option<u64>>,
    stepped: Cell<bool>,
}

#[allow(unsafe_code, reason = "QuickJS's interrupt hook: reads the Budget the runtime was armed with, which outlives the runtime")]
unsafe extern "C" fn on_interrupt(_rt: *mut q::JSRuntime, opaque: *mut c_void) -> c_int {
    let budget = &*(opaque as *const Budget);
    if budget.deadline.get().is_none() {
        return 0;
    }
    if budget.call_cap.get().is_some_and(|cap| {
        let stop = cap.checked_sub(budget.interrupt_lead).unwrap_or(cap);
        Instant::now() >= stop
    }) {
        budget.call_late.set(true);
        return 1;
    }
    if let Some(left) = budget.steps_left.get() {
        if left < STEPS_PER_POLL {
            budget.stepped.set(true);
            return 1;
        }
        budget.steps_left.set(Some(left - STEPS_PER_POLL));
    }
    match budget.deadline.get() {
        // A clock that cannot be read stops the rule: no budget is no answer, never an unbounded run.
        Some(deadline) if thread_cpu().is_none_or(|now| now >= deadline) => {
            budget.tripped.set(true);
            1
        }
        _ => 0,
    }
}

// ---- host.fact native bridge -------------------------------------------------------------------

struct CallState {
    /// Non-null only during `World::ask`. Stores `*mut dyn FactHost` as a fat-pointer wrapper.
    facts: *mut FactBridge<'static>,
    declared: *const Vec<String>,
    max_fact_json_bytes: usize,
    /// [`QuickJsLimits::fact_weight_cap`].
    fact_weight_bytes: usize,
    /// The last fact this rule run handed the script: its name, JSON bytes and runtime weight, so a memory trip names it.
    last_fact: Option<(String, usize, usize)>,
    denied: Option<String>,
    unresolved: Option<String>,
    memo: HashMap<(String, String), usize>,
    slots: BTreeMap<usize, i32>,
    pending: Option<usize>,
    next_fact_id: usize,
    budget: *const Budget,
}

struct FactBridge<'a> {
    host: &'a mut dyn FactHost,
}

fn fact_is_declared(declared: &[String], name: &str, args: &Json) -> bool {
    if declared.iter().any(|entry| entry == name) {
        return true;
    }
    if let Some(key) = args.as_str() {
        let qualified = format!("{name}:{key}");
        if declared.iter().any(|entry| entry == &qualified) {
            return true;
        }
    }
    false
}

#[allow(unsafe_code, reason = "reads a JS value as text through the C API; the C string is freed before return")]
unsafe fn text_of(ctx: *mut q::JSContext, value: q::JSValue) -> Option<String> {
    let mut len: q::size_t = 0;
    let ptr = q::JS_ToCStringLen2(ctx, &mut len, value, false);
    if ptr.is_null() {
        return None;
    }
    let bytes = std::slice::from_raw_parts(ptr as *const u8, len as usize);
    let text = String::from_utf8_lossy(bytes).into_owned();
    q::JS_FreeCString(ctx, ptr);
    Some(text)
}

#[allow(unsafe_code, reason = "makes a JS string from a Rust str through the C API, by pointer and length")]
unsafe fn string_to(ctx: *mut q::JSContext, text: &str) -> q::JSValue {
    q::JS_NewStringLen(ctx, text.as_ptr() as *const c_char, text.len() as q::size_t)
}

#[allow(unsafe_code, reason = "raises a TypeError in the running context through the C API")]
unsafe fn throw_type_error(ctx: *mut q::JSContext, why: &str) -> q::JSValue {
    let text = CString::new(why.replace('\0', " ")).unwrap_or_default();
    q::JS_ThrowTypeError(ctx, c"%s".as_ptr(), text.as_ptr())
}

/// The bytes a fact answer's JSON takes in a QuickJS runtime before a rule reads a value of it: the string
/// `JS_NewStringLen` makes (a byte a character while every character is at most U+00FF, else two a UTF-16 unit) and the
/// UTF-8 copy the prelude's `JSON.parse` asks `JS_ToCStringLen2` for (none for ASCII; a byte more per character past
/// U+007F for Latin-1; three bytes a unit for UTF-16). The values the parse builds come on top.
fn fact_weight(json: &str) -> usize {
    if json.is_ascii() {
        return json.len();
    }
    let (mut units, mut high, mut wide) = (0usize, 0usize, false);
    for c in json.chars() {
        units += c.len_utf16();
        if c as u32 > 0x7f {
            high += 1;
            wide |= c as u32 > 0xff;
        }
    }
    if wide {
        units.saturating_mul(5)
    } else if high > 0 {
        units.saturating_mul(2).saturating_add(high)
    } else {
        json.len()
    }
}

/// Parse serialized JSON directly in QuickJS C with every object and array frozen in-place
/// (`JS_ParseJSONFrozen`), boxed in a 1-element array `[val]` so `prelude.js` unambiguously tells
/// a fresh answer apart from a numeric memo-slot hit (`typeof got === "number"`). Avoids both a
/// JS-string copy + `JSON.parse` + JS-bytecode `deepFreeze` (`Object.keys` + `Object.freeze` per
/// nested object) and per-node Rust-to-C FFI overhead.
#[allow(unsafe_code, reason = "parses a NUL-terminated JSON buffer into a deeply-frozen QuickJS value and boxes it in a 1-element JS array via the C API")]
unsafe fn box_frozen_json(ctx: *mut q::JSContext, json: &str) -> q::JSValue {
    let mut nul = Vec::with_capacity(json.len().saturating_add(1));
    nul.extend_from_slice(json.as_bytes());
    nul.push(0);
    let frozen = q::JS_ParseJSONFrozen(
        ctx,
        nul.as_ptr() as *const c_char,
        json.len() as q::size_t,
        c"<fact>".as_ptr(),
    );
    if q::JS_IsException(frozen) {
        return q::JS_EXCEPTION;
    }
    let boxed = q::JS_NewArray(ctx);
    if q::JS_IsException(boxed) {
        q::JS_FreeValue(ctx, frozen);
        return q::JS_EXCEPTION;
    }
    if q::JS_DefinePropertyValueUint32(ctx, boxed, 0, frozen, q::JS_PROP_C_W_E as c_int) < 0 {
        q::JS_FreeValue(ctx, boxed);
        return q::JS_EXCEPTION;
    }
    boxed
}

#[allow(unsafe_code, reason = "the host.fact native: QuickJS calls it with argc/argv it owns and the CallState set as the context's opaque")]
unsafe extern "C" fn fact_native(
    ctx: *mut q::JSContext,
    _this: q::JSValue,
    argc: c_int,
    argv: *mut q::JSValue,
) -> q::JSValue {
    let state = q::JS_GetContextOpaque(ctx) as *mut CallState;
    if state.is_null() || (*state).facts.is_null() || argc < 3 {
        return throw_type_error(ctx, "host.fact: no hook call is running");
    }
    let state = &mut *state;
    let stored = *argv.add(2);
    let stored = if q::JS_VALUE_GET_TAG(stored) == q::JS_TAG_INT {
        q::JS_VALUE_GET_INT(stored)
    } else {
        -1
    };
    if let Some(at) = state.pending.take() {
        if stored == state.slots.len() as i32 + 1 {
            let slot = state.slots.len() as i32;
            state.slots.insert(at, slot);
        }
    }
    if stored != state.slots.len() as i32 {
        let why = "host.fact: this world's facts are out of step with the host's".to_string();
        state.unresolved = Some(why.clone());
        return throw_type_error(ctx, &why);
    }
    let (Some(name), Some(args_text)) = (text_of(ctx, *argv), text_of(ctx, *argv.add(1))) else {
        return q::JS_EXCEPTION;
    };
    let parsed_args: Json = match serde_json::from_str(&args_text) {
        Ok(value) => value,
        Err(err) => {
            let why = format!("fact {name}: invalid args JSON: {err}");
            state.unresolved = Some(why.clone());
            return throw_type_error(ctx, &why);
        }
    };
    let declared = &*state.declared;
    if !fact_is_declared(declared, &name, &parsed_args) {
        let why = format!("rule asked undeclared fact {name:?}");
        state.denied = Some(why.clone());
        return throw_type_error(ctx, &why);
    }
    let key = (name.clone(), args_text);
    if let Some(&at) = state.memo.get(&key) {
        if let Some(&slot) = state.slots.get(&at) {
            return q::JS_MKVAL(q::JS_TAG_INT, slot);
        }
    }
    if !state.budget.is_null() {
        let budget = &*state.budget;
        if budget.call_cap.get().is_some_and(|cap| Instant::now() >= cap) {
            budget.call_late.set(true);
            return throw_type_error(ctx, crate::apart::LATE);
        }
    }
    let bridge = &mut *state.facts;
    let began = thread_cpu();
    let asked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        bridge.host.read(&name, &parsed_args)
    }));
    if !state.budget.is_null() {
        let budget = &*state.budget;
        if let (Some(deadline), Some(began), Some(now)) = (budget.deadline.get(), began, thread_cpu()) {
            budget.deadline.set(Some(deadline + now.saturating_sub(began)));
        }
        if budget.call_cap.get().is_some_and(|cap| Instant::now() >= cap) {
            budget.call_late.set(true);
            return throw_type_error(ctx, crate::apart::LATE);
        }
    }
    match asked {
        Ok(Ok(value)) => {
            // `<serde_json::Value as Display>::fmt` is non-generic and stays compiled in `serde_json`
            // (opt-level 3 even in dev/test builds), avoiding a ~25 ms debug monomorphization penalty
            // on large fact answers like 490 KB `shell.read` trees.
            let json = value.to_string();
            if json.len() > state.max_fact_json_bytes {
                let why = format!(
                    "fact {name}: serialized answer ({} bytes) exceeds limit ({})",
                    json.len(),
                    state.max_fact_json_bytes
                );
                state.unresolved = Some(why.clone());
                return throw_type_error(ctx, &why);
            }
            let weight = fact_weight(&json);
            if weight > state.fact_weight_bytes {
                let why = format!(
                    "fact {name}: its answer ({} bytes of JSON) would take {weight} bytes in the rule's runtime, past the fact weight cap ({})",
                    json.len(),
                    state.fact_weight_bytes
                );
                state.unresolved = Some(why.clone());
                return throw_type_error(ctx, &why);
            }
            state.last_fact = Some((name.clone(), json.len(), weight));
            FACT_ANSWER_BYTES.with(|bytes| bytes.set(bytes.get().saturating_add(json.len())));
            let at = *state.memo.entry(key).or_insert_with(|| {
                let id = state.next_fact_id;
                state.next_fact_id += 1;
                id
            });
            let delivered = match &value {
                Value::Object(_) | Value::Array(_) => box_frozen_json(ctx, &json),
                _ => string_to(ctx, &json),
            };
            if !q::JS_IsException(delivered) {
                state.pending = Some(at);
            }
            delivered
        }
        Ok(Err(err)) => {
            let why = format!("fact {name}: {err}");
            state.unresolved = Some(why.clone());
            throw_type_error(ctx, &why)
        }
        Err(_) => {
            let why = format!("fact {name}: its reader panicked");
            state.unresolved = Some(why.clone());
            throw_type_error(ctx, &why)
        }
    }
}

// ---- Runtime & World ---------------------------------------------------------------------------

struct Runtime {
    rt: *mut q::JSRuntime,
    heap: Box<Heap>,
    budget: Box<Budget>,
    steps: u64,
}

impl Runtime {
    #[allow(unsafe_code, reason = "makes the runtime with this crate's allocator and interrupt hook over boxes the Runtime owns")]
    fn new(limits: &QuickJsLimits) -> Result<Self, String> {
        Self::new_for(limits, 0)
    }

    #[allow(unsafe_code, reason = "makes the runtime with this crate's allocator and interrupt hook over boxes the Runtime owns")]
    fn new_for(limits: &QuickJsLimits, engine_id: u64) -> Result<Self, String> {
        let slot = Arc::new(RuntimeSlot {
            engine_id: AtomicU64::new(engine_id),
            malloc_size: AtomicU64::new(0),
            malloc_count: AtomicU64::new(0),
            limit_bytes: limits.memory_bytes as u64,
        });
        let heap = Box::new(Heap {
            used: Cell::new(0),
            allocs: Cell::new(0),
            limit: Cell::new(limits.memory_bytes),
            hit: Cell::new(false),
            slot,
            head: Cell::new(std::ptr::null_mut()),
        });
        let budget = Box::new(Budget {
            deadline: Cell::new(None),
            tripped: Cell::new(false),
            call_cap: Cell::new(None),
            interrupt_lead: Duration::from_millis(limits.js_interrupt_lead_ms),
            call_late: Cell::new(false),
            steps_left: Cell::new(None),
            stepped: Cell::new(false),
        });
        let functions = q::JSMallocFunctions {
            js_calloc: Some(heap_calloc),
            js_malloc: Some(heap_malloc),
            js_free: Some(heap_free),
            js_realloc: Some(heap_realloc),
            js_malloc_usable_size: Some(heap_usable),
        };
        // SAFETY: `heap` and `budget` are boxed and owned by `Runtime`; `Drop` frees `self.rt`
        // before either box is dropped.
        let rt = unsafe { q::JS_NewRuntime2(&functions, &*heap as *const Heap as *mut c_void) };
        if rt.is_null() {
            return Err("the engine could not make a runtime inside the memory limit".to_string());
        }
        unsafe {
            q::JS_SetMaxStackSize(rt, limits.stack_bytes as q::size_t);
            q::JS_SetInterruptHandler(
                rt,
                Some(on_interrupt),
                &*budget as *const Budget as *mut c_void,
            );
        }
        register_runtime_slot(&heap.slot);
        Ok(Self {
            rt,
            heap,
            budget,
            steps: limits.steps,
        })
    }

    #[allow(unsafe_code, reason = "reads QuickJS runtime memory statistics through JS_ComputeMemoryUsage on the owning thread")]
    #[cfg(test)]
    fn memory_usage(&self) -> QuickJsMemoryUsage {
        let mut raw = std::mem::MaybeUninit::<q::JSMemoryUsage>::zeroed();
        unsafe { q::JS_ComputeMemoryUsage(self.rt, raw.as_mut_ptr()) };
        let raw = unsafe { raw.assume_init() };
        QuickJsMemoryUsage {
            malloc_size: raw.malloc_size.max(0) as u64,
            malloc_count: raw.malloc_count.max(0) as u64,
            memory_used_size: raw.memory_used_size.max(0) as u64,
            malloc_limit: raw.malloc_limit.max(0) as u64,
        }
    }

    fn arm(&self, wall: Duration, call_cap: Option<Instant>) -> Result<(), String> {
        let now = thread_cpu().ok_or_else(|| "the thread's CPU clock cannot be read".to_string())?;
        self.budget.tripped.set(false);
        self.budget.call_late.set(false);
        self.budget.stepped.set(false);
        self.budget
            .steps_left
            .set((self.steps > 0).then_some(self.steps));
        self.heap.hit.set(false);
        self.budget.call_cap.set(call_cap);
        self.budget.deadline.set(Some(now + wall));
        Ok(())
    }

    fn disarm(&self) {
        self.budget.deadline.set(None);
        self.budget.call_cap.set(None);
    }

    fn past(&self) -> bool {
        self.budget
            .deadline
            .get()
            .is_some_and(|deadline| thread_cpu().is_none_or(|now| now >= deadline))
    }

    fn bound(&self) -> Option<(Fault, &'static str)> {
        if self.budget.stepped.get() {
            Some((Fault::Steps, "stopped: past its step budget"))
        } else if self.budget.call_late.get() {
            Some((Fault::Wall, "stopped: the call's deadline came while it ran"))
        } else if self.budget.tripped.get() {
            Some((Fault::Wall, "stopped: past its wall budget"))
        } else if self.heap.hit.get() {
            Some((Fault::Memory, "stopped: past the memory limit"))
        } else {
            None
        }
    }
}

impl Drop for Runtime {
    #[allow(unsafe_code, reason = "frees the runtime this Runtime made, before the boxes its hooks read")]
    fn drop(&mut self) {
        self.heap.limit.set(usize::MAX);
        self.budget.deadline.set(None);
        self.budget.call_cap.set(None);
        unsafe { q::JS_FreeRuntime(self.rt) };
        // What QuickJS still holds now is held by nothing that can free it: the heap frees it, and says so.
        let (bytes, blocks) = unsafe { self.heap.reclaim() };
        if blocks > 0 {
            LEAKED_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
            LEAKED_BLOCKS.fetch_add(blocks as u64, Ordering::Relaxed);
            eprintln!("fleetd-hooks: a QuickJS runtime left {bytes} bytes in {blocks} blocks past JS_FreeRuntime; its heap freed them");
        }
    }
}

#[allow(unsafe_code, reason = "takes and frees the context's pending exception through the C API")]
unsafe fn exception_text(ctx: *mut q::JSContext) -> String {
    let thrown = q::JS_GetException(ctx);
    let text = text_of(ctx, thrown);
    q::JS_FreeValue(ctx, thrown);
    match text {
        Some(text) => text,
        None => {
            let again = q::JS_GetException(ctx);
            q::JS_FreeValue(ctx, again);
            "an exception that cannot be described".to_string()
        }
    }
}

struct World {
    ctx: *mut q::JSContext,
    call: q::JSValue,
    scalars: q::JSValue,
    /// The prelude's `reset`: a kept world made ready for the next hook call.
    reset: q::JSValue,
    current: q::JSValue,
    state: Box<CallState>,
    /// Each rule's `judge`, instantiated once in this world, by its module's compile serial.
    judges: HashMap<u64, q::JSValue>,
    /// The hook call ([`Call::seq`]) whose scalars this world was last begun with; none before the first.
    serving: Option<u64>,
}

impl World {
    #[allow(unsafe_code, reason = "makes and furnishes a rule context and loads the prelude through the C API")]
    fn new(rt: &Runtime, intrinsics: Intrinsics, limits: &QuickJsLimits) -> Result<Self, String> {
        unsafe {
            let ctx = match intrinsics {
                Intrinsics::Full => q::JS_NewContext(rt.rt),
                Intrinsics::Rules => {
                    let ctx = q::JS_NewContextRaw(rt.rt);
                    if !ctx.is_null() {
                        q::JS_AddIntrinsicRegExpCompiler(ctx);
                        if q::JS_AddIntrinsicBaseObjects(ctx) != 0
                            || q::JS_AddIntrinsicRegExp(ctx) != 0
                            || q::JS_AddIntrinsicJSON(ctx) != 0
                            || q::JS_AddIntrinsicMapSet(ctx) != 0
                            || q::JS_AddIntrinsicPromise(ctx) != 0
                        {
                            q::JS_FreeContext(ctx);
                            return Err("the engine could not furnish a context".to_string());
                        }
                    }
                    ctx
                }
            };
            if ctx.is_null() {
                return Err("the engine could not make a context".to_string());
            }
            let mut state = Box::new(CallState {
                facts: std::ptr::null_mut(),
                declared: std::ptr::null(),
                max_fact_json_bytes: limits.max_fact_json_bytes,
                fact_weight_bytes: limits.fact_weight_cap(),
                last_fact: None,
                denied: None,
                unresolved: None,
                memo: HashMap::new(),
                slots: BTreeMap::new(),
                pending: None,
                next_fact_id: 0,
                budget: &*rt.budget as *const Budget,
            });
            q::JS_SetContextOpaque(ctx, &mut *state as *mut CallState as *mut c_void);
            let fail = |ctx: *mut q::JSContext, why: String| -> Result<Self, String> {
                q::JS_SetContextOpaque(ctx, std::ptr::null_mut());
                q::JS_FreeContext(ctx);
                Err(why)
            };
            let code = prelude_bytecode()?;
            let boot = q::JS_ReadObject(
                ctx,
                code.as_ptr(),
                code.len() as q::size_t,
                q::JS_READ_OBJ_BYTECODE as c_int,
            );
            if q::JS_IsException(boot) {
                let why = exception_text(ctx);
                return fail(ctx, format!("the prelude would not load: {why}"));
            }
            let boot = q::JS_EvalFunction(ctx, boot);
            if q::JS_IsException(boot) {
                let why = exception_text(ctx);
                return fail(ctx, format!("the prelude would not run: {why}"));
            }
            let native = q::JS_NewCFunction2(
                ctx,
                Some(fact_native),
                c"fact".as_ptr(),
                2,
                q::JSCFunctionEnum_JS_CFUNC_generic,
                0,
            );
            let kept = q::JS_MKVAL(q::JS_TAG_INT, i32::try_from(limits.regexp_cache_max).unwrap_or(i32::MAX));
            let mut args = [native, kept];
            let made = q::JS_Call(ctx, boot, q::JS_UNDEFINED, 2, args.as_mut_ptr());
            q::JS_FreeValue(ctx, native);
            q::JS_FreeValue(ctx, boot);
            if q::JS_IsException(made) {
                let why = exception_text(ctx);
                return fail(ctx, format!("the prelude would not start: {why}"));
            }
            let call = q::JS_GetPropertyStr(ctx, made, c"call".as_ptr());
            let scalars = q::JS_GetPropertyStr(ctx, made, c"scalars".as_ptr());
            let reset = q::JS_GetPropertyStr(ctx, made, c"reset".as_ptr());
            q::JS_FreeValue(ctx, made);
            if !q::JS_IsFunction(ctx, call) || !q::JS_IsFunction(ctx, scalars) || !q::JS_IsFunction(ctx, reset) {
                q::JS_FreeValue(ctx, call);
                q::JS_FreeValue(ctx, scalars);
                q::JS_FreeValue(ctx, reset);
                return fail(
                    ctx,
                    "the prelude did not hand back its call/scalars/reset functions".to_string(),
                );
            }
            Ok(Self {
                ctx,
                call,
                scalars,
                reset,
                current: q::JS_UNDEFINED,
                state,
                judges: HashMap::new(),
                serving: None,
            })
        }
    }

    #[allow(unsafe_code, reason = "hands one call's scalars to the prelude through the C API")]
    fn begin(&mut self, header: &str, command: Option<&str>) -> Result<(), String> {
        self.state.memo.clear();
        self.state.slots.clear();
        self.state.pending = None;
        self.state.next_fact_id = 0;
        unsafe {
            let text = string_to(self.ctx, header);
            if q::JS_IsException(text) {
                return Err(exception_text(self.ctx));
            }
            let command = match command {
                Some(command) => string_to(self.ctx, command),
                None => q::JS_NULL,
            };
            if q::JS_IsException(command) {
                q::JS_FreeValue(self.ctx, text);
                return Err(exception_text(self.ctx));
            }
            let mut args = [text, command];
            let parsed = q::JS_Call(
                self.ctx,
                self.scalars,
                q::JS_UNDEFINED,
                2,
                args.as_mut_ptr(),
            );
            q::JS_FreeValue(self.ctx, text);
            q::JS_FreeValue(self.ctx, command);
            if q::JS_IsException(parsed) {
                return Err(exception_text(self.ctx));
            }
            q::JS_FreeValue(self.ctx, self.current);
            self.current = parsed;
        }
        Ok(())
    }

    /// Reset globals and drop per-call scalars and fact memo while keeping compiled modules warm.
    #[allow(unsafe_code, reason = "frees current scalars and resets the world through the C API")]
    fn clear_scratch(&mut self) -> bool {
        self.state.memo.clear();
        self.state.slots.clear();
        self.state.pending = None;
        self.state.next_fact_id = 0;
        self.serving = None;
        unsafe {
            q::JS_FreeValue(self.ctx, self.current);
            self.current = q::JS_UNDEFINED;
        }
        self.reset()
    }

    #[allow(unsafe_code, reason = "calls the prelude's reset through the C API and frees its answer")]
    fn reset(&mut self) -> bool {
        unsafe {
            let said = q::JS_Call(self.ctx, self.reset, q::JS_UNDEFINED, 0, std::ptr::null_mut());
            let clean = q::JS_VALUE_GET_TAG(said) == q::JS_TAG_BOOL && q::JS_VALUE_GET_BOOL(said);
            if q::JS_IsException(said) {
                let thrown = q::JS_GetException(self.ctx);
                q::JS_FreeValue(self.ctx, thrown);
            }
            q::JS_FreeValue(self.ctx, said);
            clean
        }
    }

    /// The rule's `judge`, from this world's own instance of its module, instantiated on the first ask. The value stays
    /// owned by the world (freed in its `Drop`); the caller only borrows it.
    fn judge_of(&mut self, module: &CompiledModule, counts: &Counters) -> Result<q::JSValue, (Fault, String)> {
        if let Some(judge) = self.judges.get(&module.serial) {
            return Ok(*judge);
        }
        counts.modules.fetch_add(1, Ordering::Relaxed);
        let judge = self.load_judge(&module.file, &module.bytecode)?;
        self.judges.insert(module.serial, judge);
        Ok(judge)
    }

    #[allow(unsafe_code, reason = "reads back bytecode this process compiled and evaluates the module through the C API")]
    fn load_judge(&mut self, file: &str, code: &[u8]) -> Result<q::JSValue, (Fault, String)> {
        unsafe {
            let module = q::JS_ReadObject(
                self.ctx,
                code.as_ptr(),
                code.len() as q::size_t,
                q::JS_READ_OBJ_BYTECODE as c_int,
            );
            if q::JS_IsException(module) {
                return Err((
                    Fault::Engine,
                    format!(
                        "{file}: its bytecode would not load: {}",
                        exception_text(self.ctx)
                    ),
                ));
            }
            if q::JS_VALUE_GET_TAG(module) != q::JS_TAG_MODULE {
                q::JS_FreeValue(self.ctx, module);
                return Err((Fault::Engine, format!("{file}: its bytecode is not a module")));
            }
            let def = q::JS_VALUE_GET_PTR(module) as *mut q::JSModuleDef;
            if q::JS_ResolveModule(self.ctx, module) < 0 {
                q::JS_FreeValue(self.ctx, module);
                return Err((Fault::Threw, format!("{file}: {}", exception_text(self.ctx))));
            }
            let done = q::JS_EvalFunction(self.ctx, module);
            if q::JS_IsException(done) {
                return Err((Fault::Threw, format!("{file}: {}", exception_text(self.ctx))));
            }
            let settled = q::JS_PromiseState(self.ctx, done);
            if settled == q::JSPromiseStateEnum_JS_PROMISE_REJECTED {
                let thrown = q::JS_PromiseResult(self.ctx, done);
                let why = text_of(self.ctx, thrown).unwrap_or_else(|| exception_text(self.ctx));
                q::JS_FreeValue(self.ctx, thrown);
                q::JS_FreeValue(self.ctx, done);
                return Err((Fault::Threw, format!("{file}: {why}")));
            }
            q::JS_FreeValue(self.ctx, done);
            if settled == q::JSPromiseStateEnum_JS_PROMISE_PENDING {
                return Err((
                    Fault::Threw,
                    format!("{file}: its top level awaits, and nothing here can be awaited"),
                ));
            }
            let namespace = q::JS_GetModuleNamespace(self.ctx, def);
            if q::JS_IsException(namespace) {
                return Err((Fault::Engine, format!("{file}: {}", exception_text(self.ctx))));
            }
            let judge = q::JS_GetPropertyStr(self.ctx, namespace, c"judge".as_ptr());
            q::JS_FreeValue(self.ctx, namespace);
            if q::JS_IsException(judge) {
                return Err((Fault::Threw, format!("{file}: {}", exception_text(self.ctx))));
            }
            if !q::JS_IsFunction(self.ctx, judge) {
                q::JS_FreeValue(self.ctx, judge);
                return Err((
                    Fault::MissingExport,
                    format!("{file} exports no function named judge"),
                ));
            }
            Ok(judge)
        }
    }

    #[allow(unsafe_code, reason = "reads back bytecode this process compiled and reads its descriptor through the C API")]
    fn descriptor_of(&mut self, file: &str, code: &[u8]) -> Result<String, String> {
        unsafe {
            let module = q::JS_ReadObject(
                self.ctx,
                code.as_ptr(),
                code.len() as q::size_t,
                q::JS_READ_OBJ_BYTECODE as c_int,
            );
            if q::JS_IsException(module) {
                return Err(exception_text(self.ctx));
            }
            let def = q::JS_VALUE_GET_PTR(module) as *mut q::JSModuleDef;
            if q::JS_ResolveModule(self.ctx, module) < 0 {
                q::JS_FreeValue(self.ctx, module);
                return Err(exception_text(self.ctx));
            }
            let done = q::JS_EvalFunction(self.ctx, module);
            if q::JS_IsException(done) {
                return Err(exception_text(self.ctx));
            }
            let settled = q::JS_PromiseState(self.ctx, done);
            if settled != q::JSPromiseStateEnum_JS_PROMISE_FULFILLED {
                let thrown = q::JS_PromiseResult(self.ctx, done);
                let why = text_of(self.ctx, thrown).unwrap_or_else(|| exception_text(self.ctx));
                q::JS_FreeValue(self.ctx, thrown);
                q::JS_FreeValue(self.ctx, done);
                return Err(if settled == q::JSPromiseStateEnum_JS_PROMISE_REJECTED {
                    why
                } else {
                    "its top level awaits, and nothing here can be awaited".to_string()
                });
            }
            q::JS_FreeValue(self.ctx, done);
            let namespace = q::JS_GetModuleNamespace(self.ctx, def);
            if q::JS_IsException(namespace) {
                return Err(exception_text(self.ctx));
            }
            let judge = q::JS_GetPropertyStr(self.ctx, namespace, c"judge".as_ptr());
            let has_judge = q::JS_IsFunction(self.ctx, judge);
            q::JS_FreeValue(self.ctx, judge);
            let descriptor = q::JS_GetPropertyStr(self.ctx, namespace, c"descriptor".as_ptr());
            q::JS_FreeValue(self.ctx, namespace);
            if !has_judge {
                q::JS_FreeValue(self.ctx, descriptor);
                return Err(format!("{file} exports no function named judge"));
            }
            if q::JS_IsException(descriptor) {
                return Err(exception_text(self.ctx));
            }
            if !q::JS_IsObject(descriptor) {
                q::JS_FreeValue(self.ctx, descriptor);
                return Err(format!("{file} exports no descriptor object"));
            }
            let json =
                q::JS_JSONStringify(self.ctx, descriptor, q::JS_UNDEFINED, q::JS_UNDEFINED);
            q::JS_FreeValue(self.ctx, descriptor);
            if q::JS_IsException(json) {
                return Err(exception_text(self.ctx));
            }
            let text = text_of(self.ctx, json);
            q::JS_FreeValue(self.ctx, json);
            text.ok_or_else(|| "the descriptor cannot be written as JSON".to_string())
        }
    }

    #[allow(unsafe_code, reason = "calls the judge through the C API with the call's FactBridge alive for the whole call")]
    fn ask(
        &mut self,
        rt: &Runtime,
        judge: q::JSValue,
        descriptor: &Descriptor,
        facts: &mut dyn FactHost,
    ) -> (RuleVerdict, Vec<Effect>) {
        let mut bridge = FactBridge { host: facts };
        // SAFETY: `bridge` lives for the entire `JS_Call` below, and `self.state.facts` is cleared
        // immediately after `JS_Call` returns.
        self.state.facts =
            (&mut bridge as *mut FactBridge<'_>).cast::<FactBridge<'static>>();
        self.state.declared = &descriptor.facts as *const Vec<String>;
        self.state.denied = None;
        self.state.unresolved = None;
        self.state.last_fact = None;
        FACT_ANSWER_BYTES.with(|bytes| bytes.set(0));
        let out = unsafe {
            let mut args = [judge, self.current];
            let said = q::JS_Call(self.ctx, self.call, q::JS_UNDEFINED, 2, args.as_mut_ptr());
            let result = if let Some((fault, why)) = rt.bound() {
                if q::JS_IsException(said) {
                    let thrown = q::JS_GetException(self.ctx);
                    q::JS_FreeValue(self.ctx, thrown);
                }
                let why = match (&fault, self.state.last_fact.take()) {
                    // A memory trip names the last fact the rule was handed and its size.
                    (Fault::Memory, Some((name, json, weight))) => {
                        let why = format!("{why} (last fact {name}: {json} bytes of JSON, {weight} in the runtime)");
                        eprintln!("fleetd-hooks: rule {}: {why}", descriptor.id);
                        why
                    }
                    _ => why.to_string(),
                };
                (RuleVerdict::CannotDecide { why, fault }, Vec::new())
            } else if q::JS_IsException(said) {
                let why = exception_text(self.ctx);
                let verdict = if let Some((fault, bound)) = rt.bound() {
                    RuleVerdict::CannotDecide {
                        why: bound.to_string(),
                        fault,
                    }
                } else if let Some(denied) = self.state.denied.take() {
                    RuleVerdict::CannotDecide {
                        why: denied,
                        fault: Fault::UndeclaredFact,
                    }
                } else if let Some(unresolved) = self.state.unresolved.take() {
                    RuleVerdict::CannotDecide {
                        why: unresolved,
                        fault: Fault::FactUnresolved,
                    }
                } else if why.contains("stack size exceeded") || why.contains("stack overflow") {
                    RuleVerdict::CannotDecide {
                        why: format!("stopped: past the stack limit ({why})"),
                        fault: Fault::Stack,
                    }
                } else {
                    RuleVerdict::CannotDecide {
                        why,
                        fault: Fault::Threw,
                    }
                };
                (verdict, Vec::new())
            } else if let Some(denied) = self.state.denied.take() {
                (
                    RuleVerdict::CannotDecide {
                        why: denied,
                        fault: Fault::UndeclaredFact,
                    },
                    Vec::new(),
                )
            } else if let Some(unresolved) = self.state.unresolved.take() {
                (
                    RuleVerdict::CannotDecide {
                        why: unresolved,
                        fault: Fault::FactUnresolved,
                    },
                    Vec::new(),
                )
            } else if q::JS_IsUndefined(said) {
                parse_script_answer(None, &descriptor.effects)
            } else {
                match text_of(self.ctx, said) {
                    Some(text) => parse_script_answer(Some(&text), &descriptor.effects),
                    None => (
                        RuleVerdict::CannotDecide {
                            why: exception_text(self.ctx),
                            fault: Fault::BadVerdict,
                        },
                        Vec::new(),
                    ),
                }
            };
            q::JS_FreeValue(self.ctx, said);
            result
        };
        self.state.facts = std::ptr::null_mut();
        self.state.declared = std::ptr::null();
        out
    }
}

impl Drop for World {
    #[allow(unsafe_code, reason = "frees the values and the context this World made")]
    fn drop(&mut self) {
        unsafe {
            for judge in std::mem::take(&mut self.judges).into_values() {
                q::JS_FreeValue(self.ctx, judge);
            }
            q::JS_FreeValue(self.ctx, self.current);
            q::JS_FreeValue(self.ctx, self.call);
            q::JS_FreeValue(self.ctx, self.scalars);
            q::JS_FreeValue(self.ctx, self.reset);
            q::JS_SetContextOpaque(self.ctx, std::ptr::null_mut());
            q::JS_FreeContext(self.ctx);
        }
    }
}

// ---- compilation helpers -----------------------------------------------------------------------

#[allow(unsafe_code, reason = "compiles one source to bytecode in a context of its own through the C API")]
fn compile_to_bytecode(
    rt: &Runtime,
    file: &str,
    source: &str,
    module: bool,
) -> Result<Vec<u8>, String> {
    let name = CString::new(file).map_err(|_| "a rule file name holds a NUL byte".to_string())?;
    let text = CString::new(source).map_err(|_| format!("{file} holds a NUL byte"))?;
    let kind = if module {
        q::JS_EVAL_TYPE_MODULE
    } else {
        q::JS_EVAL_TYPE_GLOBAL | q::JS_EVAL_FLAG_STRICT
    };
    unsafe {
        let ctx = q::JS_NewContextRaw(rt.rt);
        if ctx.is_null() {
            return Err("the engine could not make a context to compile in".to_string());
        }
        q::JS_AddIntrinsicRegExpCompiler(ctx);
        if q::JS_AddIntrinsicBaseObjects(ctx) != 0
            || q::JS_AddIntrinsicEval(ctx) != 0
            || q::JS_AddIntrinsicRegExp(ctx) != 0
        {
            q::JS_FreeContext(ctx);
            return Err("the engine could not furnish a context to compile in".to_string());
        }
        let compiled = q::JS_Eval(
            ctx,
            text.as_ptr(),
            source.len() as q::size_t,
            name.as_ptr(),
            (kind | q::JS_EVAL_FLAG_COMPILE_ONLY) as c_int,
        );
        if q::JS_IsException(compiled) {
            let why = exception_text(ctx);
            q::JS_FreeContext(ctx);
            return Err(why);
        }
        let mut size: q::size_t = 0;
        let flags = (q::JS_WRITE_OBJ_BYTECODE | q::JS_WRITE_OBJ_STRIP_SOURCE) as c_int;
        let buffer = q::JS_WriteObject(ctx, &mut size, compiled, flags);
        q::JS_FreeValue(ctx, compiled);
        if buffer.is_null() {
            let why = exception_text(ctx);
            q::JS_FreeContext(ctx);
            return Err(format!("the bytecode could not be written: {why}"));
        }
        let bytes = std::slice::from_raw_parts(buffer, size as usize).to_vec();
        q::js_free(ctx, buffer as *mut c_void);
        q::JS_FreeContext(ctx);
        Ok(bytes)
    }
}

static PRELUDE_CODE: OnceLock<Result<Vec<u8>, String>> = OnceLock::new();

const COMPILE_CACHE_CAP: usize = 256;
type CompileCacheKey = (String, Intrinsics);
type CompileCacheValue = (Descriptor, Arc<[u8]>);
static COMPILE_CACHE: OnceLock<Mutex<HashMap<CompileCacheKey, CompileCacheValue>>> = OnceLock::new();

fn compile_wall_us(limits: &QuickJsLimits) -> u64 {
    limits
        .wall_us
        .saturating_mul(limits.compile_wall_multiplier)
        .max(limits.compile_min_wall_us)
}

fn prelude_bytecode_bytes() -> u64 {
    PRELUDE_CODE
        .get()
        .and_then(|r| r.as_ref().ok())
        .map_or(0, |v| v.capacity() as u64)
}

fn prelude_bytecode() -> Result<&'static [u8], String> {
    PRELUDE_CODE
        .get_or_init(|| {
            let rt = Runtime::new(&QuickJsLimits::default())?;
            compile_to_bytecode(&rt, "<host prelude>", PRELUDE, false)
        })
        .as_ref()
        .map(Vec::as_slice)
        .map_err(String::clone)
}

// ---- descriptor & verdict JSON decoding --------------------------------------------------------

fn parse_descriptor(text: &str) -> Result<Descriptor, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|err| format!("descriptor is not JSON: {err}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "descriptor must be a JSON object".to_string())?;
    let id = req_string(obj, "id")?;
    let events = req_strings(obj, "events")?;
    let phase = req_string(obj, "phase")?;
    if !matches!(phase.as_str(), "preflight" | "judge" | "settle") {
        return Err(format!(
            "descriptor.phase must be preflight, judge, or settle, got {phase:?}"
        ));
    }
    let cost = req_string(obj, "cost")?;
    let facts = opt_strings(obj, "facts")?;
    let effects = opt_strings(obj, "effects")?;
    let case = opt_string(obj, "case")?;
    let ends = opt_string(obj, "ends")?;
    if let Some(ref raw) = ends {
        if fleetd_infra::time::UtcTimestamp::parse_iso_utc(raw).is_none() {
            return Err(format!("descriptor.ends must be YYYY-MM-DD or RFC3339 UTC, got {raw:?}"));
        }
    }
    let mode = opt_string(obj, "mode")?;
    if let Some(ref m) = mode {
        if !matches!(m.as_str(), "note" | "refuse") {
            return Err(format!("descriptor.mode must be note or refuse, got {m:?}"));
        }
    }
    Ok(Descriptor {
        id,
        events,
        phase,
        cost,
        facts,
        effects,
        case,
        ends,
        mode,
    })
}

fn opt_string(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => req_string(obj, key).map(Some),
    }
}

fn req_string(obj: &Map<String, Value>, key: &str) -> Result<String, String> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("descriptor.{key} must be a non-empty string"))
}

fn req_strings(obj: &Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    let arr = obj
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("descriptor.{key} must be an array of strings"))?;
    arr.iter()
        .map(|v| {
            v.as_str()
                .map(ToOwned::to_owned)
                .ok_or_else(|| format!("descriptor.{key} must contain strings"))
        })
        .collect()
}

fn opt_strings(obj: &Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    match obj.get(key) {
        None => Ok(Vec::new()),
        Some(_) => req_strings(obj, key),
    }
}

fn parse_script_answer(
    text: Option<&str>,
    declared_effects: &[String],
) -> (RuleVerdict, Vec<Effect>) {
    let Some(text) = text else {
        return (
            RuleVerdict::CannotDecide {
                why: "judge returned nothing".to_string(),
                fault: Fault::BadVerdict,
            },
            Vec::new(),
        );
    };
    let value: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(err) => {
            return (
                RuleVerdict::CannotDecide {
                    why: format!("judge returned text that is not JSON: {err}"),
                    fault: Fault::BadVerdict,
                },
                Vec::new(),
            );
        }
    };
    let Some(map) = value.as_object() else {
        return (
            RuleVerdict::CannotDecide {
                why: "judge did not return a verdict object".to_string(),
                fault: Fault::BadVerdict,
            },
            Vec::new(),
        );
    };
    let declared: BTreeSet<&str> = declared_effects.iter().map(String::as_str).collect();
    let effects = match parse_effects(map.get("effects"), &declared) {
        Ok(effects) => effects,
        Err((fault, why)) => {
            return (RuleVerdict::CannotDecide { why, fault }, Vec::new());
        }
    };
    let verdict = parse_verdict_map(map);
    if matches!(verdict, RuleVerdict::CannotDecide { .. }) {
        (verdict, Vec::new())
    } else {
        (verdict, effects)
    }
}

fn parse_effects(
    value: Option<&Value>,
    declared: &BTreeSet<&str>,
) -> Result<Vec<Effect>, (Fault, String)> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err((Fault::BadVerdict, "verdict.effects must be a list".to_string()));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err((Fault::BadVerdict, "effect entry must be an object".to_string()));
        };
        let Some(op) = obj.get("op").and_then(Value::as_str) else {
            return Err((Fault::BadVerdict, "effect.op must be a string".to_string()));
        };
        if !declared.contains(op) {
            return Err((
                Fault::UndeclaredEffect,
                format!("rule returned undeclared effect {op:?}"),
            ));
        }
        let args = obj.get("args").cloned().unwrap_or(Value::Null);
        out.push(Effect {
            op: op.to_string(),
            args,
        });
    }
    Ok(out)
}

fn parse_verdict_map(map: &Map<String, Value>) -> RuleVerdict {
    let Some(kind) = map.get("kind").and_then(Value::as_str) else {
        return RuleVerdict::CannotDecide {
            why: "verdict has no string kind".to_string(),
            fault: Fault::BadVerdict,
        };
    };
    let (required, optional): (&[&str], &[&str]) = match kind {
        "refuse" => (&["reason"], &["name", "effects", "cell"]),
        "missing" => (&["lines"], &["also", "switches", "name", "effects"]),
        "note" | "prefix" => (&["text"], &["effects"]),
        "rewrite" => (
            &[],
            &["fields", "command", "prefix", "note", "prefix_takes_arg", "effects"],
        ),
        "abstain" => (&[], &["effects"]),
        "cannot_decide" => (&["why"], &["effects"]),
        other => {
            return RuleVerdict::CannotDecide {
                why: format!("unknown verdict kind {other:?}"),
                fault: Fault::BadVerdict,
            };
        }
    };
    for key in map.keys() {
        if key != "kind" && !required.contains(&key.as_str()) && !optional.contains(&key.as_str()) {
            return RuleVerdict::CannotDecide {
                why: format!("verdict {kind} has unknown key {key:?}"),
                fault: Fault::BadVerdict,
            };
        }
    }
    let bad = |why: String| RuleVerdict::CannotDecide {
        why,
        fault: Fault::BadVerdict,
    };
    let get_str = |key: &str| -> Result<String, RuleVerdict> {
        map.get(key)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| bad(format!("verdict {kind}.{key} must be a string")))
    };
    let opt_str = |key: &str| -> Result<Option<String>, RuleVerdict> {
        match map.get(key) {
            None => Ok(None),
            Some(_) => get_str(key).map(Some),
        }
    };
    let opt_strs = |key: &str| -> Result<Vec<String>, RuleVerdict> {
        match map.get(key) {
            None => Ok(Vec::new()),
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(ToOwned::to_owned)
                        .ok_or_else(|| bad(format!("verdict {kind}.{key} must be strings")))
                })
                .collect(),
            Some(_) => Err(bad(format!("verdict {kind}.{key} must be a list of strings"))),
        }
    };
    let built = (|| -> Result<RuleVerdict, RuleVerdict> {
        Ok(match kind {
            "refuse" => RuleVerdict::Refuse {
                reason: get_str("reason")?,
                name: opt_str("name")?,
                cell: opt_str("cell")?.filter(|s| !s.is_empty()),
            },
            "missing" => {
                let rows = map
                    .get("lines")
                    .and_then(Value::as_array)
                    .ok_or_else(|| bad("verdict missing.lines must be a list".to_string()))?;
                let mut lines = Vec::with_capacity(rows.len());
                for row in rows {
                    let obj = row
                        .as_object()
                        .ok_or_else(|| bad("missing line must be an object".to_string()))?;
                    let check = obj
                        .get("check")
                        .and_then(Value::as_str)
                        .ok_or_else(|| bad("missing line.check must be a string".to_string()))?
                        .to_string();
                    let paste = obj
                        .get("paste")
                        .and_then(Value::as_str)
                        .ok_or_else(|| bad("missing line.paste must be a string".to_string()))?
                        .to_string();
                    let why = obj
                        .get("why")
                        .and_then(Value::as_str)
                        .ok_or_else(|| bad("missing line.why must be a string".to_string()))?
                        .to_string();
                    lines.push(Line { check, paste, why });
                }
                RuleVerdict::Missing {
                    lines,
                    also: opt_strs("also")?,
                    switches: opt_strs("switches")?,
                    name: opt_str("name")?,
                }
            }
            "note" => RuleVerdict::Note {
                text: get_str("text")?,
            },
            "prefix" => RuleVerdict::Prefix {
                text: get_str("text")?,
            },
            "rewrite" => {
                let fields = match map.get("fields") {
                    None => Map::new(),
                    Some(Value::Object(obj)) => obj.clone(),
                    Some(_) => return Err(bad("verdict rewrite.fields must be an object".into())),
                };
                let prefix_takes_arg = match map.get("prefix_takes_arg") {
                    None => false,
                    Some(Value::Bool(b)) => *b,
                    Some(_) => {
                        return Err(bad("verdict rewrite.prefix_takes_arg must be bool".into()))
                    }
                };
                RuleVerdict::Rewrite {
                    fields,
                    command: opt_str("command")?,
                    prefix: opt_str("prefix")?.unwrap_or_default(),
                    note: opt_str("note")?,
                    prefix_takes_arg,
                }
            }
            "abstain" => RuleVerdict::Abstain,
            _ => RuleVerdict::CannotDecide {
                why: get_str("why")?,
                fault: Fault::Rule,
            },
        })
    })();
    built.unwrap_or_else(|verdict| verdict)
}

// ---- Engine trait implementation ---------------------------------------------------------------

impl Engine for QuickJsEngine {
    fn name(&self) -> &'static str {
        "quickjs"
    }

    fn extension(&self) -> &'static str {
        "ts"
    }

    fn call_facts(&self, call: &Call) -> Option<Box<dyn FactHost>> {
        let provider = self.config.fact_provider.as_ref()?;
        self.counts.fact_hosts.fetch_add(1, Ordering::Relaxed);
        Some(provider(call))
    }

    fn counts(&self) -> EngineCounts {
        EngineCounts {
            runtimes: self.counts.runtimes.load(Ordering::Relaxed),
            worlds: self.counts.worlds.load(Ordering::Relaxed),
            modules: self.counts.modules.load(Ordering::Relaxed),
            fact_hosts: self.counts.fact_hosts.load(Ordering::Relaxed),
        }
    }

    fn heap_census(&self) -> QuickJsHeapCensus {
        QuickJsEngine::heap_census(self)
    }

    fn fact_answer_bytes(&self) -> Option<u64> {
        Some(fact_answer_bytes())
    }

    fn compile(&self, file: &str, source: &str) -> Result<Compiled, String> {
        self.compile_within(file, source, compile_wall_us(&self.config.limits))
    }

    fn compile_at_start(&self, file: &str, source: &str) -> Result<Compiled, String> {
        let wall_us = self.config.limits.start_load_us.max(compile_wall_us(&self.config.limits));
        self.compile_within(file, source, wall_us).map_err(|why| match why.strip_prefix(LOAD_PAST_WALL) {
            Some(_) => format!("{LOAD_PAST_WALL} of {} ms of CPU ({START_LOAD_KEY})", wall_us / 1000),
            None => why,
        })
    }

    #[allow(unsafe_code, reason = "resets the runtime's stack top and frees the judge value through the C API")]
    fn run(&self, rule: &Compiled, call: &Call, facts: &mut dyn FactHost) -> ScriptOutcome {
        let module = {
            let Ok(modules) = self.modules.read() else {
                return ScriptOutcome::Unavailable("QuickJsEngine module table lock poisoned".into());
            };
            let Some(found) = modules.get(&rule.descriptor.id) else {
                return ScriptOutcome::Unavailable(format!(
                    "rule {:?} was not compiled by this QuickJsEngine",
                    rule.descriptor.id
                ));
            };
            Arc::clone(found)
        };

        let scalars = Scalars::of_call(call);
        let mut header = scalars.header_json();
        for (name, ids) in call.guards_down() {
            header[name] = ids.as_slice().into();
        }
        let header = match serde_json::to_string(&header) {
            Ok(text) => text,
            Err(err) => {
                return ScriptOutcome::Unavailable(format!("scalars could not serialize: {err}"));
            }
        };
        let command = scalars.command.as_deref();
        if let Some(text) = command.filter(|text| text.len() > self.config.limits.command_bytes) {
            return ScriptOutcome::Verdict {
                verdict: RuleVerdict::CannotDecide {
                    why: format!(
                        "the command is {} bytes, past the {} a rule is handed",
                        text.len(),
                        self.config.limits.command_bytes
                    ),
                    fault: Fault::FactUnresolved,
                },
                effects: Vec::new(),
            };
        }

        let key = self.warm_key();
        let wall = Duration::from_micros(self.config.limits.wall_for(&rule.descriptor));
        WARM.with(|cell| match cell.try_borrow_mut() {
            Ok(mut slot) => {
                if slot.as_ref().is_some_and(|warm| warm.key != key) {
                    *slot = None;
                }
                let (outcome, keep) =
                    self.run_warm(&mut slot, key, &module, rule, call, &header, command, wall, facts);
                if !keep {
                    *slot = None;
                }
                outcome
            }
            // A rule run from inside another rule's fact read on this same thread: the kept world is mid-call, so this
            // one gets a world of its own, dropped after.
            Err(_) => self.run_warm(&mut None, key, &module, rule, call, &header, command, wall, facts).0,
        })
    }
}

impl QuickJsEngine {
    /// Load one rule file within `wall_us` of this thread's CPU time: compile it, then read its descriptor in a world of
    /// its own (the process's first load compiles the prelude too, on the same clock).
    fn compile_within(&self, file: &str, source: &str, wall_us: u64) -> Result<Compiled, String> {
        let def = QuickJsLimits::default();
        let use_cache = !file.contains('\0')
            && self.config.limits.memory_bytes >= def.memory_bytes
            && self.config.limits.stack_bytes >= def.stack_bytes
            && wall_us >= compile_wall_us(&def)
            && self.config.limits.steps == 0;
        let cache_key = use_cache.then(|| {
            (crate::host::content_digest(source.as_bytes()), self.config.intrinsics)
        });
        if let Some(ref key) = cache_key {
            if let Some(cache) = COMPILE_CACHE.get() {
                let hit = cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(key)
                    .map(|(desc, code)| (desc.clone(), code.to_vec()));
                if let Some((descriptor, bytecode)) = hit {
                    let mut modules = self
                        .modules
                        .write()
                        .map_err(|_| "QuickJsEngine module table lock poisoned".to_string())?;
                    modules.insert(
                        descriptor.id.clone(),
                        Arc::new(CompiledModule {
                            serial: NEXT_MODULE.fetch_add(1, Ordering::Relaxed),
                            file: file.to_string(),
                            bytecode,
                        }),
                    );
                    return Ok(Compiled { descriptor });
                }
            }
        }
        let stripped = strip::strip(source)?;
        let rt = Runtime::new_for(&self.config.limits, self.id)?;
        rt.arm(Duration::from_micros(wall_us), None)?;
        let built = (|| -> Result<(Descriptor, Vec<u8>), String> {
            let code = compile_to_bytecode(&rt, file, &stripped, true)?;
            let mut world = World::new(&rt, self.config.intrinsics, &self.config.limits)?;
            let json = world.descriptor_of(file, &code)?;
            drop(world);
            let descriptor = parse_descriptor(&json)?;
            Ok((descriptor, code))
        })();
        let bound = rt.bound();
        rt.disarm();
        let (descriptor, bytecode) = match (built, bound) {
            (_, Some((Fault::Wall, _))) => return Err(LOAD_PAST_WALL.to_string()),
            (_, Some((_, why))) => return Err(format!("the load was {why}")),
            (Ok(pair), None) => pair,
            (Err(err), None) => return Err(err),
        };
        if let Some(key) = cache_key {
            let mut cache = COMPILE_CACHE
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if cache.len() >= COMPILE_CACHE_CAP && !cache.contains_key(&key) {
                cache.clear();
            }
            cache.insert(key, (descriptor.clone(), Arc::from(bytecode.as_slice())));
        }
        let mut modules = self
            .modules
            .write()
            .map_err(|_| "QuickJsEngine module table lock poisoned".to_string())?;
        modules.insert(
            descriptor.id.clone(),
            Arc::new(CompiledModule {
                serial: NEXT_MODULE.fetch_add(1, Ordering::Relaxed),
                file: file.to_string(),
                bytecode,
            }),
        );
        Ok(Compiled { descriptor })
    }

    /// One rule in this thread's kept world, making the runtime and the world when there are none. The flag is false
    /// when the runtime must not serve again (a bound was hit, a job is left pending, or it could not be made).
    #[allow(clippy::too_many_arguments)]
    #[allow(unsafe_code, reason = "resets the kept runtime's stack top and reads its job queue through the C API")]
    fn run_warm(
        &self,
        slot: &mut Option<Warm>,
        key: WarmKey,
        module: &CompiledModule,
        rule: &Compiled,
        call: &Call,
        header: &str,
        command: Option<&str>,
        wall: Duration,
        facts: &mut dyn FactHost,
    ) -> (ScriptOutcome, bool) {
        if slot.is_none() {
            match Runtime::new_for(&self.config.limits, self.id) {
                Ok(runtime) => {
                    self.counts.runtimes.fetch_add(1, Ordering::Relaxed);
                    *slot = Some(Warm { world: None, runtime, key, engine: self.id });
                }
                Err(why) => return (ScriptOutcome::Unavailable(why), false),
            }
        }
        let Some(warm) = slot.as_mut() else {
            return (ScriptOutcome::Unavailable("no runtime".into()), false);
        };
        let engine_changed = warm.engine != self.id;
        if engine_changed {
            warm.runtime.heap.slot.engine_id.store(self.id, Ordering::Relaxed);
            warm.engine = self.id;
            if warm.world.as_ref().is_some_and(|world| {
                world.judges.len() >= WORLD_JUDGES_CAP
                    || warm.runtime.heap.used.get() >= warm.runtime.heap.limit.get() / 4
            }) {
                warm.world = None;
            }
        }
        let rt = &warm.runtime;
        // The stack limit is measured from here, wherever the caller's stack is this time.
        unsafe { q::JS_UpdateStackTop(rt.rt) };
        if let Err(why) = rt.arm(wall, crate::apart::call_cap(call)) {
            return (ScriptOutcome::Unavailable(why), true);
        }
        // A setup that failed: the bound it hit (the runtime is spent), else the engine's own failure (the world is).
        let fail_setup = |why: String| {
            let bound = rt.bound();
            rt.disarm();
            match bound {
                Some((fault, text)) => (
                    ScriptOutcome::Verdict {
                        verdict: RuleVerdict::CannotDecide { why: text.to_string(), fault },
                        effects: Vec::new(),
                    },
                    false,
                ),
                None => (ScriptOutcome::Unavailable(why), true),
            }
        };

        let seq = call.seq();
        // The world another call (or another engine) ran in is put back as the prelude left it, under this rule's
        // budget; a dirty one goes.
        if warm.world.as_mut().is_some_and(|world| {
            let needs_reset = engine_changed || world.serving.is_some_and(|s| s != seq);
            if engine_changed {
                world.serving = None;
            }
            needs_reset && !world.reset()
        }) {
            warm.world = None;
        }
        if warm.world.is_none() {
            match World::new(rt, self.config.intrinsics, &self.config.limits) {
                Ok(world) => {
                    self.counts.worlds.fetch_add(1, Ordering::Relaxed);
                    warm.world = Some(world);
                }
                Err(why) => return fail_setup(why),
            }
        }
        let Some(world) = warm.world.as_mut() else {
            return fail_setup("no script world".into());
        };
        world.state.max_fact_json_bytes = self.config.limits.max_fact_json_bytes;
        world.state.fact_weight_bytes = self.config.limits.fact_weight_cap();
        if world.serving != Some(seq) {
            if let Err(why) = world.begin(header, command) {
                warm.world = None;
                return fail_setup(why);
            }
            world.serving = Some(seq);
        }
        let judge = match world.judge_of(module, &self.counts) {
            Ok(judge) => judge,
            Err((fault, why)) => {
                let bound = rt.bound();
                rt.disarm();
                let (fault, why) = match bound {
                    Some((b, text)) => (b, text.to_string()),
                    None => (fault, why),
                };
                return (
                    ScriptOutcome::Verdict { verdict: RuleVerdict::CannotDecide { why, fault }, effects: Vec::new() },
                    bound.is_none(),
                );
            }
        };

        let (mut verdict, mut effects) = world.ask(rt, judge, &rule.descriptor, facts);
        if !matches!(verdict, RuleVerdict::CannotDecide { .. }) && rt.past() {
            verdict = RuleVerdict::CannotDecide {
                why: "stopped: past its wall budget".to_string(),
                fault: Fault::Wall,
            };
            effects.clear();
        }
        let spent = rt.bound().is_some() || rt.past();
        rt.disarm();
        let pending = unsafe { q::JS_IsJobPending(rt.rt) };
        (ScriptOutcome::Verdict { verdict, effects }, !spent && !pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::Decode as _;

    struct EmptyFacts;
    impl FactHost for EmptyFacts {
        fn read(&mut self, name: &str, _args: &Json) -> Result<Json, String> {
            Err(format!("unexpected fact {name}"))
        }
    }

    fn settled_sum_live_runtimes(engine_filter: Option<u64>) -> (usize, u64, u64, u64) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let (r, m, h, b, skipped) = sum_live_runtimes(engine_filter);
            if !skipped {
                return (r, m, h, b);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "sum_live_runtimes stayed skipped past deadline"
            );
            std::thread::yield_now();
        }
    }

    fn settled_engine_heap_census(engine: &QuickJsEngine) -> QuickJsHeapCensus {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let c = engine.heap_census();
            if !c.skipped {
                return c;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "engine.heap_census stayed skipped past deadline: {c:?}"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn runtime_slot_tracks_js_compute_memory_usage_and_releases_on_drop() {
        let rt = Runtime::new_for(&QuickJsLimits::default(), 9_999_001).unwrap();
        let usage = rt.memory_usage();
        let slot_size = rt.heap.slot.malloc_size.load(Ordering::Relaxed);
        let slot_count = rt.heap.slot.malloc_count.load(Ordering::Relaxed);
        // QuickJS-ng's internal arena allocates chunks through JSMallocFunctions and sub-allocates
        // objects inside them, so our allocator-hook slot captures every OS byte (>= JS_ComputeMemoryUsage).
        assert!(usage.malloc_size > 0 && slot_size >= usage.malloc_size, "slot={slot_size} usage={usage:?}");
        assert!(usage.malloc_count > 0 && slot_count > 0, "slot_count={slot_count} usage={usage:?}");
        let (r_alive, m_alive, h_alive, b_alive) = settled_sum_live_runtimes(Some(9_999_001));
        assert!(r_alive == 1 && m_alive == slot_size && h_alive == slot_count * ALLOC_HEADER as u64 && b_alive == QuickJsLimits::default().memory_bytes as u64);
        drop(rt);
        let (r_after, m_after, _, _) = settled_sum_live_runtimes(Some(9_999_001));
        assert_eq!((r_after, m_after), (0, 0), "dropping Runtime must release its Weak<RuntimeSlot>");
    }

    #[test]
    fn sum_live_runtimes_reports_skipped_when_lock_is_held() {
        let slot = Arc::new(RuntimeSlot {
            engine_id: AtomicU64::new(9_999_099),
            limit_bytes: 16 << 20,
            malloc_size: AtomicU64::new(4096),
            malloc_count: AtomicU64::new(4),
        });
        let local = Mutex::new(vec![Arc::downgrade(&slot)]);
        let (r, m, _, b, skipped) = sum_live_runtimes_of(&local, Some(9_999_099));
        assert_eq!((r, m, b, skipped), (1, 4096, 16 << 20, false));

        let _guard = local.lock().unwrap();
        let locked = sum_live_runtimes_of(&local, Some(9_999_099));
        assert_eq!(locked, (0, 0, 0, 0, true));
    }

    #[test]
    #[allow(unsafe_code, reason = "allocates on a runtime's heap through the C API and never frees it, as a leak does")]
    fn a_block_quickjs_never_frees_is_freed_and_counted_when_its_runtime_drops() {
        let (bytes0, blocks0) = leaked_totals();
        let rt = Runtime::new_for(&QuickJsLimits::default(), 9_999_002).unwrap();
        let lost = unsafe { q::js_malloc_rt(rt.rt, 1 << 20) };
        assert!(!lost.is_null());
        let live = rt.heap.used.get();
        assert!(live >= 1 << 20, "{live}");
        drop(rt);
        let (bytes1, blocks1) = leaked_totals();
        assert!(bytes1 - bytes0 >= 1 << 20 && blocks1 > blocks0, "leaked {bytes0}/{blocks0} -> {bytes1}/{blocks1}");
        assert!(runtime_heap_census().leaked_bytes >= 1 << 20);
    }

    #[test]
    fn fact_answer_bytes_sums_the_serialized_answers_one_run_hands_its_script() {
        // Each answer is Json::String of 100 chars: `"xxx…"` serializes to 102 bytes, two facts = 204.
        struct Big;
        impl FactHost for Big {
            fn read(&mut self, name: &str, _args: &Json) -> Result<Json, String> {
                assert!(name == "probe.a" || name == "probe.b", "{name}");
                Ok(Json::String("x".repeat(100)))
            }
        }
        let src = r#"
export const descriptor = {
  id: "answer-bytes",
  events: ["PreToolUse"],
  phase: "judge",
  cost: "cheap",
  facts: ["probe.a", "probe.b"],
  effects: [],
};
export function judge(_scalars: any, host: any) {
  host.fact("probe.a");
  host.fact("probe.b");
  return { kind: "note", text: "ok" };
}
"#;
        let engine = QuickJsEngine::with_defaults();
        let compiled = engine.compile("answer_bytes.ts", src).unwrap();
        let call_a = Call::decode(crate::Event::PreToolUse, br#"{"tool_name":"Bash","tool_input":{"command":"a"}}"#).unwrap();
        let call_b = Call::decode(crate::Event::PreToolUse, br#"{"tool_name":"Bash","tool_input":{"command":"b"}}"#).unwrap();
        engine.run(&compiled, &call_a, &mut Big);
        assert_eq!(engine.fact_answer_bytes(), Some(204), "both answers' JSON bytes, this run only");
        // A second call re-reads (its memo is the call's own): the count resets per run, never cumulative.
        engine.run(&compiled, &call_b, &mut Big);
        assert_eq!(engine.fact_answer_bytes(), Some(204), "reset per run, not summed across runs");
    }

    #[test]
    fn fact_weight_is_what_quickjs_holds_before_the_parse() {
        assert_eq!(fact_weight("\"abc\""), 5);
        // Latin-1: a byte a character, and the UTF-8 copy one more for each past U+007F.
        assert_eq!(fact_weight("\"\u{e9}\""), 3 * 2 + 1);
        // UTF-16: two bytes a unit, and the copy three a unit.
        assert_eq!(fact_weight("\"\u{2014}\""), 3 * 5);
        assert_eq!(QuickJsLimits::default().fact_weight_cap(), 8 << 20);
    }

    #[test]
    fn engine_heap_census_tracks_live_growth_and_thread_drop() {
        let engine = Arc::new(QuickJsEngine::with_defaults());
        let compiled = engine
            .compile(
                "grow.ts",
                r#"
export const descriptor = {
  id: "grow-rule",
  events: ["PreToolUse"],
  phase: "judge",
  cost: "cheap",
  facts: [],
  effects: [],
};
const bag: string[] = [];
export function judge() {
  bag.push("a".repeat(262144));
  return { kind: "abstain" };
}
"#,
            )
            .unwrap();
        let before = settled_engine_heap_census(&engine);
        assert_eq!(before.modules, 1);
        assert!(before.module_bytes > 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let (tx_done, rx_done) = std::sync::mpsc::channel();
        let eng = Arc::clone(&engine);
        let handle = std::thread::spawn(move || {
            let call = Call::decode(crate::Event::PreToolUse, b"{}").unwrap();
            let mut facts = EmptyFacts;
            let _ = eng.run(&compiled, &call, &mut facts);
            tx.send(()).unwrap();
            rx_done.recv().unwrap();
        });
        rx.recv().unwrap();
        let live = settled_engine_heap_census(&engine);
        assert_eq!(live.runtimes, 1, "{live:?}");
        assert!(live.malloc_size >= 262_144, "expected >= 256 KiB live JS heap: {live:?}");
        assert!(live.total_bytes >= live.malloc_size, "{live:?}");
        tx_done.send(()).unwrap();
        handle.join().unwrap();
        let after = settled_engine_heap_census(&engine);
        assert_eq!((after.runtimes, after.malloc_size), (0, 0), "worker thread exit must drop WARM runtime: {after:?}");
    }

    #[test]
    fn warm_runtime_reuses_compatible_engines_with_isolation_and_accurate_census() {
        struct ConstFact(i64);
        impl FactHost for ConstFact {
            fn read(&mut self, name: &str, _args: &Json) -> Result<Json, String> {
                assert_eq!(name, "probe.n");
                Ok(Json::from(self.0))
            }
        }

        let src = r#"
export const descriptor = {
  id: "warm-iso",
  events: ["PreToolUse"],
  phase: "judge",
  cost: "cheap",
  facts: ["probe.n"],
  effects: [],
};
export function judge(_scalars: any, host: any) {
  if ((globalThis as any).leaked !== undefined) {
    return { kind: "refuse", reason: "leaked global" };
  }
  (globalThis as any).leaked = 1;
  return { kind: "note", text: String(host.fact("probe.n")) };
}
"#;
        std::thread::spawn(move || {
            let e1 = QuickJsEngine::with_defaults();
            let c1 = e1.compile("warm_iso.ts", src).unwrap();

            let e2 = QuickJsEngine::new(QuickJsConfig {
                limits: QuickJsLimits {
                    wall_us: 60_000_000,
                    fact_weight_bytes: 64,
                    ..QuickJsLimits::default()
                },
                ..QuickJsConfig::default()
            });
            let c2 = e2.compile("warm_iso.ts", src).unwrap();

            let e3 = QuickJsEngine::new(QuickJsConfig {
                limits: QuickJsLimits {
                    memory_bytes: 8 << 20,
                    ..QuickJsLimits::default()
                },
                ..QuickJsConfig::default()
            });
            let c3 = e3.compile("warm_iso.ts", src).unwrap();

            // Reuse the EXACT same Call (same Call::seq) across e1 and e2 to prove engine switch resets
            // globalThis and memoized facts even when seq matches.
            let call = Call::decode(crate::Event::PreToolUse, b"{}").unwrap();
            let out1 = e1.run(&c1, &call, &mut ConstFact(10));
            assert_eq!(
                out1,
                ScriptOutcome::Verdict {
                    verdict: RuleVerdict::Note { text: "10".into() },
                    effects: Vec::new(),
                }
            );
            assert_eq!((e1.counts().runtimes, e1.counts().worlds, e1.counts().modules), (1, 1, 1));
            assert_eq!(settled_engine_heap_census(&e1).runtimes, 1);

            let out2 = e2.run(&c2, &call, &mut ConstFact(20));
            assert_eq!(
                out2,
                ScriptOutcome::Verdict {
                    verdict: RuleVerdict::Note { text: "20".into() },
                    effects: Vec::new(),
                }
            );
            // e2 adopted e1's compatible Runtime + World without rebuilding either.
            assert_eq!((e2.counts().runtimes, e2.counts().worlds, e2.counts().modules), (0, 0, 1));
            assert_eq!(settled_engine_heap_census(&e1).runtimes, 0);
            assert_eq!(settled_engine_heap_census(&e2).runtimes, 1);

            // Incompatible WarmKey (different memory_bytes) tears down and builds a fresh runtime + world.
            let out3 = e3.run(&c3, &call, &mut ConstFact(30));
            assert_eq!(
                out3,
                ScriptOutcome::Verdict {
                    verdict: RuleVerdict::Note { text: "30".into() },
                    effects: Vec::new(),
                }
            );
            assert_eq!((e3.counts().runtimes, e3.counts().worlds, e3.counts().modules), (1, 1, 1));
            assert_eq!(settled_engine_heap_census(&e2).runtimes, 0);
            assert_eq!(settled_engine_heap_census(&e3).runtimes, 1);
        })
        .join()
        .unwrap();
    }
}
