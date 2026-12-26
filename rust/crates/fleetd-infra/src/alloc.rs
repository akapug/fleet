//! The process allocator's bounds and interior-arena trimming.

use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(all(target_os = "linux", target_env = "gnu"))]
use std::sync::OnceLock;

pub const ARENA_MAX: i32 = 4;
/// Fixed mmap threshold (128 KiB, glibc's initial default): allocations at or above this are their own `mmap` mapping
/// and `munmap` immediately on drop rather than fragmenting the 4 arenas, and setting it explicitly disables glibc's
/// dynamic threshold inflation up to 32 MiB.
pub const MMAP_THRESHOLD: i32 = 128 << 10;
/// Free memory at the main arena's top past this goes back to the kernel.
pub const TRIM_THRESHOLD: i32 = 1 << 20;
/// Free bytes held inside allocator arenas (`mallinfo2().fordblks` on glibc, or resident + muzzy overhead past
/// `stats.allocated` on preloaded jemalloc) past which periodic housekeeping calls [`trim`] to return freed arena
/// pages via `madvise(MADV_DONTNEED)`.
pub const TRIM_FREE_THRESHOLD: usize = 32 << 20;

static TRIM_COUNT: AtomicU64 = AtomicU64::new(0);

/// The words that load and tune this process's allocator. Both are read before `main`.
const OWN_WORDS: [&str; 2] = ["LD_PRELOAD", "MALLOC_CONF"];
static KEPT: std::sync::OnceLock<Vec<(&str, std::ffi::OsString)>> = std::sync::OnceLock::new();

#[allow(clippy::disallowed_methods, reason = "the front's own allocator words, taken out of its environment at start so no child it starts inherits them")]
pub fn keep_to_self() {
    let _ = KEPT.set(OWN_WORDS.iter().filter_map(|k| Some((*k, std::env::var_os(k)?))).collect());
    for k in OWN_WORDS {
        std::env::remove_var(k);
    }
}

/// What [`keep_to_self`] took, for the one child that is this server again: the next front of a reload.
pub fn own_words() -> &'static [(&'static str, std::ffi::OsString)] {
    KEPT.get().map_or(&[], Vec::as_slice)
}

