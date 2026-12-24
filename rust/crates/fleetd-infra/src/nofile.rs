//! Process open-file descriptor (`RLIMIT_NOFILE`) raising at daemon start, original-limit restoration for
//! spawned children, and actionable `EMFILE`/`ENFILE` `accept()` diagnostics.
//!
//! On macOS, login shells default to a soft `RLIMIT_NOFILE` of 256 while `rlim_max` is `RLIM_INFINITY`
//! (clamped by `kern.maxfilesperproc` / `OPEN_MAX`). Daemons (`fleetd`, `fabd`) raise their own soft limit
//! at startup via their `fleetd.nofile` / `fabd.nofile` settings so socket listeners and directory watches
//! never run out of descriptors, while restoring the inherited limit in child processes so children never
//! observe an unexpectedly raised soft limit (important for legacy `select(2)` callers and parity with the
//! caller's environment).
//!
//! Zero-overhead fast path: when the parent did NOT raise its soft limit (e.g., on Linux systemd units whose
//! soft limit is already >= target), `restore_in_child` attaches no `pre_exec` hook, preserving `std`'s
//! `vfork`/`posix_spawn` fast path with zero page-table fork cost.

use std::io;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Default soft `RLIMIT_NOFILE` target for `fleetd` and `fabd` (`fleetd.nofile` / `fabd.nofile`).
/// Comfortably below macOS `OPEN_MAX` (10240) and high enough for active sockets, stores, and watches.
pub const DEFAULT_TARGET: u64 = 8192;

/// Catalog ceiling for `fleetd.nofile` / `fabd.nofile` (0 disables raising).
pub const MAX_TARGET: u64 = 1_048_576;

/// Process-global record of the inherited `RLIMIT_NOFILE` captured before the first raise.
/// Lock-free atomics so `pre_exec` hooks remain strictly async-signal-safe with zero allocations.
static RECORDED: AtomicBool = AtomicBool::new(false);
static RAISED: AtomicBool = AtomicBool::new(false);
static ORIG_SOFT: AtomicU64 = AtomicU64::new(0);
static ORIG_HARD: AtomicU64 = AtomicU64::new(0);

/// Soft and hard `RLIMIT_NOFILE` bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub soft: u64,
    pub hard: u64,
}

/// Result of attempting to raise this process's own soft `RLIMIT_NOFILE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RaiseOutcome {
    /// Target was 0 (raising disabled by setting).
    Disabled(Limits),
    /// Current soft limit was already at or above the requested target.
    AlreadyEnough(Limits),
    /// Hard limit is at or below the current soft limit; cannot raise.
    ClampedByHard(Limits),
    /// Soft limit was raised from `from` to `to` (hard limit `hard`).
    Raised { from: u64, to: u64, hard: u64 },
}

/// Whether `value` equals the platform's `RLIM_INFINITY`.
pub fn is_infinity(value: u64) -> bool {
    value as libc::rlim_t == libc::RLIM_INFINITY
}

/// Human-readable representation of one `rlim_t` bound (`"unlimited"` for `RLIM_INFINITY`).
pub fn format_limit(value: u64) -> String {
    if is_infinity(value) {
        "unlimited".to_owned()
    } else {
        value.to_string()
    }
}

/// Query this process's current `RLIMIT_NOFILE` soft and hard limits.
#[allow(unsafe_code)]
pub fn current() -> io::Result<Limits> {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `lim` is a valid writable `libc::rlimit` owned by this stack frame.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)]
    Ok(Limits {
        soft: lim.rlim_cur as u64,
        hard: lim.rlim_max as u64,
    })
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn macos_maxfilesperproc() -> Option<u64> {
    const NAME: &[u8] = b"kern.maxfilesperproc\0";
    let mut val: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: `NAME` is NUL-terminated ASCII and `val` holds `len` writable bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            NAME.as_ptr().cast(),
            (&mut val as *mut libc::c_int).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && val > 0 {
        Some(val as u64)
    } else {
        None
    }
}

