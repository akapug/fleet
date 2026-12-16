//! The heap census's shared parts: what one long-lived structure says it holds ([`Reading`]), how a structure measures
//! the heap it owns ([`HeapSize`]), and the process's own memory as the kernel and glibc count it ([`ProcessMemory`],
//! [`Malloc`]). Every duty crate reports its long-lived state through these (its `Duty::census`, and its crate's
//! `heap_census()` for the statics no duty owns), and the front writes them together as one census line, so a heap that
//! grows names the structure that grew (12-07: the gen5 front held 3.3 GB of RssAnon with no line saying where).
//!
//! Bytes are an estimate of the heap a structure owns, never its stack size: a collection's capacity times its element
//! size, plus what each element owns. A B-tree's nodes, a hash table's control bytes and an `Arc`'s counts are
//! approximated, so a reading is within tens of percent of the allocator's count, enough to name the owner of a jump.
//! A structure shared through `Arc` is counted by each holder that measures it: a reading says what that holder keeps
//! alive, not what it alone allocated. Holders one reading reports together count a shared allocation once: the task
//! union's rows, one `Arc<Row>` each across its member folds, published union and merged view, are counted by the
//! members, the others adding only what no member holds ([`sampled`] walks them against the members).
//!
//! A census pass costs what it reads, never what the structures hold (12-07: the first gen5 census walked every row of a
//! 413 MB task union under the lock every task verb takes, and waited behind bones bodies in 10-21 s runs, so a pass took
//! 1.3-21.6 s). Two rules keep it so:
//! - a collection past [`SAMPLE`] entries is measured from that many entries spread evenly across it, scaled to its
//!   length, and the reading says `estimate`; at or below it every entry is walked and the reading is exact;
//! - a census takes a structure's lock only through [`peek`], which never waits: a lock another thread holds reads
//!   `skipped: busy`, and once the pass is past its budget ([`set_pass_deadline`]) every structure not yet read reads
//!   `skipped: over budget`. A skipped structure is named, never walked.

use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::mem::size_of;
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, TryLockError};
use std::time::Instant;

/// Entries a collection walks one by one. Past it, this many entries spread evenly across the collection stand for all of
/// it (their mean heap times its length), and the reading built from it says `estimate`.
pub const SAMPLE: usize = 64;

thread_local! {
    /// Set when a walk on this thread sampled a collection; taken by the next [`Reading::bytes`].
    static SAMPLED: Cell<bool> = const { Cell::new(false) };
    /// The instant past which this thread's census pass takes no more locks ([`peek`]); None outside a pass.
    static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Whether a walk on this thread sampled a collection since the last call, clearing it.
pub fn take_sampled() -> bool {
    SAMPLED.with(|s| s.replace(false))
}

/// The heap of `len` items, each measured by `each`: every item when `len` is at most [`SAMPLE`], else `SAMPLE` of
/// them at an even stride, scaled to `len`. Stepping past an item costs an iterator step, never a walk of it.
fn items_heap<I: Iterator>(len: usize, items: I, each: impl Fn(I::Item) -> usize) -> usize {
    if len <= SAMPLE {
        return items.map(each).fold(0usize, usize::saturating_add);
    }
    SAMPLED.with(|s| s.set(true));
    let (n, sum) = items
        .step_by(len / SAMPLE)
        .take(SAMPLE)
        .fold((0usize, 0usize), |(n, sum), item| (n + 1, sum.saturating_add(each(item))));
    scale(sum, n, len)
}

/// The heap of `len` items, each measured by `each`, walked or sampled as a collection's entries are ([`SAMPLE`]): for a
/// holder whose entries are measured against another holder (an `Arc` shared with the fold that owns it reads 0 here).
pub fn sampled<I: Iterator>(len: usize, items: I, each: impl Fn(I::Item) -> usize) -> usize {
    items_heap(len, items, each)
}

/// As [`items_heap`] for a slice, indexing its samples directly.
fn slice_heap<T: HeapSize>(items: &[T]) -> usize {
    let len = items.len();
    if len <= SAMPLE {
        return items.iter().map(HeapSize::heap_bytes).fold(0usize, usize::saturating_add);
    }
    SAMPLED.with(|s| s.set(true));
    let sum = (0..SAMPLE)
        .map(|i| items[(i as u128 * len as u128 / SAMPLE as u128) as usize].heap_bytes())
        .fold(0usize, usize::saturating_add);
    scale(sum, SAMPLE, len)
}

fn scale(sum: usize, n: usize, len: usize) -> usize {
    if n == 0 {
        return 0;
    }
    usize::try_from(sum as u128 * len as u128 / n as u128).unwrap_or(usize::MAX)
}

/// Bound this thread's census pass: past `deadline`, [`peek`] takes no lock and answers [`Skip::OverBudget`]. None
/// ends the pass (outside one, `peek` still never waits).
pub fn set_pass_deadline(deadline: Option<Instant>) {
    DEADLINE.with(|d| d.set(deadline));
}

/// Whether this thread's census pass is past its budget.
pub fn over_budget() -> bool {
    DEADLINE.with(|d| d.get()).is_some_and(|at| Instant::now() >= at)
}

/// Why a census did not read a structure this pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skip {
    /// Another thread held its lock: a census never waits on a lock a request or a run holds.
    Busy,
    /// The pass had spent its budget (`fleetd.heap_census_budget_ms`) before it reached the structure.
    OverBudget,
}

