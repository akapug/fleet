//! What a cache measures itself by ([`HeapSize`]), the sweep that lets an idle one go ([`every_pass`]), and the process's
//! own memory as the kernel and the allocator count it ([`ProcessMemory`], [`Malloc`]). Which call site holds what is
//! read from the allocator's own profile (`crate::heapsites`), never reported by the structures.
//!
//! Bytes are an estimate of the heap a structure owns, never its stack size: a collection's capacity times its element
//! size, plus what each element owns, within tens of percent of the allocator's count. A structure shared through `Arc`
//! is counted by each holder that measures it. A collection past [`SAMPLE`] entries is measured from that many entries
//! spread evenly across it, scaled to its length.

use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

/// Entries a collection walks one by one. Past it, this many entries spread evenly across the collection stand for all of
/// it (their mean heap times its length).
pub const SAMPLE: usize = 64;

/// The heap of `len` items, each measured by `each`: every item when `len` is at most [`SAMPLE`], else `SAMPLE` of
/// them at an even stride, scaled to `len`. Stepping past an item costs an iterator step, never a walk of it.
fn items_heap<I: Iterator>(len: usize, items: I, each: impl Fn(I::Item) -> usize) -> usize {
    if len <= SAMPLE {
        return items.map(each).fold(0usize, usize::saturating_add);
    }
    let (n, sum) = items
        .step_by(len / SAMPLE)
        .take(SAMPLE)
        .fold((0usize, 0usize), |(n, sum), item| (n + 1, sum.saturating_add(each(item))));
    scale(sum, n, len)
}

/// As [`items_heap`] for a slice, indexing its samples directly.
fn slice_heap<T: HeapSize>(items: &[T]) -> usize {
    let len = items.len();
    if len <= SAMPLE {
        return items.iter().map(HeapSize::heap_bytes).fold(0usize, usize::saturating_add);
    }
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
    bool,
    u8,
    u16,
    u32,
    u64,
    usize,
    i64,
    f32,
    f64,
    std::time::Instant,
    std::time::SystemTime,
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

impl<T: HeapSize> HeapSize for Option<T> {
    fn heap_bytes(&self) -> usize {
        self.as_ref().map_or(0, HeapSize::heap_bytes)
    }
}

impl<T: HeapSize + ?Sized> HeapSize for Box<T> {
    fn heap_bytes(&self) -> usize {
        std::mem::size_of_val(&**self).saturating_add((**self).heap_bytes())
    }
}

impl<T: HeapSize> HeapSize for [T] {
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

/// The entries of a JSON object: one `Vec` up to 64 of them, a tree past that (rust/patched/serde_json/src/flat_map.rs).
fn object_entries_bytes(len: usize) -> usize {
    let slot = size_of::<(String, Value)>();
    if len <= 64 { len * slot } else { tree_bytes(len, slot) }
}

impl<K: HeapSize, V: HeapSize> HeapSize for BTreeMap<K, V> {
    fn heap_bytes(&self) -> usize {
        tree_bytes(self.len(), size_of::<(K, V)>())
            .saturating_add(items_heap(self.len(), self.iter(), |(k, v)| k.heap_bytes().saturating_add(v.heap_bytes())))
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
        object_entries_bytes(self.len())
            .saturating_add(items_heap(self.len(), self.iter(), |(k, v)| k.capacity().saturating_add(v.heap_bytes())))
    }
}

/// A parsed JSON object's heap for retention accounting, walking every key and value, including nested collections.
/// It uses the same node-size model as [`HeapSize`] but never scales from a sample.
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
        object_entries_bytes(map.len()).saturating_add(
            map.iter().map(|(k, v)| k.capacity().saturating_add(value_bytes(v))).fold(0usize, usize::saturating_add),
        )
    }
    object_bytes(map) as u64
}

/// A hash map's slots and keys, its values counted by their size alone (a floor for a value type not walked).
pub fn shallow_hash<K: HeapSize, V, S>(map: &HashMap<K, V, S>) -> usize {
    table_bytes(map.capacity(), size_of::<(K, V)>()) + items_heap(map.len(), map.keys(), HeapSize::heap_bytes)
}

