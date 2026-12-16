//! Linux control signals: a synchronous waiter without asynchronous handlers or daemon policy ([`ControlSignals`]), and
//! one flag-only handler pair for a process that must outlive a cancel to finish its write ([`CaughtStops`]).
//!
//! The mask and blocking wait follow Gen3 `b0f0e5a84707`'s
//! `fleetd-core/src/handover.rs:255-283`; its `server.rs:371-394` masks
//! SIGTERM/SIGINT at startup. Here one waiter receives all three.

use std::{io, ptr};

const SIGNALS: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlSignal {
    Terminate,
    Reload,
}

/// A synchronous receiver for Linux SIGTERM, SIGINT and SIGHUP.
///
/// Install as the first step in `main`, before starting any application workers
/// or libraries that spawn threads. Linux masks are per-thread; future threads
/// inherit the mask, but threads already alive do not. Move this receiver to
/// one of the inheriting threads if needed. Do not use another consumer of
/// these signals (a handler, another waiter, or a signalfd) alongside it.
///
/// Dropping this value does not restore or change any thread's mask. The mask
/// is a process startup decision and survives `exec`; a caller launching a child
/// owns the child's mask policy. This type does not send signals or stop, reload,
/// drain, or exit the process.
#[must_use = "keep the receiver to consume the blocked control signals"]
pub struct ControlSignals {
    set: libc::sigset_t,
}

impl ControlSignals {
    /// Block the control signals on this thread, preserving all other mask bits.
    #[allow(unsafe_code)]
    pub fn block_before_threads() -> io::Result<Self> {
        // SAFETY: sigset_t is zero-initializable on Linux. Both functions take
        // pointers to live writable sigset_t storage; the signals are valid.
        let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
        if unsafe { libc::sigemptyset(&mut set) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for signal in SIGNALS {
            if unsafe { libc::sigaddset(&mut set, signal) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        // SAFETY: set is initialized; null opts out of reading the previous mask.
        let rc = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, ptr::null_mut()) };
        pthread_result(rc)?;
        Ok(Self { set })
    }

    /// Block until one pending control signal is consumed. Returns an error if
    /// this thread did not inherit the mask or has since unblocked a signal.
    /// Standard Linux signals may coalesce; this is not an event counter.
    #[allow(unsafe_code)]
    pub fn wait(&mut self) -> io::Result<ControlSignal> {
        // SAFETY: A null input queries the mask without changing it, and the
        // output points to live writable sigset_t storage.
        let mut current: libc::sigset_t = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, ptr::null(), &mut current) };
        pthread_result(rc)?;
        for signal in SIGNALS {
            // SAFETY: current contains the queried mask and signal is valid.
            match unsafe { libc::sigismember(&current, signal) } {
                1 => (),
                0 => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "control signals are not blocked on the waiting thread",
                    ));
                }
                _ => return Err(io::Error::last_os_error()),
            }
        }

        loop {
            let mut signal = 0;
            // SAFETY: Wait only on verified blocked signals. Both arguments
            // point to live storage, and signal is writable for the call.
            let rc = unsafe { libc::sigwait(&self.set, &mut signal) };
            if rc == libc::EINTR {
                continue;
            }
            pthread_result(rc)?;
            return match signal {
                libc::SIGTERM | libc::SIGINT => Ok(ControlSignal::Terminate),
                libc::SIGHUP => Ok(ControlSignal::Reload),
                _ => Err(io::ErrorKind::InvalidData.into()),
            };
        }
    }
}

fn pthread_result(rc: libc::c_int) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}


/// TERM and INT caught by flag while one child runs, for a short-lived process that must outlive fab's cancel TERM long
/// enough to write what it owes (bin/fab-gate-mint's receipt; gen3 fabd/gatereceipt.py `_on_term`). Unlike
/// [`ControlSignals`] these are asynchronous handlers, each storing one atomic and nothing else; a child spawned after
/// [`CaughtStops::install`] starts with the default actions (exec resets caught handlers). Dropping it restores the
/// handlers it replaced.
pub struct CaughtStops {
    held: (libc::sighandler_t, libc::sighandler_t),
}