impl Skip {
    pub fn said(self) -> &'static str {
        match self {
            Skip::Busy => "skipped: busy",
            Skip::OverBudget => "skipped: over budget",
        }
    }
}

/// Take `m` for a census reading without waiting: Busy when another thread holds it, OverBudget once the pass is past
/// its deadline. A poisoned lock is read as it stands (a census never refuses for a panicked writer).
pub fn peek<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>, Skip> {
    if over_budget() {
        return Err(Skip::OverBudget);
    }
    match m.try_lock() {
        Ok(held) => Ok(held),
        Err(TryLockError::Poisoned(p)) => Ok(p.into_inner()),
        Err(TryLockError::WouldBlock) => Err(Skip::Busy),
    }
}

/// The heap a value owns beyond its own `size_of`.
pub trait HeapSize {
    fn heap_bytes(&self) -> usize;
}

/// Implement [`HeapSize`] for a struct as the sum of the named fields' heap: a field not named owns no heap (a number,
/// a flag, an `Instant`). `heap_size!(Hold; rooms, order)`; a tuple struct names its indexes (`heap_size!(Pair; 0, 1)`).
#[macro_export]
macro_rules! heap_size {
    ($t:ty; $($field:tt),* $(,)?) => {
        impl $crate::heap::HeapSize for $t {
            fn heap_bytes(&self) -> usize {
                0usize $(.saturating_add($crate::heap::HeapSize::heap_bytes(&self.$field)))*
            }
        }
    };
}

/// Implement [`HeapSize`] as zero for types whose heap is not ours to walk or is fixed and small (a handle, a lock, a
/// compiled pattern): `heap_opaque!(Regex, File)`.
#[macro_export]
macro_rules! heap_opaque {
    ($($t:ty),* $(,)?) => {
        $(impl $crate::heap::HeapSize for $t {
            fn heap_bytes(&self) -> usize {
                0
            }
        })*
    };
}

heap_opaque!(
    (),
    bool,
    char,
    u8,
    u16,
    u32,
    u64,
    u128,
    usize,
    i8,
    i16,
    i32,
    i64,
    i128,
    isize,
    f32,
    f64,
    std::time::Instant,
    std::time::SystemTime,
    std::time::Duration,
    std::sync::atomic::AtomicBool,
    std::sync::atomic::AtomicU64,
    std::sync::atomic::AtomicUsize,
    std::sync::atomic::AtomicI64,
    std::sync::Condvar,
    std::fs::File,
);

impl HeapSize for String {
    fn heap_bytes(&self) -> usize {
        self.capacity()
    }
}

impl HeapSize for str {
    fn heap_bytes(&self) -> usize {
        0
    }
}

impl HeapSize for &str {
    fn heap_bytes(&self) -> usize {
        0
    }
}

impl HeapSize for Box<str> {
    fn heap_bytes(&self) -> usize {
        self.len()
    }
}

impl HeapSize for PathBuf {
    fn heap_bytes(&self) -> usize {
        self.capacity()
    }
}

impl HeapSize for Path {
    fn heap_bytes(&self) -> usize {
        0
    }
}

impl HeapSize for std::ffi::OsString {
    fn heap_bytes(&self) -> usize {
        self.capacity()
    }
}