/// Snapshot of allocator arena accounting (from preloaded jemalloc `mallctl`, or glibc `mallinfo2()`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArenaStats {
    pub arena_bytes: usize,
    pub in_use_bytes: usize,
    pub free_bytes: usize,
    pub mmap_bytes: usize,
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
type MallctlFn = unsafe extern "C" fn(
    name: *const libc::c_char,
    oldp: *mut libc::c_void,
    oldlenp: *mut libc::size_t,
    newp: *const libc::c_void,
    newlen: libc::size_t,
) -> libc::c_int;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct JemallocStats {
    pub allocated: usize,
    pub active: usize,
    pub resident: usize,
    pub muzzy: usize,
    /// Freed pieces each thread keeps for itself. They count as allocated, and only their own thread gives them back.
    pub thread_caches: usize,
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn jemalloc_mallctl() -> Option<MallctlFn> {
    static SYMBOL: OnceLock<Option<MallctlFn>> = OnceLock::new();
    *SYMBOL.get_or_init(|| {
        // SAFETY: `dlsym(RTLD_DEFAULT, "mallctl")` performs a read-only symbol lookup in the loaded dynamic
        // symbol table for a NUL-terminated static string; if non-null, we verify the jemalloc `epoch` ABI
        // before caching the function pointer.
        #[allow(unsafe_code)]
        unsafe {
            let sym = libc::dlsym(libc::RTLD_DEFAULT, c"mallctl".as_ptr());
            if sym.is_null() {
                return None;
            }
            let mallctl: MallctlFn = std::mem::transmute::<*mut libc::c_void, MallctlFn>(sym);
            let mut epoch: u64 = 1;
            let mut sz: libc::size_t = std::mem::size_of::<u64>();
            let rc = mallctl(
                c"epoch".as_ptr(),
                (&mut epoch as *mut u64).cast::<libc::c_void>(),
                &mut sz,
                (&epoch as *const u64).cast::<libc::c_void>(),
                std::mem::size_of::<u64>(),
            );
            (rc == 0).then_some(mallctl)
        }
    })
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn jemalloc_read_usize(mallctl: MallctlFn, name: &std::ffi::CStr) -> Option<usize> {
    let mut val: usize = 0;
    let mut sz: libc::size_t = std::mem::size_of::<usize>();
    // SAFETY: `name` is a valid NUL-terminated CStr; `val` and `sz` are stack-owned and valid for the call.
    #[allow(unsafe_code)]
    let rc = unsafe {
        mallctl(
            name.as_ptr(),
            (&mut val as *mut usize).cast::<libc::c_void>(),
            &mut sz,
            std::ptr::null(),
            0,
        )
    };
    (rc == 0 && sz == std::mem::size_of::<usize>()).then_some(val)
}

/// Read live jemalloc stats via `mallctl` when `libjemalloc` is loaded (`LD_PRELOAD`), else `None`.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(crate) fn jemalloc_stats() -> Option<JemallocStats> {
    let mallctl = jemalloc_mallctl()?;
    let mut epoch: u64 = 1;
    let mut sz: libc::size_t = std::mem::size_of::<u64>();
    // SAFETY: Advances jemalloc's cached stats epoch using stack-owned `u64` buffers.
    #[allow(unsafe_code)]
    let rc = unsafe {
        mallctl(
            c"epoch".as_ptr(),
            (&mut epoch as *mut u64).cast::<libc::c_void>(),
            &mut sz,
            (&epoch as *const u64).cast::<libc::c_void>(),
            std::mem::size_of::<u64>(),
        )
    };
    if rc != 0 {
        return None;
    }
    let allocated = jemalloc_read_usize(mallctl, c"stats.allocated")?;
    let active = jemalloc_read_usize(mallctl, c"stats.active")?;
    let resident = jemalloc_read_usize(mallctl, c"stats.resident")?;
    // In jemalloc 5.x, `stats.resident` excludes decayed muzzy (`MADV_FREE` / `LazyFree`) pages even though
    // Linux still counts them in `RssAnon` until purged. Include `stats.arenas.4096.pmuzzy * arenas.page` so
    // `arena_bytes`, `free_bytes`, and `trim_if_fragmented` see purgeable LazyFree overhead too.
    let muzzy = jemalloc_read_usize(mallctl, c"stats.arenas.4096.pmuzzy")
        .zip(jemalloc_read_usize(mallctl, c"arenas.page"))
        .map_or(0, |(pages, page_size)| pages.saturating_mul(page_size));
    let thread_caches = jemalloc_read_usize(mallctl, c"stats.arenas.4096.tcache_bytes").unwrap_or(0);
    Some(JemallocStats { allocated, active, resident, muzzy, thread_caches })
}

/// The most heap profiles one folder keeps, and the most bytes they may hold: past either the oldest go first.
const PROFILES_MAX: usize = 12;
const PROFILES_MAX_BYTES: u64 = 256 << 20;

/// Writes jemalloc's own heap profile (call sites by address with their live bytes, and the mapped libraries; no contents)
/// into `folder`, where the process was started with `MALLOC_CONF=prof:true`. None: it was not, and nothing is written. The
/// folder is held to its bounds here, because the allocator's own `lg_prof_interval` has none and every child would obey it.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn dump_heap_profile(folder: &std::path::Path) -> Option<Result<std::path::PathBuf, String>> {
    use std::os::unix::ffi::OsStrExt;
    let mallctl = jemalloc_mallctl()?;
    let (mut on, mut sz) = (false, std::mem::size_of::<bool>());
    // SAFETY: `opt.prof` is a bool; `on` and `sz` are stack-owned and valid for the call.
    #[allow(unsafe_code)]
    let rc = unsafe { mallctl(c"opt.prof".as_ptr(), (&mut on as *mut bool).cast(), &mut sz, std::ptr::null(), 0) };
    if rc != 0 || !on {
        return None;
    }
    let dump = || -> std::io::Result<std::path::PathBuf> {
        std::fs::create_dir_all(folder)?;
        let mut kept = Vec::new();
        for entry in std::fs::read_dir(folder)? {
            let (entry, meta) = entry.and_then(|e| e.metadata().map(|m| (e, m)))?;
            if entry.path().extension().is_some_and(|x| x == "heap") {
                kept.push((meta.modified()?, meta.len(), entry.path()));
            }
        }
        kept.sort();
        let mut bytes: u64 = kept.iter().map(|k| k.1).sum();
        for (n, (_, len, path)) in kept.iter().enumerate() {
            if kept.len() - n < PROFILES_MAX && bytes < PROFILES_MAX_BYTES {
                break;
            }
            std::fs::remove_file(path)?;
            bytes -= len;
        }
        let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        let path = folder.join(format!("{at}.{}.heap", std::process::id()));
        let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        let ptr = name.as_ptr();
        // SAFETY: `prof.dump` takes a pointer to a NUL-terminated name, both alive for the call.
        #[allow(unsafe_code)]
        let rc = unsafe { mallctl(c"prof.dump".as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), (&ptr as *const *const libc::c_char).cast(), std::mem::size_of_val(&ptr)) };
        if rc == 0 { Ok(path) } else { Err(std::io::Error::from_raw_os_error(rc)) }
    };
    Some(dump().map_err(|e| format!("{}: {e}", folder.display())))
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn dump_heap_profile(_: &std::path::Path) -> Option<Result<std::path::PathBuf, String>> {
    None
}

