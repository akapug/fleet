//! Shared primitives for Fleet's Rust crates. Protocol and policy stay with callers.
//!
//! Unsafe code is denied everywhere here. The exceptions are OS interfaces std does not wrap, such as `account`'s
//! passwd lookup, peer's SO_PEERCRED, `signals`' sigmask and sigwait, `wait`'s inotify, pidfd, eventfd and poll, and
//! `netlink`'s netlink socket (rtnetlink and the process events connector).
//! Each is allowed alone, on its own function or statement, and says why it is sound.

#![deny(unsafe_code)]

#[cfg(target_os = "linux")]
pub mod accept;
pub mod alloc;
#[cfg(target_os = "linux")]
pub mod account;
pub mod argv;
pub mod attribution;
#[cfg(target_os = "linux")]
pub mod checkpoint;
pub mod child;
pub mod claimsbook;
pub mod codexreset;
pub mod crypto;
pub mod duty;
pub mod fabhome;
/// A stat-keyed cache of whole and tail file reads: an unchanged file's second read moves 0 bytes.
#[cfg(target_os = "linux")]
pub mod filecache;
#[cfg(target_os = "linux")]
pub mod frame;
pub mod fs;
pub mod glob;
#[cfg(target_os = "linux")]
pub mod heap;
pub mod http;
#[cfg(target_os = "linux")]
pub mod isolation;
pub mod json;
/// gen3 fleetd/ledgerfile.py: one append-only, chain-sealed JSONL ledger (moved from fleetd-tasks, which re-exports it).
#[cfg(target_os = "linux")]
pub mod ledger;
#[cfg(target_os = "linux")]
pub mod ledger_resume;
pub mod lines;
#[cfg(test)]
#[path = "../tests/support/teeth.rs"]
mod teeth;
#[cfg(all(feature = "test-support", target_os = "linux"))]
#[path = "../tests/support/file_open.rs"]
#[doc(hidden)]
pub mod test_file_open;
#[cfg(target_os = "linux")]
pub mod managed_process;
#[cfg(target_os = "linux")]
pub mod netlink;
#[cfg(target_os = "linux")]
pub mod notary_receipt;
pub mod ownerwords;
pub mod panetyped;
#[cfg(target_os = "linux")]
pub mod proc;
pub mod proc_events;
pub mod pyjson;
pub mod regex;
pub mod revlist_cache;
pub mod routeread;
pub mod seat_exemption;
pub mod seat_name;
pub mod session_gate;
pub mod settings_until;
pub mod shell;
pub mod slhdsa;
pub mod text;
#[cfg(target_os = "linux")]
pub mod signals;
#[cfg(target_os = "linux")]
pub mod sockdiag;
pub mod stalled_lanes;
#[cfg(target_os = "linux")]
pub mod tail;
pub mod time;
pub mod transcript;
pub mod unit_census;
#[cfg(target_os = "linux")]
pub mod wait;

#[cfg(target_os = "linux")]
pub mod peer {
    //! Kernel transport provenance, separate from signed seat authentication.
    //! Gen3 reference at b0f0e5a84707: `rust/crates/fleetd-core/src/auth.rs`
    //! and `fleetd/server.py`.

    use std::io;
    use std::mem::size_of;
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
    use std::os::unix::net::UnixStream;

    const UCRED_LEN: libc::socklen_t = size_of::<libc::ucred>() as libc::socklen_t;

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

    /// Read SO_PEERCRED on a connected Unix stream. An error or incomplete
    /// record yields no credentials; callers must not substitute an identity.
    pub fn peer_credentials(stream: &UnixStream) -> io::Result<PeerCredentials> {
        read_peer_credentials(stream.as_fd())
    }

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

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn connected_stream_reports_kernel_pid_and_effective_uid() {
            let (left, right) = UnixStream::pair().unwrap();
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let effective_uid: libc::uid_t = status
                .lines()
                .find_map(|line| line.strip_prefix("Uid:"))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            for stream in [&left, &right] {
                let credentials = peer_credentials(stream).unwrap();
                assert_eq!(credentials.pid(), std::process::id() as libc::pid_t);
                assert_eq!(credentials.uid(), effective_uid);
                assert!(credentials.is_same_user());
            }
            let different_user = PeerCredentials {
                pid: 0,
                uid: effective_uid.wrapping_add(1),
            };
            assert!(!different_user.is_same_user());
        }

        #[test]
        fn propagates_getsockopt_error() {
            let file = std::fs::File::open("/dev/null").unwrap();
            let error = read_peer_credentials(file.as_fd()).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::ENOTSOCK));
        }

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
    }
}