impl<T: HeapSize> HeapSize for Option<T> {
    fn heap_bytes(&self) -> usize {
        self.as_ref().map_or(0, HeapSize::heap_bytes)
    }
}

impl<T: HeapSize, E: HeapSize> HeapSize for Result<T, E> {
    fn heap_bytes(&self) -> usize {
        match self {
            Ok(v) => v.heap_bytes(),
            Err(e) => e.heap_bytes(),
        }
    }
}

impl<T: HeapSize> HeapSize for Box<T> {
    fn heap_bytes(&self) -> usize {
        size_of::<T>().saturating_add((**self).heap_bytes())
    }
}

impl<T: HeapSize> HeapSize for [T] {
    fn heap_bytes(&self) -> usize {
        slice_heap(self)
    }
}

impl<T: HeapSize, const N: usize> HeapSize for [T; N] {
    fn heap_bytes(&self) -> usize {
        slice_heap(self)
    }
}

impl<T: HeapSize> HeapSize for Vec<T> {
    fn heap_bytes(&self) -> usize {
        self.capacity().saturating_mul(size_of::<T>()).saturating_add(slice_heap(self))
    }
}

impl<T: HeapSize> HeapSize for VecDeque<T> {
    fn heap_bytes(&self) -> usize {
        let len = self.len();
        let items = if len <= SAMPLE {
            self.iter().map(HeapSize::heap_bytes).fold(0usize, usize::saturating_add)
        } else {
            SAMPLED.with(|s| s.set(true));
            let sum = (0..SAMPLE)
                .filter_map(|i| self.get((i as u128 * len as u128 / SAMPLE as u128) as usize))
                .map(HeapSize::heap_bytes)
                .fold(0usize, usize::saturating_add);
            scale(sum, SAMPLE, len)
        };
        self.capacity().saturating_mul(size_of::<T>()).saturating_add(items)
    }
}

/// A hash table's slots: its capacity rounded up past the load factor (7/8), each a key, a value and a control byte.
fn table_bytes(capacity: usize, slot: usize) -> usize {
    if capacity == 0 {
        return 0;
    }
    let scaled = usize::try_from((capacity as u128).saturating_mul(8) / 7).unwrap_or(usize::MAX);
    let buckets = scaled.checked_next_power_of_two().unwrap_or(usize::MAX);
    buckets.saturating_mul(slot.saturating_add(1))
}

impl<K: HeapSize, V: HeapSize, S> HeapSize for HashMap<K, V, S> {
    fn heap_bytes(&self) -> usize {
        table_bytes(self.capacity(), size_of::<(K, V)>())
            .saturating_add(items_heap(self.len(), self.iter(), |(k, v)| k.heap_bytes().saturating_add(v.heap_bytes())))
    }
}

impl<T: HeapSize, S> HeapSize for HashSet<T, S> {
    fn heap_bytes(&self) -> usize {
        table_bytes(self.capacity(), size_of::<T>())
            .saturating_add(items_heap(self.len(), self.iter(), HeapSize::heap_bytes))
    }
}

/// A B-tree's nodes for `len` entries of `slot` bytes: 11 slots a node, about two thirds full, plus each node's links.
fn tree_bytes(len: usize, slot: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let nodes = len.div_ceil(7);
    let per_node = slot
        .saturating_mul(11)
        .saturating_add(12 * size_of::<usize>() + 16);
    nodes.saturating_mul(per_node)
}

impl<K: HeapSize, V: HeapSize> HeapSize for BTreeMap<K, V> {
    fn heap_bytes(&self) -> usize {
        tree_bytes(self.len(), size_of::<(K, V)>())
            .saturating_add(items_heap(self.len(), self.iter(), |(k, v)| k.heap_bytes().saturating_add(v.heap_bytes())))
    }
}

impl<T: HeapSize> HeapSize for BTreeSet<T> {
    fn heap_bytes(&self) -> usize {
        tree_bytes(self.len(), size_of::<T>())
            .saturating_add(items_heap(self.len(), self.iter(), HeapSize::heap_bytes))
    }
}

/// What an `Arc` keeps alive: its allocation (two counts and the value) and the value's heap.
impl<T: HeapSize + ?Sized> HeapSize for Arc<T> {
    fn heap_bytes(&self) -> usize {
        (2 * size_of::<usize>())
            .saturating_add(std::mem::size_of_val::<T>(self))
            .saturating_add((**self).heap_bytes())
    }
}

