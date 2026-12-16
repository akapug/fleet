//! A sock_diag (`NETLINK_SOCK_DIAG`) dump of this network namespace's listening unix sockets: the kernel's own accept
//! queue and backlog per named listener, which `/proc/net/unix` does not carry. Gen3 fleetd/bones/acceptq.py `listeners`.
//!
//! One request, one dump: `unix_diag_req` with `states = 1 << TCP_LISTEN` and `show = UDIAG_SHOW_NAME | UDIAG_SHOW_RQLEN`,
//! answered by `unix_diag_msg` rows whose `UNIX_DIAG_NAME` and `UNIX_DIAG_RQLEN` attributes this parses. The socket is
//! never opened and nothing is sent to any listener: the read cannot be answered by the process it judges.

use std::collections::BTreeMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

// linux/sock_diag.h, linux/unix_diag.h, linux/netlink.h (the same constants gen3 acceptq.py packs).
const NETLINK_SOCK_DIAG: libc::c_int = 4;
const SOCK_DIAG_BY_FAMILY: u16 = 20;
const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_DUMP: u16 = 0x300;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const UDIAG_SHOW_NAME: u32 = 0x01;
const UDIAG_SHOW_RQLEN: u32 = 0x10;
const UNIX_DIAG_NAME: u16 = 0;
const UNIX_DIAG_RQLEN: u16 = 4;
const TCP_LISTEN: u32 = 10;
const AF_UNIX: u8 = 1;

/// One dump's answer timeout: a dump the kernel does not finish in this is no reading, never a hang (gen3's 1.0 s per recv).
const RECV_TIMEOUT: libc::timeval = libc::timeval { tv_sec: 2, tv_usec: 0 };

/// {socket path: (inode, accept queue, backlog)} of every listening unix socket on this host's network namespace that has
/// a path. An abstract name (a leading NUL) has no path and is not a row. Err where the kernel will not answer.
pub fn unix_listeners() -> io::Result<BTreeMap<String, (u64, u64, u64)>> {
    // SAFETY: socket(2) takes three integers and returns a new descriptor or -1.
    #[allow(unsafe_code)]
    let raw = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, NETLINK_SOCK_DIAG) };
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
    let len = std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t;
    // SAFETY: a live sockaddr_nl of exactly `len` bytes, on our own descriptor.
    #[allow(unsafe_code)]
    let rc = unsafe { libc::bind(fd.as_raw_fd(), (&addr as *const libc::sockaddr_nl).cast(), len) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: SO_RCVTIMEO takes a timeval; a const one is a valid value.
    #[allow(unsafe_code)]
    let rc = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&RECV_TIMEOUT as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    let request = request();
    send_all(fd.as_raw_fd(), &request)?;
    let mut out = BTreeMap::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        // SAFETY: a live writable buffer of the length passed, on our own descriptor.
        #[allow(unsafe_code)]
        let n = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "sock_diag: the dump ended with no NLMSG_DONE"));
        }
        let data = &buf[..n as usize];
        let mut at = 0usize;
        while at + 16 <= data.len() {
            let length = u32::from_ne_bytes(data[at..at + 4].try_into().unwrap()) as usize;
            if length < 16 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("sock_diag: a message of {length} bytes")));
            }
            let kind = u16::from_ne_bytes(data[at + 4..at + 6].try_into().unwrap());
            if kind == NLMSG_DONE {
                return Ok(out);
            }
            if kind == NLMSG_ERROR {
                let code = i32::from_ne_bytes(data[at + 16..at + 20].try_into().unwrap());
                return Err(io::Error::from_raw_os_error(-code));
            }
            row(data, at + 16, at + length, &mut out)?;
            at += (length + 3) & !3;
        }
    }
}

/// The dump request: nlmsghdr(40) + unix_diag_req(24), gen3 acceptq.py `listeners`'s bytes.
fn request() -> Vec<u8> {
    let mut out = Vec::with_capacity(40);
    out.extend_from_slice(&40u32.to_ne_bytes()); // nlmsg_len
    out.extend_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes()); // nlmsg_type
    out.extend_from_slice(&(NLM_F_REQUEST | NLM_F_DUMP).to_ne_bytes()); // nlmsg_flags
    out.extend_from_slice(&1u32.to_ne_bytes()); // nlmsg_seq
    out.extend_from_slice(&0u32.to_ne_bytes()); // nlmsg_pid
    out.push(AF_UNIX); // sdiag_family
    out.push(0); // sdiag_protocol
    out.extend_from_slice(&0u16.to_ne_bytes()); // pad
    out.extend_from_slice(&((1u32 << TCP_LISTEN).to_ne_bytes())); // states: TCP_LISTEN
    out.extend_from_slice(&0u32.to_ne_bytes()); // ino: every socket
    out.extend_from_slice(&(UDIAG_SHOW_NAME | UDIAG_SHOW_RQLEN).to_ne_bytes()); // show
    out.extend_from_slice(&0u32.to_ne_bytes()); // cookie[0]
    out.extend_from_slice(&0u32.to_ne_bytes()); // cookie[1]
    out
}

fn send_all(fd: std::os::fd::RawFd, data: &[u8]) -> io::Result<()> {
    let mut sent = 0usize;
    while sent < data.len() {
        // SAFETY: a live buffer of the remaining length, on our own descriptor.
        #[allow(unsafe_code)]
        let n = unsafe { libc::send(fd, data[sent..].as_ptr().cast(), data.len() - sent, 0) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
            continue;
        }
        sent += n as usize;
    }
    Ok(())
}

/// One `unix_diag_msg` + attributes into `out`, gen3 acceptq.py `_row`: a TCP_LISTEN row with a path name and a
/// UNIX_DIAG_RQLEN attribute.
fn row(data: &[u8], start: usize, end: usize, out: &mut BTreeMap<String, (u64, u64, u64)>) -> io::Result<()> {
    if start + 16 > end {
        return Ok(());
    }
    let state = data[start + 2];
    if state != TCP_LISTEN as u8 {
        return Ok(());
    }
    let inode = u32::from_ne_bytes(data[start + 4..start + 8].try_into().unwrap()) as u64;
    let mut at = start + 16;
    let mut name: Option<&[u8]> = None;
    let mut rqlen: Option<(u64, u64)> = None;
    while at + 4 <= end {
        let length = u16::from_ne_bytes(data[at..at + 2].try_into().unwrap()) as usize;
        if length < 4 {
            break;
        }
        let kind = u16::from_ne_bytes(data[at + 2..at + 4].try_into().unwrap());
        let value = &data[at + 4..at + length.min(end - at)];
        if kind == UNIX_DIAG_NAME {
            // An abstract name has no path: its first byte is NUL, so its first segment is empty.
            name = value.split(|&b| b == 0).next().filter(|n| !n.is_empty());
        } else if kind == UNIX_DIAG_RQLEN && value.len() >= 8 {
            let r = u32::from_ne_bytes(value[0..4].try_into().unwrap()) as u64;
            let w = u32::from_ne_bytes(value[4..8].try_into().unwrap()) as u64;
            rqlen = Some((r, w));
        }
        at += (length + 3) & !3;
    }
    if let (Some(name), Some((queue, max))) = (name, rqlen) {
        if let Ok(path) = std::str::from_utf8(name) {
            out.insert(path.to_owned(), (inode, queue, max));
        }
    }
    Ok(())
}
