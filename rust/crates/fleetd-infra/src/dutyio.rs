//! [`fold`] is the [`fleetd_bones::clock::Ctx::worker_spent`] pattern for threads no bones job
//! owns: the thread's own `rchar` and `wchar` deltas across one unit of work, booked under the name its spawn
//! gave it, so `ops.stats` `duty_io` names each reader by bytes instead of leaving them dark.
//! The fold measures only; it never changes what the work does.
//!
//! [`spent`] books a named part's CPU alone, for a part too frequent or too small for two procfs reads: ops.stats
//! names each part of the front by its CPU too.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

#[derive(Default)]
struct Totals {
    runs: u64,
    rchar: u64,
    wchar: u64,
    cpu_us: u64,
}

static TOTALS: OnceLock<Mutex<BTreeMap<String, Totals>>> = OnceLock::new();

fn totals() -> &'static Mutex<BTreeMap<String, Totals>> {
    TOTALS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Run `f` and add this thread's read and written bytes across it to `name`'s duty totals — the
/// `JobBook::worker` fold for a thread no bones job wraps. Where procfs cannot say the counters
/// (`thread_io_delta` answers `None`), the run still counts and its bytes stay unknown, never 0.
pub fn fold<T>(name: &str, f: impl FnOnce() -> T) -> T {
    let mark = crate::proc::thread_io_mark();
    let from = crate::time::thread_cpu();
    let out = f();
    let io = crate::proc::thread_io_delta(mark);
    book_io(name, io.map(|(r, _)| r), io.map(|(_, w)| w), from);
    out
}

/// Run `f` and add this thread's CPU across it to `name`'s totals: two reads of the thread's clock, no file.
pub fn spent<T>(name: &str, f: impl FnOnce() -> T) -> T {
    let from = crate::time::thread_cpu();
    let out = f();
    book(name, None, from);
    out
}

/// [`spent`] until it is dropped, for a part that is no closure's.
pub struct Part {
    name: &'static str,
    from: Option<std::time::Duration>,
}

impl Part {
    #[must_use]
    pub fn new(name: &'static str) -> Self {
        Self { name, from: crate::time::thread_cpu() }
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        book(self.name, None, self.from);
    }
}

/// Book one run of `name`: the bytes it read, where known, and this thread's CPU since `from`.
pub fn book(name: &str, bytes: Option<u64>, from: Option<std::time::Duration>) {
    book_io(name, bytes, None, from);
}

/// [`book`] with the bytes the run wrote beside the bytes it read; each stays unknown (adds 0) where `None`.
pub fn book_io(name: &str, read: Option<u64>, wrote: Option<u64>, from: Option<std::time::Duration>) {
    let cpu = from.zip(crate::time::thread_cpu()).map_or(0, |(a, b)| b.saturating_sub(a).as_micros() as u64);
    let mut held = totals().lock().unwrap_or_else(|e| e.into_inner());
    if !held.contains_key(name) {
        held.insert(name.to_owned(), Totals::default());
    }
    let Some(row) = held.get_mut(name) else { return };
    row.runs += 1;
    row.rchar = row.rchar.saturating_add(read.unwrap_or(0));
    row.wchar = row.wchar.saturating_add(wrote.unwrap_or(0));
    row.cpu_us = row.cpu_us.saturating_add(cpu);
}

/// Every named duty thread's folded totals since this process started, for ops.stats `duty_io`:
/// `name -> (runs, rchar, cpu_us, wchar)` sorted by name.
pub fn snapshot() -> Vec<(String, u64, u64, u64, u64)> {
    totals()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(name, t)| (name.clone(), t.runs, t.rchar, t.cpu_us, t.wchar))
        .collect()
}

/// Test-only: clear the registry so one test's folds never leak into another's.
#[cfg(test)]
pub(crate) fn clear() {
    totals().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fold_counts_the_reads_its_work_makes() {
        clear();
        let path = std::env::temp_dir().join(format!("dutyio-{}", std::process::id()));
        std::fs::write(&path, vec![b'x'; 4096]).unwrap();
        let bytes = fold("dutyio-test", || {
            std::fs::read(&path).unwrap().len() as u64
        });
        assert_eq!(bytes, 4096);
        let held = totals().lock().unwrap();
        let row = held.get("dutyio-test").expect("the fold recorded its name");
        assert_eq!(row.runs, 1);
        // The file's own 4 KiB plus the /proc/thread-self/io reads the mark and delta make: a
        // floor, never an exact count (other threads share nothing here — this is the test thread).
        assert!(row.rchar >= 4096, "folded rchar {} under the file's 4096", row.rchar);
        drop(held);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_fold_counts_the_bytes_its_work_writes() {
        clear();
        let path = std::env::temp_dir().join(format!("dutyio-w-{}", std::process::id()));
        fold("dutyio-write", || std::fs::write(&path, vec![b'y'; 8192]).unwrap());
        let snap = snapshot();
        let row = snap.iter().find(|r| r.0 == "dutyio-write").expect("the fold recorded its name");
        assert_eq!(row.1, 1);
        // A floor: the kernel counts the file's own 8 KiB, and nothing else this thread wrote inside the fold.
        assert!(row.4 >= 8192, "folded wchar {} under the file's 8192", row.4);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn names_stay_apart_and_runs_accumulate() {
        clear();
        fold("dutyio-a", || {});
        fold("dutyio-a", || {});
        fold("dutyio-b", || {});
        let snap = snapshot();
        let a = snap.iter().find(|(n, ..)| n == "dutyio-a").expect("a recorded");
        let b = snap.iter().find(|(n, ..)| n == "dutyio-b").expect("b recorded");
        assert_eq!(a.1, 2);
        assert_eq!(b.1, 1);
    }
}