fn candidate_targets(cur: u64, desired: u64) -> Vec<u64> {
    let mut cands = Vec::with_capacity(6);
    cands.push(desired);
    #[cfg(target_os = "macos")]
    {
        const MACOS_OPEN_MAX: u64 = 10_240;
        if let Some(maxproc) = macos_maxfilesperproc() {
            if maxproc > cur && maxproc < desired {
                cands.push(maxproc);
            }
        }
        // macOS `setrlimit(RLIMIT_NOFILE)` can return EINVAL above `OPEN_MAX` (10240) even when
        // `rlim_max == RLIM_INFINITY`; step down through well-known safe ceilings on EINVAL.
        for floor in [MACOS_OPEN_MAX, 4096, 2048, 1024] {
            if floor > cur && floor < desired {
                cands.push(floor);
            }
        }
        cands.sort_unstable_by(|a, b| b.cmp(a));
        cands.dedup();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cur;
    }
    cands
}

/// Raise this process's own soft `RLIMIT_NOFILE` up to `target` (clamped to the hard limit and, on macOS,
/// `kern.maxfilesperproc` / `OPEN_MAX` on `EINVAL`). Records the inherited limit once before the first raise
/// so [`restore_in_child`] restores it in child processes.
///
/// Passing `target == 0` disables raising and leaves the limit untouched.
#[allow(unsafe_code)]
pub fn raise_soft_limit(target: u64) -> io::Result<RaiseOutcome> {
    let cur = current()?;
    if target == 0 {
        return Ok(RaiseOutcome::Disabled(cur));
    }
    if is_infinity(cur.soft) || cur.soft >= target {
        return Ok(RaiseOutcome::AlreadyEnough(cur));
    }
    let desired = if is_infinity(cur.hard) {
        target
    } else {
        target.min(cur.hard)
    };
    if desired <= cur.soft {
        return Ok(RaiseOutcome::ClampedByHard(cur));
    }

    let cands = candidate_targets(cur.soft, desired);
    let mut last_err = None;
    for cand in cands {
        let next = libc::rlimit {
            rlim_cur: cand as libc::rlim_t,
            rlim_max: cur.hard as libc::rlim_t,
        };
        // SAFETY: `next` is a valid `libc::rlimit` owned by this stack frame.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &next) } == 0 {
            if RECORDED
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                ORIG_SOFT.store(cur.soft, Ordering::Relaxed);
                ORIG_HARD.store(cur.hard, Ordering::Relaxed);
            }
            RAISED.store(true, Ordering::Release);
            return Ok(RaiseOutcome::Raised {
                from: cur.soft,
                to: cand,
                hard: cur.hard,
            });
        }
        let err = io::Error::last_os_error();
        let is_einval = err.raw_os_error() == Some(libc::EINVAL);
        last_err = Some(err);
        if !is_einval {
            break;
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("setrlimit(RLIMIT_NOFILE) failed")))
}

/// The inherited `RLIMIT_NOFILE` to restore in spawned children, or `None` if this process never raised its limit.
pub(crate) fn original_for_child() -> Option<Limits> {
    if !RAISED.load(Ordering::Acquire) {
        return None;
    }
    Some(Limits {
        soft: ORIG_SOFT.load(Ordering::Relaxed),
        hard: ORIG_HARD.load(Ordering::Relaxed),
    })
}

/// Async-signal-safe restoration of `orig` for use inside `CommandExt::pre_exec`.
#[allow(unsafe_code)]
unsafe fn restore_rlimit_raw(orig: Limits) {
    let lim = libc::rlimit {
        rlim_cur: orig.soft as libc::rlim_t,
        rlim_max: orig.hard as libc::rlim_t,
    };
    // SAFETY: `setrlimit` is async-signal-safe (pure syscall on stack-local struct).
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) } != 0 {
        // Fallback if the hard limit was lowered after recording: clamp soft to current hard limit.
        let mut now = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut now) } == 0 {
            let clamped = libc::rlimit {
                rlim_cur: lim.rlim_cur.min(now.rlim_max),
                rlim_max: now.rlim_max,
            };
            let _ = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &clamped) };
        }
    }
}