/// Number of times [`trim`] reported releasing memory to the OS in this process.
pub fn trim_count() -> u64 {
    TRIM_COUNT.load(Ordering::Relaxed)
}

/// Read the active allocator's arena accounting (preloaded jemalloc `mallctl`, else glibc `mallinfo2()`), or `None`
/// off Linux glibc.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn arena_stats() -> Option<ArenaStats> {
    if let Some(j) = jemalloc_stats() {
        let arena_bytes = j.resident.saturating_add(j.muzzy);
        return Some(ArenaStats {
            arena_bytes,
            in_use_bytes: j.allocated,
            free_bytes: arena_bytes.saturating_sub(j.allocated),
            mmap_bytes: 0,
        });
    }
    // SAFETY: mallinfo2 takes no arguments and returns a struct by value; it reads glibc's arena records under their
    // locks and writes no memory of ours.
    #[allow(unsafe_code)]
    let info = unsafe { libc::mallinfo2() };
    Some(ArenaStats {
        arena_bytes: info.arena,
        in_use_bytes: info.uordblks,
        free_bytes: info.fordblks,
        mmap_bytes: info.hblkhd,
    })
}

/// Not Linux glibc: no glibc arenas to inspect.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn arena_stats() -> Option<ArenaStats> {
    None
}

/// Total free bytes held inside allocator arenas (`mallinfo2().fordblks` on glibc, or resident + muzzy overhead past
/// `stats.allocated` on preloaded jemalloc), or `None` off Linux glibc.
pub fn arena_free_bytes() -> Option<usize> {
    arena_stats().map(|s| s.free_bytes)
}

/// Release freed allocator arena pages (including interior holes and jemalloc dirty + muzzy `MADV_FREE` pages via
/// `madvise(MADV_DONTNEED)`) back to the OS. Uses `mallctl("arena.4096.purge")` when jemalloc is preloaded, else
/// glibc `malloc_trim(0)`. Returns whether memory release succeeded; no-op returning `false` off Linux glibc.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn trim() -> bool {
    let trimmed = if let Some(mallctl) = jemalloc_mallctl() {
        // SAFETY: Both `thread.tcache.flush` and `arena.4096.purge` (MALLCTL_ARENAS_ALL = 4096) take null I/O
        // pointers and operate strictly on jemalloc's internal caches/arenas.
        #[allow(unsafe_code)]
        unsafe {
            let _ = mallctl(
                c"thread.tcache.flush".as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
                0,
            );
            mallctl(
                c"arena.4096.purge".as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
                0,
            ) == 0
        }
    } else {
        // SAFETY: malloc_trim(0) operates solely on glibc's own free arena chunks under internal arena locks.
        #[allow(unsafe_code)]
        let rc = unsafe { libc::malloc_trim(0) };
        rc == 1
    };
    if trimmed {
        TRIM_COUNT.fetch_add(1, Ordering::Relaxed);
    }
    trimmed
}

/// Not Linux glibc: nothing to trim.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn trim() -> bool {
    false
}

/// Call [`trim`] when glibc arenas hold at least `min_free_bytes` of free space (`mallinfo2().fordblks`).
pub fn trim_if_fragmented(min_free_bytes: usize) -> bool {
    arena_free_bytes().is_some_and(|free| free >= min_free_bytes) && trim()
}

/// Bound glibc malloc to [`ARENA_MAX`] arenas and fixed mmap and trim thresholds; -> whether every bound took. Call it
/// before the process starts a thread: an arena made before it stays.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn bound() -> bool {
    let set = |param: libc::c_int, value: libc::c_int| {
        // SAFETY: mallopt sets one of glibc's malloc parameters from two integers; it reads and writes no memory of ours.
        #[allow(unsafe_code)]
        let took = unsafe { libc::mallopt(param, value) };
        took == 1
    };
    let arenas = set(libc::M_ARENA_MAX, ARENA_MAX);
    let mmap = set(libc::M_MMAP_THRESHOLD, MMAP_THRESHOLD);
    let trim = set(libc::M_TRIM_THRESHOLD, TRIM_THRESHOLD);
    arenas && mmap && trim
}

/// Not glibc: nothing to bound.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn bound() -> bool {
    false
}