/// The heap `value` owns, as a `u64`.
pub fn bytes_of<T: HeapSize + ?Sized>(value: &T) -> u64 {
    value.heap_bytes() as u64
}

type Sweep = Arc<dyn Fn() -> Option<()> + Send + Sync>;

static SWEEPS: Mutex<Vec<Sweep>> = Mutex::new(Vec::new());

/// Run `sweep` on every census pass: a cache that drops what nobody asked for lately, also when nobody asks it anything
/// at all. Hold the cache through a `Weak`; None, once it is gone, ends the sweeping.
pub fn every_pass(sweep: impl Fn() -> Option<()> + Send + Sync + 'static) {
    locked(&SWEEPS).push(Arc::new(sweep));
}

/// [`every_pass`] for a process-wide cache: `sweep` runs when no other thread holds it.
pub fn sweep_static<T: Send>(cache: fn() -> &'static Mutex<T>, sweep: fn(&mut T)) {
    every_pass(move || {
        if let Some(mut held) = free(cache()) {
            sweep(&mut held);
        }
        Some(())
    });
}

/// [`every_pass`] for a cache its owner may drop.
pub fn sweep_shared<T: Send + 'static>(cache: &Arc<Mutex<T>>, sweep: fn(&mut T)) {
    let cache = Arc::downgrade(cache);
    every_pass(move || {
        if let Some(mut held) = free(&*cache.upgrade()?) {
            sweep(&mut held);
        }
        Some(())
    });
}

/// `m` when no other thread holds it: a pass never waits for a request.
pub fn free<T: ?Sized>(m: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match m.try_lock() {
        Ok(held) => Some(held),
        Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// One pass over every cache that asked for one. The sweeps run with the list unlocked, so one may make a cache that
/// asks for its own.
pub fn sweep() {
    let sweeps = locked(&SWEEPS).clone();
    let gone: Vec<Sweep> = sweeps.into_iter().filter(|s| s().is_none()).collect();
    if !gone.is_empty() {
        locked(&SWEEPS).retain(|s| !gone.iter().any(|g| Arc::ptr_eq(g, s)));
    }
}

/// Lock `m`, waiting, a poisoned lock read as it stands: only for a lock no request or run takes (the list of sweeps). A
/// structure's lock goes through [`free`], which never waits.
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
    /// jemalloc only: the part of `in_use` that is freed pieces the threads keep for themselves (glibc does not say).
    pub thread_caches: u64,
}

/// A heap in three parts that add up to what the allocator holds resident (jemalloc `resident + muzzy`; glibc its
/// arenas and mappings, trimmed pages included): `named_bytes` what the profile's call sites hold, `unnamed_bytes` in use
/// with no site, `kept_bytes` resident and not in use (the allocator's own gap). The profile is a sample: when its sites
/// name more than is in use, `unnamed_bytes` is 0 and the three add up to more than `resident_bytes`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Parts {
    pub named_bytes: u64,
    pub unnamed_bytes: u64,
    pub kept_bytes: u64,
    pub in_use_bytes: u64,
    pub resident_bytes: u64,
}

impl Parts {
    pub fn of(named_bytes: u64, malloc: &Malloc) -> Parts {
        let in_use_bytes = malloc.in_use.saturating_add(malloc.mmap);
        let resident_bytes = malloc.arena.saturating_add(malloc.mmap);
        Parts {
            named_bytes,
            unnamed_bytes: in_use_bytes.saturating_sub(named_bytes),
            kept_bytes: resident_bytes.saturating_sub(in_use_bytes),
            in_use_bytes,
            resident_bytes,
        }
    }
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
            thread_caches: j.thread_caches as u64,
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
        thread_caches: 0,
    })
}

#[cfg(not(target_env = "gnu"))]
pub fn mallinfo() -> Option<Malloc> {
    None
}
