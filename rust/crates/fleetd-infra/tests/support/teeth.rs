//! The memory teeth's shared support (12-07 ledger-stream lane): a counting allocator and a 64 MiB ledger writer.
//! Test code only: each crate's unit tests include this file (`#[cfg(test)] #[path = ...] mod teeth;`) and install
//! [`PeakCounting`] as their binary's allocator, so nothing of it is in a shipped crate.
#![allow(dead_code)]

/// A counting allocator for memory teeth: System's allocations, with each thread's live bytes and their high water
/// counted on that thread, so a test measures its own reads while other tests run beside it. A test binary installs it
/// (`#[global_allocator] static A: PeakCounting = PeakCounting;`) and measures with [`peak`].
pub struct PeakCounting;

thread_local! {
    static LIVE: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static HIGH: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

fn moved(by: isize) {
    let _ = LIVE.try_with(|live| {
        let now = live.get() + by;
        live.set(now);
        let _ = HIGH.try_with(|high| high.set(high.get().max(now)));
    });
}

// SAFETY: every call is System's own; the counters are const-initialised thread locals with no destructor, so counting
// never allocates or reenters the allocator.
#[allow(unsafe_code)]
unsafe impl std::alloc::GlobalAlloc for PeakCounting {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        // SAFETY: the caller's layout, passed through.
        let p = unsafe { std::alloc::System.alloc(layout) };
        if !p.is_null() {
            moved(layout.size() as isize);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        // SAFETY: the caller's layout, passed through.
        let p = unsafe { std::alloc::System.alloc_zeroed(layout) };
        if !p.is_null() {
            moved(layout.size() as isize);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        // SAFETY: the caller's pointer and layout, passed through.
        unsafe { std::alloc::System.dealloc(ptr, layout) };
        moved(-(layout.size() as isize));
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller's pointer, layout and size, passed through.
        let p = unsafe { std::alloc::System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            moved(new_size as isize - layout.size() as isize);
        }
        p
    }
}

/// `f`'s answer and the most heap it held at once on this thread above what the thread held when it began, counted by
/// [`PeakCounting`] (0 when the binary runs another allocator).
pub fn peak<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let start = LIVE.with(std::cell::Cell::get);
    HIGH.with(|h| h.set(start));
    let out = f();
    let high = HIGH.with(std::cell::Cell::get);
    (out, high.saturating_sub(start).max(0) as usize)
}

/// `f`'s answer, peak heap delta above `start`, and net bytes still live on this thread when `f` returned.
pub fn retained<T>(f: impl FnOnce() -> T) -> (T, usize, usize) {
    let start = LIVE.with(std::cell::Cell::get);
    HIGH.with(|h| h.set(start));
    let out = f();
    let high = HIGH.with(std::cell::Cell::get);
    let end = LIVE.with(std::cell::Cell::get);
    (out, high.saturating_sub(start).max(0) as usize, end.saturating_sub(start).max(0) as usize)
}

/// A memory tooth's ledger: at least this many bytes (12-07's ledgers ran 20 MB to 2 GB; 64 MiB is past the glibc
/// mapping sizes the whole reads were seen at).
pub const TOOTH_BYTES: u64 = 64 << 20;

/// The most a streaming reader of a [`TOOTH_BYTES`] ledger whose answer is small may hold at once: a quarter of the file,
/// so a whole read (at least the file) is over it and a line reader (a window and a line) is far under it.
pub const TOOTH_PEAK_MAX: usize = 16 << 20;

/// Write `line` (its own newline included) to `path` until it holds at least [`TOOTH_BYTES`]; -> the lines written.
pub fn tooth_ledger(path: &std::path::Path, line: &[u8]) -> std::io::Result<usize> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
    let n = (TOOTH_BYTES as usize).div_ceil(line.len().max(1));
    for _ in 0..n {
        out.write_all(line)?;
    }
    out.flush()?;
    Ok(n)
}