static TERM_SEEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static INT_SEEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_term(_: libc::c_int) {
    TERM_SEEN.store(true, std::sync::atomic::Ordering::SeqCst);
}

extern "C" fn on_int(_: libc::c_int) {
    INT_SEEN.store(true, std::sync::atomic::Ordering::SeqCst);
}

impl CaughtStops {
    /// Catch TERM and INT from now on, both flags cleared.
    #[allow(unsafe_code)]
    pub fn install() -> Self {
        TERM_SEEN.store(false, std::sync::atomic::Ordering::SeqCst);
        INT_SEEN.store(false, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: signal(2) with valid signal numbers and extern "C" handlers that only store to an atomic.
        let held = unsafe {
            (
                libc::signal(libc::SIGTERM, on_term as extern "C" fn(libc::c_int) as libc::sighandler_t),
                libc::signal(libc::SIGINT, on_int as extern "C" fn(libc::c_int) as libc::sighandler_t),
            )
        };
        Self { held }
    }

    /// Whether a TERM arrived since [`CaughtStops::install`].
    pub fn term(&self) -> bool {
        TERM_SEEN.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether an INT arrived since [`CaughtStops::install`].
    pub fn int(&self) -> bool {
        INT_SEEN.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// End this process by the INT it caught, as the default action would have (a shell reads the signal, not a code).
    #[allow(unsafe_code)]
    pub fn die_by_int(&self) -> ! {
        // SAFETY: back to the default action, then the same signal to this process; exit only if it somehow returns.
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::raise(libc::SIGINT);
        }
        std::process::exit(130)
    }
}

impl Drop for CaughtStops {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: restoring the handlers signal(2) returned.
        unsafe {
            libc::signal(libc::SIGTERM, self.held.0);
            libc::signal(libc::SIGINT, self.held.1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};

    #[allow(unsafe_code)]
    fn read_current_thread_sigblk() -> u64 {
        // SAFETY: SYS_gettid takes no arguments and returns the caller's Linux TID.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) };
        assert!(tid > 0, "unexpected SYS_gettid result: {tid}");
        let status = std::fs::read_to_string(format!("/proc/self/task/{tid}/status")).unwrap();
        let hex = status
            .lines()
            .find_map(|line| line.strip_prefix("SigBlk:"))
            .unwrap()
            .trim();
        u64::from_str_radix(hex, 16).unwrap()
    }

    fn control_signal_mask_bits() -> u64 {
        SIGNALS
            .iter()
            .fold(0u64, |mask, &signal| mask | (1u64 << (signal - 1)))
    }

    #[test]
    #[allow(unsafe_code)]
    fn child_thread_inherits_mask_and_receives_typed_signals() {
        // Run inside a dedicated startup thread so libtest's runner thread mask
        // is untouched even under --test-threads=1.
        thread::spawn(|| {
            // The synthetic test process sends only thread-directed signals to
            // its own masked worker, never to the test harness or another process.
            let mut receiver = ControlSignals::block_before_threads().unwrap();
            let cases = [
                (libc::SIGHUP, ControlSignal::Reload),
                (libc::SIGTERM, ControlSignal::Terminate),
                (libc::SIGINT, ControlSignal::Terminate),
            ];
            let (send, receive) = mpsc::channel();
            let child = thread::spawn(move || {
                for (signal, _) in cases {
                    // SAFETY: raise targets only this thread; each signal is valid.
                    assert_eq!(unsafe { libc::raise(signal) }, 0);
                    send.send(receiver.wait().unwrap()).unwrap();
                }
            });
            for (_, expected) in cases {
                let actual = receive.recv_timeout(Duration::from_secs(5)).unwrap();
                assert_eq!(actual, expected);
            }
            child.join().unwrap();
        })
        .join()
        .unwrap();
    }

    #[test]
    #[allow(unsafe_code)]
    fn first_worker_thread_inherits_blocked_signal_mask_from_proc_status() {
        thread::spawn(|| {
            let mut receiver = ControlSignals::block_before_threads().unwrap();
            let expected_bits = control_signal_mask_bits();
            let (send, receive) = mpsc::channel();
            let first_worker = thread::spawn(move || {
                let proc_sigblk = read_current_thread_sigblk();
                // SAFETY: null input queries the current thread mask without changing it.
                let mut queried: libc::sigset_t = unsafe { std::mem::zeroed() };
                let rc = unsafe {
                    libc::pthread_sigmask(libc::SIG_BLOCK, ptr::null(), &mut queried)
                };
                assert_eq!(rc, 0);
                for signal in SIGNALS {
                    // SAFETY: queried holds the thread's mask and signal is valid.
                    assert_eq!(unsafe { libc::sigismember(&queried, signal) }, 1);
                }
                send.send(proc_sigblk).unwrap();

                // Verify wait() refuses to run if a control signal is unblocked on the waiter.
                let mut unblock_hup: libc::sigset_t = unsafe { std::mem::zeroed() };
                assert_eq!(unsafe { libc::sigemptyset(&mut unblock_hup) }, 0);
                assert_eq!(unsafe { libc::sigaddset(&mut unblock_hup, libc::SIGHUP) }, 0);
                assert_eq!(
                    unsafe {
                        libc::pthread_sigmask(libc::SIG_UNBLOCK, &unblock_hup, ptr::null_mut())
                    },
                    0
                );
                let err = receiver.wait().unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            });
            let worker_sigblk = receive.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(
                worker_sigblk & expected_bits,
                expected_bits,
                "first worker /proc/self/task/<tid>/status SigBlk {worker_sigblk:#x} missing control bits {expected_bits:#x}"
            );
            first_worker.join().unwrap();
        })
        .join()
        .unwrap();
    }

    #[test]
    #[allow(unsafe_code)]
    fn reload_during_in_flight_terminate_keeps_both_signals_separate() {
        thread::spawn(|| {
            let mut receiver = ControlSignals::block_before_threads().unwrap();
            let (send, receive) = mpsc::channel();
            let worker = thread::spawn(move || {
                // Phase 1: Terminate (SIGTERM) is pending/in-flight in the kernel queue,
                // and Reload (SIGHUP) arrives before wait() drains it. Neither signal
                // may overwrite, clear, or lose the other.
                // SAFETY: raise targets only this masked worker thread.
                assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
                assert_eq!(unsafe { libc::raise(libc::SIGHUP) }, 0);
                send.send(receiver.wait().unwrap()).unwrap();
                send.send(receiver.wait().unwrap()).unwrap();

                // Phase 2: Terminate is delivered and in-flight in the caller when
                // Reload arrives; Reload stays distinct and does not masquerade as Terminate.
                assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
                send.send(receiver.wait().unwrap()).unwrap();
                assert_eq!(unsafe { libc::raise(libc::SIGHUP) }, 0);
                send.send(receiver.wait().unwrap()).unwrap();

                // Phase 3: SIGINT (Terminate) pending when SIGHUP (Reload) arrives.
                assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
                assert_eq!(unsafe { libc::raise(libc::SIGHUP) }, 0);
                send.send(receiver.wait().unwrap()).unwrap();
                send.send(receiver.wait().unwrap()).unwrap();
            });

            let timeout = Duration::from_secs(5);
            let pair1 = [
                receive.recv_timeout(timeout).unwrap(),
                receive.recv_timeout(timeout).unwrap(),
            ];
            assert!(
                pair1.contains(&ControlSignal::Terminate) && pair1.contains(&ControlSignal::Reload),
                "expected both Terminate and Reload when SIGHUP arrived during pending SIGTERM, got {pair1:?}"
            );

            assert_eq!(
                receive.recv_timeout(timeout).unwrap(),
                ControlSignal::Terminate
            );
            assert_eq!(
                receive.recv_timeout(timeout).unwrap(),
                ControlSignal::Reload
            );

            let pair3 = [
                receive.recv_timeout(timeout).unwrap(),
                receive.recv_timeout(timeout).unwrap(),
            ];
            assert!(
                pair3.contains(&ControlSignal::Terminate) && pair3.contains(&ControlSignal::Reload),
                "expected both Terminate and Reload when SIGHUP arrived during pending SIGINT, got {pair3:?}"
            );

            worker.join().unwrap();
        })
        .join()
        .unwrap();
    }
}