/// Restore the inherited `RLIMIT_NOFILE` in the current process after `fork` (inside an existing `pre_exec` hook).
/// No-op if this process never raised its soft limit. Strictly async-signal-safe: zero locks, zero allocations.
///
/// # Safety
/// Must be called only in a child process between `fork` and `exec` (or single-threaded test setup).
#[allow(unsafe_code)]
pub unsafe fn restore_current_process_after_fork() {
    if let Some(orig) = original_for_child() {
        // SAFETY: caller upholds post-fork async-signal-safe context.
        unsafe { restore_rlimit_raw(orig) };
    }
}

/// If this process raised its own soft `RLIMIT_NOFILE`, register a `pre_exec` hook on `cmd` to restore the
/// inherited limit in the child. When this process did NOT raise its limit, attaches no hook so `std` keeps
/// its `vfork`/`posix_spawn` fast path with zero fork overhead.
#[allow(unsafe_code)]
pub fn restore_in_child(cmd: &mut Command) {
    let Some(orig) = original_for_child() else {
        return;
    };
    use std::os::unix::process::CommandExt;
    // SAFETY: runs between fork and exec; `restore_rlimit_raw` invokes only `setrlimit`/`getrlimit`
    // on stack-owned data with zero allocations and no locks.
    unsafe {
        cmd.pre_exec(move || {
            restore_rlimit_raw(orig);
            Ok(())
        });
    }
}

/// Restore the inherited `RLIMIT_NOFILE` on short-lived bounded children (`fleetd_infra::child`).
pub(crate) fn restore_in_bounded_child(cmd: &mut Command) {
    #[cfg(target_os = "linux")]
    {
        const LINUX_DEFAULT_SOFT_LIMIT: u64 = 1024;
        if original_for_child().is_some_and(|orig| orig.soft < LINUX_DEFAULT_SOFT_LIMIT) {
            restore_in_child(cmd);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        restore_in_child(cmd);
    }
}

/// Whether an I/O error from `accept()` / `open()` indicates descriptor exhaustion (`EMFILE` or `ENFILE`).
pub fn is_fd_exhausted(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(libc::EMFILE | libc::ENFILE))
}

/// Format an actionable diagnostic line for an `accept()` failure caused by `EMFILE` or `ENFILE`,
/// naming the OS cause, current `RLIMIT_NOFILE` soft/hard bounds, process watch-FD usage/budget,
/// and the setting/ulimit cure.
pub fn format_accept_emfile(listener_name: &str, err: &io::Error) -> String {
    let (cause, code) = match err.raw_os_error() {
        Some(libc::EMFILE) => ("process open-file descriptor limit reached (EMFILE)", "EMFILE"),
        Some(libc::ENFILE) => ("system open-file table full (ENFILE)", "ENFILE"),
        _ => ("open-file descriptor limit reached", "EMFILE"),
    };
    let limits_desc = match current() {
        Ok(lim) => format!(
            "soft={} hard={}",
            format_limit(lim.soft),
            format_limit(lim.hard)
        ),
        Err(_) => "soft=unknown hard=unknown".to_owned(),
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let watch_desc = format!(
        " watch_fds={}/{}",
        crate::wait::watch_fd_used(),
        crate::wait::watch_fd_budget()
    );
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let watch_desc = String::new();
    format!(
        "{listener_name}: accept: {cause} ({err}); RLIMIT_NOFILE {limits_desc}{watch_desc}; raise ulimit -n or fleetd.nofile / fabd.nofile ({code})"
    )
}