/// A lock inside a structure being measured is read only when free ([`peek`]): a walk never waits on a lock another
/// thread holds (its holder may be waiting on one the walk holds), so a busy inner lock reads 0 for that walk.
impl<T: HeapSize> HeapSize for Mutex<T> {
    fn heap_bytes(&self) -> usize {
        peek(self).map_or(0, |held| held.heap_bytes())
    }
}

impl<T: HeapSize> HeapSize for RwLock<T> {
    fn heap_bytes(&self) -> usize {
        if over_budget() {
            return 0;
        }
        match self.try_read() {
            Ok(held) => held.heap_bytes(),
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner().heap_bytes(),
            Err(std::sync::TryLockError::WouldBlock) => 0,
        }
    }
}

/// A weak handle keeps nothing alive: the strong holders count the value.
impl<T: ?Sized> HeapSize for std::sync::Weak<T> {
    fn heap_bytes(&self) -> usize {
        0
    }
}

impl<T: HeapSize> HeapSize for std::sync::OnceLock<T> {
    fn heap_bytes(&self) -> usize {
        self.get().map_or(0, HeapSize::heap_bytes)
    }
}

impl<A: HeapSize, B: HeapSize> HeapSize for (A, B) {
    fn heap_bytes(&self) -> usize {
        self.0.heap_bytes().saturating_add(self.1.heap_bytes())
    }
}

impl<A: HeapSize, B: HeapSize, C: HeapSize> HeapSize for (A, B, C) {
    fn heap_bytes(&self) -> usize {
        self.0
            .heap_bytes()
            .saturating_add(self.1.heap_bytes())
            .saturating_add(self.2.heap_bytes())
    }
}

impl<A: HeapSize, B: HeapSize, C: HeapSize, D: HeapSize> HeapSize for (A, B, C, D) {
    fn heap_bytes(&self) -> usize {
        self.0
            .heap_bytes()
            .saturating_add(self.1.heap_bytes())
            .saturating_add(self.2.heap_bytes())
            .saturating_add(self.3.heap_bytes())
    }
}

impl<A: HeapSize, B: HeapSize, C: HeapSize, D: HeapSize, E: HeapSize> HeapSize for (A, B, C, D, E) {
    fn heap_bytes(&self) -> usize {
        self.0
            .heap_bytes()
            .saturating_add(self.1.heap_bytes())
            .saturating_add(self.2.heap_bytes())
            .saturating_add(self.3.heap_bytes())
            .saturating_add(self.4.heap_bytes())
    }
}

impl HeapSize for Value {
    fn heap_bytes(&self) -> usize {
        match self {
            Value::Null | Value::Bool(_) | Value::Number(_) => 0,
            Value::String(s) => s.capacity(),
            Value::Array(items) => items.heap_bytes(),
            Value::Object(map) => map.heap_bytes(),
        }
    }
}

impl HeapSize for serde_json::Map<String, Value> {
    fn heap_bytes(&self) -> usize {
        tree_bytes(self.len(), size_of::<(String, Value)>())
            .saturating_add(items_heap(self.len(), self.iter(), |(k, v)| k.capacity().saturating_add(v.heap_bytes())))
    }
}

/// A parsed JSON object's heap for retention accounting, walking every key and value, including nested collections.
/// It uses the same node-size model as the census but never scales from a sample or changes the sampling flag.
pub fn json_object_bytes_unsampled(map: &serde_json::Map<String, Value>) -> u64 {
    fn value_bytes(value: &Value) -> usize {
        match value {
            Value::Null | Value::Bool(_) | Value::Number(_) => 0,
            Value::String(s) => s.capacity(),
            Value::Array(items) => items.capacity().saturating_mul(size_of::<Value>()).saturating_add(items.iter().map(value_bytes).fold(0usize, usize::saturating_add)),
            Value::Object(map) => object_bytes(map),
        }
    }
    fn object_bytes(map: &serde_json::Map<String, Value>) -> usize {
        tree_bytes(map.len(), size_of::<(String, Value)>()).saturating_add(
            map.iter().map(|(k, v)| k.capacity().saturating_add(value_bytes(v))).fold(0usize, usize::saturating_add),
        )
    }
    object_bytes(map) as u64
}

