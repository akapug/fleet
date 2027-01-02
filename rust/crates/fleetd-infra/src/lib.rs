//! Shared primitives for Fleet's Rust crates. Protocol and policy stay with callers.
//!
//! Unsafe code is denied everywhere here. The exceptions are OS interfaces std does not wrap, such as `account`'s
//! passwd lookup, peer's SO_PEERCRED / getpeereid + LOCAL_PEERPID, `signals`' sigmask and sigwait, `wait`'s inotify,
//! pidfd, eventfd and poll, and `netlink`'s netlink socket (rtnetlink and the process events connector).
//! Each is allowed alone, on its own function or statement, and says why it is sound.

#![deny(unsafe_code)]

/// Required browser viewport widths (CSS px) for the console walk gate (shared by console, fab, and front).
pub const CONSOLE_WALK_WIDTHS: &[&str] = &["1440", "1024", "390"];

/// Seconds after which the published vitals document counts as stale (shared by console and housekeeping).
pub const VITALS_STALE_AFTER_S: u64 = 600;

/// Said by a test that this computer cannot run, before its early return, with what it needs: libtest calls that return a pass and keeps a passed test's print to itself.
#[macro_export]
macro_rules! not_run_here {
    ($needs:expr) => {{
        fn here() {}
        let at = std::any::type_name_of_val(&here).trim_end_matches("::here").trim_end_matches("::{{closure}}");
        $crate::not_run_here!(at.split_once("::").map_or(at, |(_, test)| test), $needs)
    }};
    ($test:expr, $needs:expr) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), "\nland-skip: {} {}", $test, $needs);
    }};
}

/// Measured-mood refusal scoring and loop thresholds (shared by hooks and planner).
pub const MOOD_MEASURED_REFUSAL_PTS: i64 = 6;
pub const MOOD_MEASURED_REPEAT_PTS: i64 = 10;
pub const MOOD_MEASURED_POINTS_CAP: i64 = 50;
pub const MOOD_MEASURED_LOOP_AT: i64 = 4;
pub const MOOD_MEASURED_LOOP_GAP_S: f64 = 120.0;

/// Memory filesystem types whose trash victims are copied to the configured trash rather than renamed on-mount (shared by housekeeping and tasks).
pub const TRASH_COPY_OUT_FSTYPES: &[&str] = &["tmpfs", "ramfs"];

/// Leading text of an interrupted subagent's last user record (shared by planner, seats, and tasks).
pub const SUBAGENT_INTERRUPT_MARKER: &str = "[Request interrupted by user";

/// Relative path beneath the fleet global dir where `fleetc statusline` writes seat readings (shared by planner and seats).
pub const STATUSLINE_DIR_REL: &str = ".state/statusline";

/// Each seat's newest status-line reading (`<seat>.json`) under the fleet global dir. A folder or file that does not read
/// gives none, and every reader says what it lacks. The planner takes one for an account only where the pane host's reading
/// is past its age limit (fleetd-planner statusreading.rs).
pub fn statusline_readings(global: &std::path::Path) -> Vec<serde_json::Value> {
    /// The most one seat's newest reading may weigh, and the most seats read.
    const MAX_BYTES: u64 = 16 << 10;
    const MAX_FILES: usize = 512;
    let mut paths = Vec::new();
    if let Ok(entries) = std::fs::read_dir(global.join(STATUSLINE_DIR_REL)) { // fail-open-allow: no folder, no reading
        paths.extend(entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")));
    }
    paths.sort();
    paths.iter().take(MAX_FILES)
        .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.len() <= MAX_BYTES)) // fail-open-allow: gone since the listing
        .filter_map(|p| json::decode::<serde_json::Value>(&std::fs::read(p).ok()?).ok()) // fail-open-allow: one seat's file
        .collect()
}

