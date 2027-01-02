//! A netlink datagram socket, which std does not wrap: rtnetlink (`NETLINK_ROUTE`, the kernel's own address groups and
//! its address dump) and the process events connector (`NETLINK_CONNECTOR`, fleetd-bones' proc_events.rs). The caller owns the
//! protocol (message layout, groups, what a dump means); this file only opens, binds, sends and receives. Wait for a
//! datagram with `wait::readable` before `recv`, which blocks; the `nowait` receives never do.
//!
//! Netlink is Linux's: `AF_NETLINK`, `sockaddr_nl` and its protocols exist nowhere else. Off Linux every call says
//! `Unsupported` by name (`io::ErrorKind::Unsupported`, the answer the rest of this crate gives for an interface the
//! kernel does not carry); nothing opens, and no Darwin mechanism is invented for it.

use std::io;
use std::os::fd::RawFd;

#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// Whether a receive failed because the kernel dropped notifications the socket's queue could not hold (ENOBUFS): the
/// subscription is alive, and what it missed must be read again from a dump. Off Linux no receive ever fails this way.
pub fn is_overrun(e: &io::Error) -> bool {
    #[cfg(target_os = "linux")]
    {
        e.raw_os_error() == Some(libc::ENOBUFS)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = e;
        false
    }
}

/// One AF_NETLINK socket of one protocol.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct NetlinkSocket {
    fd: OwnedFd,
}

/// The rtnetlink socket this file began with (proxyaddr.rs).
pub type RouteSocket = NetlinkSocket;

#[cfg(target_os = "linux")]
impl NetlinkSocket {
    /// An rtnetlink (`NETLINK_ROUTE`) socket bound to the multicast `groups` (RTMGRP_* bits; 0 for a socket that only
    /// asks for a dump). Err where this process may not have one; nothing is held then.
    pub fn open(groups: u32) -> io::Result<NetlinkSocket> {
        Self::bound(libc::NETLINK_ROUTE, groups)
    }

    /// A socket bound to the kernel's connector (`NETLINK_CONNECTOR`) and its multicast `groups` (a CN_IDX_* index):
    /// the process events listener (fleetd-bones' `proc_events`) opens through this, so the protocol number stays
    /// here, where libc is. Err where this process may not have one; nothing is held then.
    pub fn bound_connector(groups: u32) -> io::Result<NetlinkSocket> {
        Self::bound(libc::NETLINK_CONNECTOR, groups)
    }