/// A B-tree map's nodes and keys, its values counted by their size alone (a floor for a value type not walked).
pub fn shallow_tree<K: HeapSize, V>(map: &BTreeMap<K, V>) -> usize {
    tree_bytes(map.len(), size_of::<(K, V)>()) + items_heap(map.len(), map.keys(), HeapSize::heap_bytes)
}

/// A hash map's slots and keys, its values counted by their size alone (a floor for a value type not walked).
pub fn shallow_hash<K: HeapSize, V, S>(map: &HashMap<K, V, S>) -> usize {
    table_bytes(map.capacity(), size_of::<(K, V)>()) + items_heap(map.len(), map.keys(), HeapSize::heap_bytes)
}

/// A vector's buffer, its items counted by their size alone (a floor for an item type not walked).
pub fn shallow_vec<T>(items: &[T]) -> usize {
    std::mem::size_of_val(items)
}

/// The heap `value` owns, as a `u64` for a [`Reading`].
pub fn bytes_of<T: HeapSize + ?Sized>(value: &T) -> u64 {
    value.heap_bytes() as u64
}

/// What a structure's bound is when nothing bounds it: it grows with history, not with change. A census line that says
/// so names a lead for the cure.
pub const UNBOUNDED: &str = "unbounded";

/// One long-lived structure's live reading: who owns it, the source field it lives in (`file.rs:Type::field`), its
/// entries and heap bytes, and the bound that holds it with the setting or constant that bound reads from
/// (`bound_kind`), or [`UNBOUNDED`].
///
/// `estimate`: the bytes were scaled from a sample ([`SAMPLE`]). `skipped`: the census did not read the structure this
/// pass and says why ([`Skip`]); its entries and bytes are then unknown, not zero.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Reading {
    pub owner: String,
    pub source_field: String,
    pub entries: usize,
    pub bound: Option<usize>,
    pub bytes: Option<u64>,
    pub bound_bytes: Option<u64>,
    pub bound_kind: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub estimate: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
}

impl Reading {
    /// A reading of `owner` (`crate.thing`), at `source_field`, bounded as `bound_kind` says; no entries yet.
    pub fn new(owner: &str, source_field: &str, bound_kind: &str) -> Reading {
        Reading { owner: owner.to_owned(), source_field: source_field.to_owned(), bound_kind: bound_kind.to_owned(), ..Reading::default() }
    }

    pub fn entries(mut self, entries: usize) -> Reading {
        self.entries = entries;
        self
    }

    /// The structure's heap bytes; a reading whose bytes a sampled walk made since the last reading's says `estimate`.
    pub fn bytes(mut self, bytes: u64) -> Reading {
        self.bytes = Some(bytes);
        self.estimate |= take_sampled();
        self
    }

    /// Bytes its builder summed over several walks, one of which sampled (`take_sampled` read between them).
    pub fn estimate(mut self) -> Reading {
        self.estimate = true;
        self
    }

    /// Not read this pass, saying why: its entries and bytes are unknown.
    pub fn skipped(mut self, why: Skip) -> Reading {
        self.skipped = Some(why.said().to_owned());
        self
    }

    /// This reading of the structure behind `m`, made by `read` once the census may take it ([`peek`]), or skipped.
    pub fn read<T>(self, m: &Mutex<T>, read: impl FnOnce(Reading, &T) -> Reading) -> Reading {
        match peek(m) {
            Ok(held) => read(self, &held),
            Err(why) => self.skipped(why),
        }
    }

    /// The entries and heap bytes of one collection (or any measured value) with `entries` items.
    pub fn of<T: HeapSize + ?Sized>(self, entries: usize, value: &T) -> Reading {
        self.entries(entries).bytes(bytes_of(value))
    }

    pub fn bound(mut self, bound: usize) -> Reading {
        self.bound = Some(bound);
        self
    }

    pub fn bound_bytes(mut self, bound_bytes: u64) -> Reading {
        self.bound_bytes = Some(bound_bytes);
        self
    }
}

type Registered = Arc<dyn Fn() -> Option<Vec<Reading>> + Send + Sync>;

/// Structures no duty struct and no crate static reaches (a cache an HTTP server builds, a fold a clock closure
/// keeps): each registers a probe holding a `Weak` handle, which answers None once its structure is gone.
static REGISTERED: Mutex<Vec<Registered>> = Mutex::new(Vec::new());