#[cfg(unix)]
pub mod accept;
pub mod alloc;
#[cfg(unix)]
pub mod account;
pub mod argv;
pub mod assistant;
pub mod attribution;
pub mod breakglass;
pub mod calmnet;
pub mod chat_lead;
#[cfg(unix)]
pub mod checkpoint;
pub mod child;
pub mod claimsbook;
#[cfg(unix)]
pub mod codex_pool_policy;
pub mod computer_use;
pub mod crypto;
pub mod curlcfg;
pub mod cv;
pub mod device_map;
pub mod duties;
pub mod duty;
pub mod dutyio;
pub mod fabhome;
/// A stat-keyed cache of whole and tail file reads: an unchanged file's second read moves 0 bytes.
#[cfg(unix)]
pub mod filecache;
#[cfg(unix)]
pub mod frame;
pub mod friction;
pub mod fs;
#[cfg(unix)]
pub mod gcmounts;
pub mod glob;
pub mod git;
pub mod gitstore;
#[cfg(unix)]
pub mod guardhooks;
pub mod guardmodes;
#[cfg(unix)]
pub mod hand_start;
#[cfg(unix)]
pub mod heap;
#[cfg(unix)]
pub mod heapsites;
pub mod helperplaces;
pub mod hostname;
pub mod http;
pub mod install_kind;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod isolation;
pub mod intent;
pub mod keeperasks;
pub mod launchflags;
pub mod startmode;
pub mod json;
#[cfg(unix)]
pub mod ledger;
/// A ledger's fold, written down for the reader that starts after the one that made it.
#[cfg(unix)]
pub mod folds;
#[cfg(unix)]
pub mod ledger_resume;
pub mod lines;
pub mod localread;
pub mod roommark;
pub mod roomstatus;
// The one wait for an event (rust/testsupport/wait.rs); `wait` is this crate's own module.
#[cfg(test)]
#[path = "../../../testsupport/wait.rs"]
mod testwait;
#[cfg(test)]
#[path = "../tests/support/teeth.rs"]
mod teeth;
#[cfg(all(feature = "test-support", target_os = "linux"))]
#[path = "../tests/support/file_open.rs"]
#[doc(hidden)]
pub mod test_file_open;
#[cfg(all(feature = "test-support", target_os = "linux"))]
#[path = "../tests/support/dial.rs"]
#[doc(hidden)]
pub mod test_dial;
#[cfg(all(feature = "test-support", unix))]
#[path = "../tests/support/mtime.rs"]
#[doc(hidden)]
pub mod test_mtime;
#[cfg(all(feature = "test-support", unix))]
#[path = "../tests/support/built_once.rs"]
#[doc(hidden)]
pub mod test_built_once;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod managed_process;
pub mod mask;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod netlink;
pub mod oncall;
#[cfg(unix)]
pub mod nofile;
#[cfg(unix)]
pub mod notary_receipt;
pub mod owner_wait;
pub mod ownerwords;
pub mod outside;
pub mod pair_room;
pub mod panetyped;
pub mod parts;
pub mod plural;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod proc;
pub mod programtext;
pub mod people_list;
pub mod phoneline;
pub mod pushproof;
pub mod pyjson;
pub mod reading;
pub mod refcheck;
pub mod release_estate;
pub mod seatkeeps;
pub mod regex;
pub mod release_flips;
pub mod release_same;
pub mod revlist_cache;
pub mod routeread;
pub mod same_address;
pub mod scoped_env;
pub mod seat_exemption;
pub mod spawnreserve;
pub mod role_traits;
pub mod seat_name;
pub mod session_gate;
pub mod settings_keyed;
pub mod settings_read;
pub mod settings_spec;
pub mod settings_until;
pub mod seatfamily;
pub mod shell;
pub mod text;
#[cfg(unix)]
pub mod signals;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod sockdiag;
pub mod statusline;
pub mod stepins;
#[cfg(unix)]
pub mod joblog;
#[cfg(unix)]
pub mod tail;
pub mod taskid;
pub mod teamstyle;
pub mod scoped_words;
pub mod time;
pub mod toolhint;
pub mod transcript;
pub mod treetext;
pub mod trunk;
pub mod unit_census;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod wait;
pub mod webpush;
pub mod work_kinds;

#[cfg(unix)]
pub mod peer {
    //! Kernel transport provenance, separate from signed seat authentication.

    use std::io;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    use std::mem::size_of;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    use std::os::fd::AsRawFd;
    use std::os::fd::{AsFd, BorrowedFd};
    use std::os::unix::net::UnixStream;

    #[cfg(target_os = "linux")]
    const UCRED_LEN: libc::socklen_t = size_of::<libc::ucred>() as libc::socklen_t;
    #[cfg(target_os = "macos")]
    const PEERPID_LEN: libc::socklen_t = size_of::<libc::pid_t>() as libc::socklen_t;