    /// A socket of netlink `protocol` bound to its multicast `groups` (for the connector, the CN_IDX_* index). Err
    /// where this process may not have one; nothing is held then.
    pub fn bound(protocol: libc::c_int, groups: u32) -> io::Result<NetlinkSocket> {
        // SAFETY: socket(2) takes three integers and returns a new descriptor or -1.
        #[allow(unsafe_code)]
        let raw = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, protocol) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the kernel just returned this descriptor to us and nothing else owns it.
        #[allow(unsafe_code)]
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: sockaddr_nl is plain integers; all-zero is a valid value (its private pad must be zero).
        #[allow(unsafe_code)]
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        addr.nl_groups = groups;
        let len = std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t;
        // SAFETY: a live sockaddr_nl of exactly `len` bytes, on our own descriptor.
        #[allow(unsafe_code)]
        let rc = unsafe { libc::bind(fd.as_raw_fd(), (&addr as *const libc::sockaddr_nl).cast(), len) };
        if rc < 0 {
            // The descriptor closes as `fd` drops: a refused bind holds nothing.
            return Err(io::Error::last_os_error());
        }
        Ok(NetlinkSocket { fd })
    }

    /// The port id the kernel gave this socket at bind (its `nl_pid`), the sender a request names.
    pub fn port(&self) -> io::Result<u32> {
        // SAFETY: as in `bound`: an all-zero sockaddr_nl is valid, and getsockname writes at most `len` bytes into it.
        #[allow(unsafe_code)]
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t;
        // SAFETY: a live sockaddr_nl and its length, on our own descriptor.
        #[allow(unsafe_code)]
        let rc = unsafe { libc::getsockname(self.fd.as_raw_fd(), (&mut addr as *mut libc::sockaddr_nl).cast(), &mut len) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(addr.nl_pid)
    }

    /// Ask the kernel for a receive queue of `bytes` (SO_RCVBUF; it may grant less, and doubles what it grants for its
    /// own bookkeeping). A queue that overruns says so as ENOBUFS (`is_overrun`).
    pub fn set_rcvbuf(&self, bytes: usize) -> io::Result<()> {
        let value = bytes.min(libc::c_int::MAX as usize) as libc::c_int;
        // SAFETY: a live c_int of the length passed, on our own descriptor.
        #[allow(unsafe_code)]
        let rc = unsafe {
            libc::setsockopt(
                self.fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&value as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn send(&self, data: &[u8]) -> io::Result<usize> {
        loop {
            // SAFETY: a live buffer of the length passed, on our own descriptor.
            #[allow(unsafe_code)]
            let n = unsafe { libc::send(self.fd.as_raw_fd(), data.as_ptr().cast(), data.len(), 0) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    /// One datagram into `buf`; it blocks until one arrives.
    pub fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.recv_flags(buf, 0)
    }

    /// Set `SO_RCVTIMEO` on this socket so a blocking receive times out rather than hanging forever.
    pub(crate) fn set_rcvtimeo(&self, timeout: libc::timeval) -> io::Result<()> {
        // SAFETY: SO_RCVTIMEO takes a live timeval of the exact size passed, on our own descriptor.
        #[allow(unsafe_code)]
        let rc = unsafe {
            libc::setsockopt(
                self.fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&timeout as *const libc::timeval).cast(),
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Read one datagram, blocking up to any configured receive timeout. Ignore unverified senders;
    /// report a truncated kernel datagram as InvalidData. The sender port comes from `recvmsg`.
    pub(crate) fn recv_kernel(&self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        self.recv_kernel_flags(buf, 0)
    }

    /// Read one queued datagram for the connector. Ignore unverified senders; report a truncated kernel datagram as
    /// InvalidData. The sender port comes from the socket address returned by `recvmsg`, not the message header.
    /// `pub`: the one reader outside this crate is fleetd-bones' `proc_events`, the connector's listener.
    pub fn recv_kernel_nowait(&self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        self.recv_kernel_flags(buf, libc::MSG_DONTWAIT)
    }

    fn recv_kernel_flags(&self, buf: &mut [u8], flags: libc::c_int) -> io::Result<Option<usize>> {
        loop {
            // SAFETY: sockaddr_nl has only integer fields; msghdr has integers and raw pointers, so zero is valid.
            #[allow(unsafe_code)]
            let (mut addr, mut msg): (libc::sockaddr_nl, libc::msghdr) = unsafe { std::mem::zeroed() };
            let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
            msg.msg_name = (&mut addr as *mut libc::sockaddr_nl).cast();
            msg.msg_namelen = SOCKADDR_NL_LEN;
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            // SAFETY: msg refers to one live writable iovec and a live address, each with its actual length.
            #[allow(unsafe_code)]
            let n = unsafe { libc::recvmsg(self.fd.as_raw_fd(), &mut msg, flags) };
            if n >= 0 {
                return kernel_datagram_len(
                    n as usize,
                    buf.len(),
                    msg.msg_namelen,
                    addr.nl_family,
                    addr.nl_pid,
                    msg.msg_flags,
                );
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    fn recv_flags(&self, buf: &mut [u8], flags: libc::c_int) -> io::Result<usize> {
        loop {
            // SAFETY: a live writable buffer of the length passed, on our own descriptor.
            #[allow(unsafe_code)]
            let n = unsafe { libc::recv(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), flags) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}

/// The descriptor a caller polls or closes belongs to the socket that opened it; there is none off Linux.
#[cfg(target_os = "linux")]
impl AsRawFd for NetlinkSocket {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// The answer a netlink call gives where there is no netlink: the mechanism the kernel does not carry, said by name
/// rather than guessed at (the same shape as `wait`, `managed_process` and `proc`'s Unsupported answers).
#[cfg(not(target_os = "linux"))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "netlink is Linux's (AF_NETLINK, sockaddr_nl); this host has no netlink socket",
    )
}

#[cfg(target_os = "linux")]
const SOCKADDR_NL_LEN: libc::socklen_t = std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t;

/// A netlink socket off Linux: never opened, and every method says why. It holds nothing, so nothing leaks and no
/// caller has to choose between this type and another.
#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
pub struct NetlinkSocket;

#[cfg(not(target_os = "linux"))]
impl NetlinkSocket {
    pub fn open(_groups: u32) -> io::Result<NetlinkSocket> {
        Err(unsupported())
    }

    pub fn bound(_protocol: libc::c_int, _groups: u32) -> io::Result<NetlinkSocket> {
        Err(unsupported())
    }

    pub fn port(&self) -> io::Result<u32> {
        Err(unsupported())
    }

    pub fn set_rcvbuf(&self, _bytes: usize) -> io::Result<()> {
        Err(unsupported())
    }

    pub fn send(&self, _data: &[u8]) -> io::Result<usize> {
        Err(unsupported())
    }

    pub fn recv(&self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(unsupported())
    }
}

#[cfg(not(target_os = "linux"))]
impl std::os::fd::AsRawFd for NetlinkSocket {
    /// A caller polls or closes the descriptor a socket opened; there is none here, and no caller reaches it
    /// (every method above answers `Unsupported` first).
    fn as_raw_fd(&self) -> RawFd {
        unreachable!("a netlink socket never opens off Linux, so it has no descriptor")
    }
}

#[cfg(target_os = "linux")]
fn kernel_datagram_len(
    n: usize,
    capacity: usize,
    addr_len: libc::socklen_t,
    family: libc::sa_family_t,
    port: u32,
    flags: libc::c_int,
) -> io::Result<Option<usize>> {
    if addr_len != SOCKADDR_NL_LEN || family != libc::AF_NETLINK as libc::sa_family_t || port != 0 {
        return Ok(None);
    }
    if flags & libc::MSG_TRUNC != 0 || n > capacity {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated kernel netlink datagram"));
    }
    Ok(Some(n))
}

/// Off Linux the answers are the crate's own Unsupported, by name, and the overrun test is false rather than a
/// wrong errno.
#[cfg(all(test, not(target_os = "linux")))]
mod tests {
    use super::*;

    #[test]
    fn every_netlink_call_names_the_missing_mechanism() {
        let kind = io::ErrorKind::Unsupported;
        assert_eq!(NetlinkSocket::open(0).unwrap_err().kind(), kind);
        assert_eq!(NetlinkSocket::bound(0, 0).unwrap_err().kind(), kind);
        let sock = NetlinkSocket;
        assert_eq!(sock.port().unwrap_err().kind(), kind);
        assert_eq!(sock.set_rcvbuf(1 << 16).unwrap_err().kind(), kind);
        assert_eq!(sock.send(b"x").unwrap_err().kind(), kind);
        assert_eq!(sock.recv(&mut [0u8; 8]).unwrap_err().kind(), kind);
        assert!(!is_overrun(&unsupported()));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn truncation_is_an_error_only_for_a_verified_kernel_sender() {
        let family = libc::AF_NETLINK as libc::sa_family_t;
        let trunc = libc::MSG_TRUNC;
        assert_eq!(kernel_datagram_len(76, 76, SOCKADDR_NL_LEN, family, 1, trunc).unwrap(), None);
        assert_eq!(kernel_datagram_len(76, 76, SOCKADDR_NL_LEN - 1, family, 0, trunc).unwrap(), None);
        assert_eq!(kernel_datagram_len(76, 76, SOCKADDR_NL_LEN, 0, 0, trunc).unwrap(), None);
        let kind = io::ErrorKind::InvalidData;
        assert_eq!(kernel_datagram_len(76, 76, SOCKADDR_NL_LEN, family, 0, trunc).unwrap_err().kind(), kind);
        assert_eq!(kernel_datagram_len(77, 76, SOCKADDR_NL_LEN, family, 0, 0).unwrap_err().kind(), kind);
    }
}