/// Register a probe for a structure only its builder holds. Hold the structure through a `Weak` and answer None once it
/// is gone: the probe is then dropped.
pub fn register(probe: impl Fn() -> Option<Vec<Reading>> + Send + Sync + 'static) {
    locked(&REGISTERED).push(Arc::new(probe));
}

/// Every registered probe's readings; a probe whose structure is gone is dropped. The probes run with the registry
/// unlocked, so a probe may take its structure's lock while its builder registers another.
pub fn registered() -> Vec<Reading> {
    let probes: Vec<Registered> = locked(&REGISTERED).clone();
    let mut out = Vec::new();
    let mut gone: Vec<Registered> = Vec::new();
    for probe in probes {
        match probe() {
            Some(readings) => out.extend(readings),
            None => gone.push(probe),
        }
    }
    if !gone.is_empty() {
        locked(&REGISTERED).retain(|p| !gone.iter().any(|g| Arc::ptr_eq(g, p)));
    }
    out
}

/// Lock `m`, waiting, a poisoned lock read as it stands: only for a lock no request or run takes (the registry below, a
/// census's own memo). A structure's lock goes through [`peek`], which never waits.
pub fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Linux procfs status path for this process (never the systemd cgroup's `memory.peak`, which counts page cache).
pub const PROC_SELF_STATUS: &str = "/proc/self/status";

/// Maximum bytes read from a procfs status file (a real `/proc/self/status` is about 1.5 KiB).
const MAX_PROC_STATUS_BYTES: u64 = 256 << 10;

/// Process-local readings from `/proc/<pid>/status`. A missing or unreadable field is `None` (UNKNOWN), never 0.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ProcessMemory {
    pub vm_hwm_bytes: Option<u64>,
    pub rss_anon_bytes: Option<u64>,
    pub threads: Option<u64>,
}

/// Parse `VmHWM`, `RssAnon` and `Threads` from `/proc/<pid>/status` text.
pub fn parse_proc_status(text: &str) -> ProcessMemory {
    let mut out = ProcessMemory::default();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            out.vm_hwm_bytes = parse_status_bytes(rest);
        } else if let Some(rest) = line.strip_prefix("RssAnon:") {
            out.rss_anon_bytes = parse_status_bytes(rest);
        } else if let Some(rest) = line.strip_prefix("Threads:") {
            out.threads = rest.trim().parse().ok();
        }
    }
    out
}

fn parse_status_bytes(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let num: u64 = parts.next()?.parse().ok()?;
    let unit = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    match unit {
        "kB" => num.checked_mul(1024),
        "B" => Some(num),
        _ => None,
    }
}

/// Read a proc status file without following a final symlink or hanging on a FIFO; unreadable reads all UNKNOWN.
pub fn read_proc_status(path: &Path) -> ProcessMemory {
    match crate::fs::read_no_follow(path, MAX_PROC_STATUS_BYTES, false) {
        Ok((bytes, _)) => std::str::from_utf8(&bytes).map(parse_proc_status).unwrap_or_default(),
        Err(_) => ProcessMemory::default(),
    }
}

/// This process's own `VmHWM`, `RssAnon` and thread count.
pub fn read_process_memory() -> ProcessMemory {
    read_proc_status(Path::new(PROC_SELF_STATUS))
}

/// glibc's own count of its heap (`mallinfo2`, every arena summed): `arena` the bytes its arenas took from the kernel
/// with brk or mmap, `in_use` the bytes handed out and not freed, `free` the bytes free inside the arenas (fragmented
/// or not yet trimmed), `mmap` the bytes of the allocations each mapped on its own, `keepcost` the free bytes at the
/// main arena's top a trim could release. RssAnon well past `in_use + mmap` is memory glibc holds, not data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Malloc {
    pub arena: u64,
    pub in_use: u64,
    pub free: u64,
    pub mmap: u64,
    pub mmap_count: u64,
    pub free_chunks: u64,
    pub keepcost: u64,
}