    /// Credentials captured by the kernel when this connection was established.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct PeerCredentials {
        pid: libc::pid_t,
        uid: libc::uid_t,
    }

    impl PeerCredentials {
        /// Peer process ID as seen by the kernel; not a process-liveness check.
        pub fn pid(&self) -> libc::pid_t {
            self.pid
        }

        /// Peer effective UID at connection time.
        pub fn uid(&self) -> libc::uid_t {
            self.uid
        }

        /// Compare with this process's current effective UID, not its real UID.
        /// A match does not authenticate a seat.
        pub fn is_same_user(&self) -> bool {
            self.uid == effective_uid()
        }
    }

    /// This process's effective UID: the one a socket serves and a peer is judged against.
    #[allow(unsafe_code)]
    pub fn effective_uid() -> libc::uid_t {
        // SAFETY: geteuid has no arguments or memory access through the caller, and cannot fail.
        unsafe { libc::geteuid() }
    }

    /// Read kernel peer credentials on a connected Unix stream (`SO_PEERCRED` on Linux,
    /// `getpeereid` + `LOCAL_PEERPID` on macOS). An error or incomplete record yields no
    /// credentials; callers must not substitute an identity.
    pub fn peer_credentials(stream: &UnixStream) -> io::Result<PeerCredentials> {
        read_peer_credentials(stream.as_fd())
    }

    #[cfg(target_os = "linux")]
    #[allow(unsafe_code)]
    fn read_peer_credentials(fd: BorrowedFd<'_>) -> io::Result<PeerCredentials> {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = UCRED_LEN;
        // SAFETY: the borrow keeps the descriptor open. Both pointers are valid
        // for the duration of the call, and len is the exact size of cred.
        let rc = unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        checked_credentials(cred, len)
    }

    #[cfg(target_os = "linux")]
    fn checked_credentials(cred: libc::ucred, len: libc::socklen_t) -> io::Result<PeerCredentials> {
        if len != UCRED_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected SO_PEERCRED record size",
            ));
        }
        Ok(PeerCredentials {
            pid: cred.pid,
            uid: cred.uid,
        })
    }

    #[cfg(target_os = "macos")]
    #[allow(unsafe_code)]
    fn read_peer_credentials(fd: BorrowedFd<'_>) -> io::Result<PeerCredentials> {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: the borrow keeps the descriptor open, and both output pointers refer to live
        // writable locals for the duration of the call.
        let rc = unsafe { libc::getpeereid(fd.as_raw_fd(), &mut uid, &mut gid) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut pid: libc::pid_t = 0;
        let mut len = PEERPID_LEN;
        // SAFETY: the borrow keeps the descriptor open. Both pointers are valid for the duration
        // of the call, and len is the exact size of pid.
        let rc = unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        checked_macos_credentials(pid, uid, len)
    }

    #[cfg(target_os = "macos")]
    fn checked_macos_credentials(
        pid: libc::pid_t,
        uid: libc::uid_t,
        len: libc::socklen_t,
    ) -> io::Result<PeerCredentials> {
        if len != PEERPID_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected LOCAL_PEERPID record size",
            ));
        }
        if pid <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected LOCAL_PEERPID value",
            ));
        }
        Ok(PeerCredentials { pid, uid })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn read_peer_credentials(_fd: BorrowedFd<'_>) -> io::Result<PeerCredentials> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "peer credentials unsupported on this unix target",
        ))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn connected_stream_reports_kernel_pid_and_effective_uid() {
            let (left, right) = UnixStream::pair().unwrap();
            let expected_uid = effective_uid();
            #[cfg(target_os = "linux")]
            {
                let status = std::fs::read_to_string("/proc/self/status").unwrap();
                let proc_uid: libc::uid_t = status
                    .lines()
                    .find_map(|line| line.strip_prefix("Uid:"))
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse()
                    .unwrap();
                assert_eq!(expected_uid, proc_uid);
            }
            for stream in [&left, &right] {
                let credentials = peer_credentials(stream).unwrap();
                assert_eq!(credentials.pid(), std::process::id() as libc::pid_t);
                assert_eq!(credentials.uid(), expected_uid);
                assert!(credentials.is_same_user());
            }
            let different_user = PeerCredentials {
                pid: 0,
                uid: expected_uid.wrapping_add(1),
            };
            assert!(!different_user.is_same_user());
        }

        #[test]
        fn propagates_getsockopt_error() {
            let file = std::fs::File::open("/dev/null").unwrap();
            let error = read_peer_credentials(file.as_fd()).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::ENOTSOCK));
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn rejects_short_or_wrong_sized_kernel_record() {
            for len in [0, UCRED_LEN - 1, UCRED_LEN + 1] {
                let cred = libc::ucred {
                    pid: 0,
                    uid: 0,
                    gid: 0,
                };
                assert_eq!(
                    checked_credentials(cred, len).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
            }
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn rejects_short_wrong_sized_or_non_positive_peer_pid() {
            for len in [0, PEERPID_LEN - 1, PEERPID_LEN + 1] {
                assert_eq!(
                    checked_macos_credentials(1, 501, len).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
            }
            for pid in [0, -1] {
                assert_eq!(
                    checked_macos_credentials(pid, 501, PEERPID_LEN)
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
            }
            let ok = checked_macos_credentials(42, 501, PEERPID_LEN).unwrap();
            assert_eq!(ok.pid(), 42);
            assert_eq!(ok.uid(), 501);
        }
    }
}