/// Active allocator's heap count (preloaded jemalloc `mallctl`, else glibc `mallinfo2`), or None when off Linux glibc.
#[cfg(target_env = "gnu")]
pub fn mallinfo() -> Option<Malloc> {
    if let Some(j) = crate::alloc::jemalloc_stats() {
        let arena = j.resident.saturating_add(j.muzzy);
        let free = arena.saturating_sub(j.allocated);
        let keepcost = j.resident.saturating_sub(j.active).saturating_add(j.muzzy);
        return Some(Malloc {
            arena: arena as u64,
            in_use: j.allocated as u64,
            free: free as u64,
            mmap: 0,
            mmap_count: 0,
            free_chunks: 0,
            keepcost: keepcost as u64,
        });
    }
    // SAFETY: mallinfo2 takes no arguments and returns a struct by value; it reads glibc's own arena records under
    // their locks and writes no memory of ours.
    #[allow(unsafe_code)]
    let info = unsafe { libc::mallinfo2() };
    Some(Malloc {
        arena: info.arena as u64,
        in_use: info.uordblks as u64,
        free: info.fordblks as u64,
        mmap: info.hblkhd as u64,
        mmap_count: info.hblks as u64,
        free_chunks: info.ordblks as u64,
        keepcost: info.keepcost as u64,
    })
}

#[cfg(not(target_env = "gnu"))]
pub fn mallinfo() -> Option<Malloc> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_collection_reads_more_bytes_with_more_entries_and_fewer_once_they_go() {
        let mut held: HashMap<String, Vec<u8>> = HashMap::new();
        let empty = bytes_of(&held);
        for n in 0..64 {
            held.insert(format!("room-{n}"), vec![0u8; 4096]);
        }
        let full = bytes_of(&held);
        assert!(full >= empty + 64 * 4096, "{empty} -> {full}");
        held.clear();
        held.shrink_to_fit();
        assert!(bytes_of(&held) < full / 100, "{}", bytes_of(&held));
    }

    /// 12-07 tooth: a structure of 100k entries, each keeping a row of 1,000 members alive (the task union's rows are
    /// that deep), is measured inside the census budget (200 ms by default) from a sample, said as an estimate, within a
    /// fifth of its walked size. Before the sample the walk visited all 100M members: seconds (red on 410b78e73).
    #[test]
    fn a_hundred_thousand_entries_read_inside_the_budget_as_an_estimate() {
        let row: Arc<Value> = Arc::new(Value::Array((0..1000).map(|n| serde_json::json!(format!("{n:032}"))).collect()));
        let big: BTreeMap<String, Arc<Value>> = (0..100_000).map(|n| (format!("task/{n:06}"), Arc::clone(&row))).collect();
        // Every member is 32 bytes, so the row's sample is its exact size; the keys are walked in full here.
        let exact: usize = big.keys().map(String::capacity).sum::<usize>() + big.len() * row.heap_bytes() + tree_bytes(big.len(), size_of::<(String, Arc<Value>)>());
        take_sampled();
        let started = Instant::now();
        let reading = Reading::new("test.big", "heap.rs:tests::big", UNBOUNDED).of(big.len(), &big);
        let spent = started.elapsed();
        assert!(spent.as_millis() < 200, "a census reading of 100k entries took {spent:?}");
        assert!(reading.estimate, "{reading:?}");
        let got = reading.bytes.unwrap() as f64;
        assert!((got - exact as f64).abs() < exact as f64 / 5.0, "estimate {got} against walked {exact}");
        let small: BTreeMap<String, Value> = (0..SAMPLE).map(|n| (format!("task/{n}"), serde_json::json!({"n": n}))).collect();
        assert!(!Reading::new("test.small", "heap.rs:tests::small", UNBOUNDED).of(small.len(), &small).estimate);
    }

    /// 12-07 tooth: a census never waits on a lock another thread holds, and takes none once its pass is past budget.
    #[test]
    fn peek_never_waits_and_a_spent_budget_skips() {
        let held = Arc::new(Mutex::new(vec![1u8; 4096]));
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let held = Arc::clone(&held);
            std::thread::spawn(move || {
                let _g = held.lock().unwrap();
                locked_tx.send(()).unwrap();
                let _ = release_rx.recv();
            })
        };
        locked_rx.recv().unwrap();
        let started = Instant::now();
        let busy = Reading::new("test.held", "heap.rs:tests::held", UNBOUNDED).read(&held, |r, v| r.of(v.len(), v));
        assert!(started.elapsed().as_millis() < 50);
        assert_eq!((busy.skipped.as_deref(), busy.bytes), (Some("skipped: busy"), None));
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        let free = Reading::new("test.held", "heap.rs:tests::held", UNBOUNDED).read(&held, |r, v| r.of(v.len(), v));
        assert_eq!((free.skipped, free.entries), (None, 4096));
        set_pass_deadline(Some(Instant::now()));
        let late = Reading::new("test.held", "heap.rs:tests::held", UNBOUNDED).read(&held, |r, v| r.of(v.len(), v));
        set_pass_deadline(None);
        assert_eq!(late.skipped.as_deref(), Some("skipped: over budget"));
    }

    #[test]
    fn a_json_value_counts_its_strings_and_members() {
        let small = serde_json::json!({"a": 1});
        let big = serde_json::json!({"a": "x".repeat(10_000), "b": [1, 2, 3]});
        assert!(bytes_of(&big) >= 10_000 && bytes_of(&big) > bytes_of(&small));
    }

    #[test]
    fn proc_status_reads_threads_and_unknown_stays_none() {
        let got = parse_proc_status("VmHWM:\t 10 kB\nRssAnon:\t 4 kB\nThreads:\t67\n");
        assert_eq!(got, ProcessMemory { vm_hwm_bytes: Some(10240), rss_anon_bytes: Some(4096), threads: Some(67) });
        assert_eq!(parse_proc_status("Threads:\tmany\n").threads, None);
    }

    #[cfg(target_env = "gnu")]
    #[test]
    fn mallinfo_counts_a_live_allocation() {
        // mallinfo is the whole process's: another test of this binary freeing its own heap between the two reads (the
        // 64 MiB ledger teeth, or 5-29 KiB of concurrent small-test churn as in job_ad55dddf7afccf61f01b5038) can trim
        // the exact delta, so look for the 4 MiB block where glibc put it (its own mapping, or the arenas) with a 1 MiB
        // noise margin and prove it rises while live and falls after drop across retries.
        let mut seen = Vec::new();
        let min_delta = 3u64 << 20;
        for _ in 0..16 {
            let before = mallinfo().unwrap();
            let block: Vec<u8> = std::hint::black_box(vec![1u8; 4 << 20]);
            let during = mallinfo().unwrap();
            drop(std::hint::black_box(block));
            let after = mallinfo().unwrap();
            let rose_and_fell = |pick: fn(Malloc) -> u64| {
                let (b, d, a) = (pick(before), pick(during), pick(after));
                d >= b.saturating_add(min_delta) && d >= a.saturating_add(min_delta)
            };
            if rose_and_fell(|m| m.mmap) || rose_and_fell(|m| m.in_use) {
                return;
            }
            seen.push((before, during, after));
            std::thread::yield_now();
        }
        panic!("no reading counted a live 4 MiB block: {seen:?}");
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[derive(Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord)]
    struct Huge(usize);

    impl HeapSize for Huge {
        fn heap_bytes(&self) -> usize {
            self.0
        }
    }

    #[test]
    fn heap_accounting_saturates_instead_of_overflowing() {
        assert_eq!(table_bytes(usize::MAX / 4, 8), usize::MAX);
        assert_eq!(table_bytes(usize::MAX, 1), usize::MAX);
        assert_eq!(tree_bytes(usize::MAX, 16), usize::MAX);
        let items = vec![Huge(usize::MAX - 4), Huge(100)];
        assert_eq!(bytes_of(&items), usize::MAX as u64);
        assert_eq!(
            bytes_of(&VecDeque::from([Huge(usize::MAX - 4), Huge(100)])),
            usize::MAX as u64
        );
        assert_eq!(bytes_of(&(Huge(usize::MAX), Huge(1))), usize::MAX as u64);
        assert_eq!(bytes_of(&Arc::new(Huge(usize::MAX))), usize::MAX as u64);
        assert_eq!(bytes_of(&Box::new(Huge(usize::MAX))), usize::MAX as u64);
        let mut hm = HashMap::new();
        hm.insert(Huge(usize::MAX), Huge(1));
        assert_eq!(bytes_of(&hm), usize::MAX as u64);
        let mut bm = BTreeMap::new();
        bm.insert(Huge(usize::MAX), Huge(1));
        assert_eq!(bytes_of(&bm), usize::MAX as u64);
    }
}
