//! A sock_diag (`NETLINK_SOCK_DIAG`) dump of this network namespace's listening unix sockets: the kernel's own accept queue and backlog per named listener, which `/proc/net/unix` does not carry.
//!
//! One request, one dump: `unix_diag_req` with `states = 1 << TCP_LISTEN` and `show = UDIAG_SHOW_NAME | UDIAG_SHOW_RQLEN`,
//! answered by `unix_diag_msg` rows whose `UNIX_DIAG_NAME` and `UNIX_DIAG_RQLEN` attributes this parses. The socket is
//! never opened and nothing is sent to any listener: the read cannot be answered by the process it judges.
//!
//! sock_diag is Linux's (`NETLINK_SOCK_DIAG`, `unix_diag_req`). Off Linux the dump answers `Unsupported` by name and
//! carries no row, which is what the reader degrades on; no Darwin mechanism is invented for it. A Linux kernel whose
//! `unix_diag` handler never registered (built without `CONFIG_UNIX_DIAG`, or the module will not load) answers the
//! kernel's -ENOENT the same `Unsupported` way: the mechanism the kernel does not carry, said by name.

use std::collections::BTreeMap;
use std::io;

#[cfg(target_os = "linux")]
const NETLINK_SOCK_DIAG: libc::c_int = 4;
#[cfg(target_os = "linux")]
const SOCK_DIAG_BY_FAMILY: u16 = 20;
#[cfg(target_os = "linux")]
const NLM_F_REQUEST: u16 = 0x1;
#[cfg(target_os = "linux")]
const NLM_F_DUMP: u16 = 0x300;
#[cfg(target_os = "linux")]
const NLMSG_NOOP: u16 = 1;
#[cfg(target_os = "linux")]
const NLMSG_ERROR: u16 = 2;
#[cfg(target_os = "linux")]
const NLMSG_DONE: u16 = 3;
#[cfg(target_os = "linux")]
const NLMSG_OVERRUN: u16 = 4;
#[cfg(target_os = "linux")]
const NLMSG_HDR: usize = 16;
#[cfg(target_os = "linux")]
const UNIX_DIAG_MSG_LEN: usize = 16;
#[cfg(target_os = "linux")]
const NLA_HDR: usize = 4;
#[cfg(target_os = "linux")]
const UDIAG_SHOW_NAME: u32 = 0x01;
#[cfg(target_os = "linux")]
const UDIAG_SHOW_RQLEN: u32 = 0x10;
#[cfg(target_os = "linux")]
const UNIX_DIAG_NAME: u16 = 0;
#[cfg(target_os = "linux")]
const UNIX_DIAG_RQLEN: u16 = 4;
#[cfg(target_os = "linux")]
const TCP_LISTEN: u32 = 10;
#[cfg(target_os = "linux")]
const AF_UNIX: u8 = 1;
/// Cap on ignored non-kernel datagrams in one dump so spoofed packets cannot livelock the reader.
#[cfg(target_os = "linux")]
const MAX_IGNORED_DATAGRAMS: usize = 64;

#[cfg(target_os = "linux")]
const RECV_TIMEOUT: libc::timeval = libc::timeval { tv_sec: 2, tv_usec: 0 };

/// {socket path: (inode, accept queue, backlog)} of every listening unix socket on this host's network namespace that has
/// a path. An abstract name (a leading NUL) has no path and is not a row. Err where the kernel will not answer, and off
/// Linux everywhere: there is no sock_diag to ask, so the answer says so by name.
#[cfg(target_os = "linux")]
pub fn unix_listeners() -> io::Result<BTreeMap<String, (u64, u64, u64)>> {
    let sock = crate::netlink::NetlinkSocket::bound(NETLINK_SOCK_DIAG, 0)?;
    sock.set_rcvtimeo(RECV_TIMEOUT)?;
    let request = request();
    send_all(&sock, &request)?;
    let mut out = BTreeMap::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut ignored = 0usize;
    loop {
        match sock.recv_kernel(&mut buf)? {
            None => {
                ignored += 1;
                if ignored >= MAX_IGNORED_DATAGRAMS {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "sock_diag: too many non-kernel netlink datagrams",
                    ));
                }
            }
            Some(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "sock_diag: the dump ended with no NLMSG_DONE",
                ));
            }
            Some(n) => {
                if parse_datagram(&buf[..n], &mut out)? {
                    return Ok(out);
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(*data.get(at..)?.first_chunk()?))
}

#[cfg(target_os = "linux")]
fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(*data.get(at..)?.first_chunk()?))
}

#[cfg(target_os = "linux")]
fn i32_at(data: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_ne_bytes(*data.get(at..)?.first_chunk()?))
}

#[cfg(target_os = "linux")]
/// Decode one kernel netlink datagram into `out`. Returns `Ok(true)` once `NLMSG_DONE` ends the dump,
/// `Ok(false)` when more datagrams remain, or `Err` on a netlink error or malformed frame boundary.
fn parse_datagram(mut data: &[u8], out: &mut BTreeMap<String, (u64, u64, u64)>) -> io::Result<bool> {
    while !data.is_empty() {
        if data.len() < NLMSG_HDR {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("sock_diag: truncated netlink header ({} bytes)", data.len()),
            ));
        }
        let Some(length) = u32_at(data, 0).map(|n| n as usize) else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "sock_diag: truncated netlink header"));
        };
        if length < NLMSG_HDR {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("sock_diag: a message of {length} bytes"),
            ));
        }
        let Some((frame, rest)) = data.split_at_checked(length) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("sock_diag: message length {length} exceeds datagram tail ({} bytes)", data.len()),
            ));
        };
        let Some(kind) = u16_at(frame, 4) else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "sock_diag: truncated netlink header"));
        };
        if kind == NLMSG_DONE {
            return Ok(true);
        }
        if kind == NLMSG_OVERRUN {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "sock_diag: netlink overrun"));
        }
        if kind == NLMSG_ERROR {
            let Some(code) = i32_at(frame, NLMSG_HDR) else {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "sock_diag: truncated NLMSG_ERROR"));
            };
            if code != 0 {
                return match code.checked_neg() {
                    // -ENOENT is the kernel's "no diag handler for this family" answer (net/core/sock_diag.c
                    // __sock_diag_cmd: sock_diag_handlers[family] is NULL after sock_load_diag_module), i.e. a
                    // kernel with no registered unix_diag. The crate's standing answer for an absent kernel
                    // feature is ErrorKind::Unsupported — the same one the off-Linux unix_listeners gives.
                    Some(libc::ENOENT) => Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "sock_diag: this kernel has no AF_UNIX diag handler (unix_diag absent or not loadable)",
                    )),
                    Some(errno) if errno > 0 => Err(io::Error::from_raw_os_error(errno)),
                    _ => Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("sock_diag: invalid NLMSG_ERROR code {code}"),
                    )),
                };
            }
        } else if kind != NLMSG_NOOP {
            row(frame, NLMSG_HDR, frame.len(), out)?;
        }
        if rest.is_empty() {
            break;
        }
        let pad = (4 - length % 4) % 4;
        let Some(next) = rest.get(pad..) else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "sock_diag: truncated netlink padding"));
        };
        data = next;
    }
    Ok(false)
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
fn send_all(sock: &crate::netlink::NetlinkSocket, data: &[u8]) -> io::Result<()> {
    let mut sent = 0usize;
    while sent < data.len() {
        let n = sock.send(&data[sent..])?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "sock_diag: zero-byte netlink send"));
        }
        sent += n;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn row(data: &[u8], start: usize, end: usize, out: &mut BTreeMap<String, (u64, u64, u64)>) -> io::Result<()> {
    let Some(body) = data.get(start..end) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("sock_diag: message slice {start}..{end} out of bounds ({} bytes)", data.len()),
        ));
    };
    let Some((head, mut attrs)) = body.split_at_checked(UNIX_DIAG_MSG_LEN) else {
        return Ok(());
    };
    let state = head[2];
    if state != TCP_LISTEN as u8 {
        return Ok(());
    }
    let Some(inode) = u32_at(head, 4).map(u64::from) else {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "sock_diag: truncated unix_diag_msg"));
    };
    let mut name: Option<&[u8]> = None;
    let mut rqlen: Option<(u64, u64)> = None;
    while !attrs.is_empty() {
        let [l0, l1, k0, k1, ..] = *attrs else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "sock_diag: truncated netlink attribute header",
            ));
        };
        let length = usize::from(u16::from_ne_bytes([l0, l1]));
        let kind = u16::from_ne_bytes([k0, k1]);
        if length < NLA_HDR {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("sock_diag: netlink attribute of {length} bytes"),
            ));
        }
        let Some((attr, rest)) = attrs.split_at_checked(length) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("sock_diag: netlink attribute length {length} exceeds remaining {} bytes", attrs.len()),
            ));
        };
        let value = &attr[NLA_HDR..];
        if kind == UNIX_DIAG_NAME {
            // An abstract name has no path: its first byte is NUL, so its first segment is empty.
            name = value.split(|&b| b == 0).next().filter(|n| !n.is_empty());
        } else if kind == UNIX_DIAG_RQLEN {
            if let (Some(r), Some(w)) = (u32_at(value, 0), u32_at(value, 4)) {
                rqlen = Some((u64::from(r), u64::from(w)));
            }
        }
        if rest.is_empty() {
            break;
        }
        let pad = (4 - length % 4) % 4;
        let Some(next) = rest.get(pad..) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "sock_diag: truncated netlink attribute padding",
            ));
        };
        attrs = next;
    }
    if let (Some(name), Some((queue, max))) = (name, rqlen) {
        if let Ok(path) = std::str::from_utf8(name) {
            out.insert(path.to_owned(), (inode, queue, max));
        }
    }
    Ok(())
}

/// The answer where there is no sock_diag: the mechanism the kernel does not carry, said by name (`ErrorKind::
/// Unsupported` is this crate's standing answer for an interface it does not have).
#[cfg(not(target_os = "linux"))]
pub fn unix_listeners() -> io::Result<BTreeMap<String, (u64, u64, u64)>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "sock_diag is Linux's (NETLINK_SOCK_DIAG, unix_diag_req); this host has no sock_diag dump",
    ))
}

/// Off Linux `unix_listeners` answers Unsupported by name rather than returning an empty map or wrong errno.
#[cfg(all(test, not(target_os = "linux")))]
mod tests {
    use super::*;

    #[test]
    fn the_dump_names_the_missing_mechanism() {
        let e = unix_listeners().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod hardening_tests {
    use super::*;
    use crate::crypto::{hex_encode, random_bytes};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;

    fn unix_diag_head(state: u8, inode: u32) -> Vec<u8> {
        let mut msg = vec![0u8; 16];
        msg[0] = AF_UNIX;
        msg[2] = state;
        msg[4..8].copy_from_slice(&inode.to_ne_bytes());
        msg
    }

    fn push_nlattr(buf: &mut Vec<u8>, kind: u16, value: &[u8]) {
        let len = (4 + value.len()) as u16;
        buf.extend_from_slice(&len.to_ne_bytes());
        buf.extend_from_slice(&kind.to_ne_bytes());
        buf.extend_from_slice(value);
        let pad = (4 - (len as usize % 4)) % 4;
        buf.resize(buf.len() + pad, 0);
    }

    fn nlmsg(kind: u16, payload: &[u8]) -> Vec<u8> {
        let len = (NLMSG_HDR + payload.len()) as u32;
        let mut frame = Vec::with_capacity(NLMSG_HDR + payload.len());
        frame.extend_from_slice(&len.to_ne_bytes());
        frame.extend_from_slice(&kind.to_ne_bytes());
        frame.extend_from_slice(&0u16.to_ne_bytes());
        frame.extend_from_slice(&1u32.to_ne_bytes());
        frame.extend_from_slice(&0u32.to_ne_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    fn push_nlmsg(buf: &mut Vec<u8>, frame: &[u8]) {
        buf.extend_from_slice(frame);
        let pad = (4 - (frame.len() % 4)) % 4;
        buf.resize(buf.len() + pad, 0);
    }

    #[test]
    fn row_rejects_end_past_buffer_without_panicking() {
        let msg = unix_diag_head(TCP_LISTEN as u8, 42);
        let mut out = BTreeMap::new();
        let err = row(&msg, 0, msg.len() + 32, &mut out)
            .expect_err("end beyond data.len() must return InvalidData rather than panicking");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(out.is_empty());
    }

    #[test]
    fn row_rejects_start_overflow_without_panicking() {
        let msg = [0u8; 32];
        let mut out = BTreeMap::new();
        let err = row(&msg, usize::MAX - 4, usize::MAX, &mut out)
            .expect_err("out-of-range start near usize::MAX must return InvalidData rather than panicking");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(out.is_empty());
    }

    #[test]
    fn row_rejects_truncated_attribute_instead_of_inserting_partial_path() {
        let mut msg = unix_diag_head(TCP_LISTEN as u8, 99);
        let mut rqlen = Vec::with_capacity(8);
        rqlen.extend_from_slice(&1u32.to_ne_bytes());
        rqlen.extend_from_slice(&128u32.to_ne_bytes());
        push_nlattr(&mut msg, UNIX_DIAG_RQLEN, &rqlen);
        // Declare a 24-byte UNIX_DIAG_NAME attribute but only provide 6 bytes of payload (10 bytes total).
        msg.extend_from_slice(&24u16.to_ne_bytes());
        msg.extend_from_slice(&UNIX_DIAG_NAME.to_ne_bytes());
        msg.extend_from_slice(b"/var/sock/s");

        let mut out = BTreeMap::new();
        let err = row(&msg, 0, msg.len(), &mut out)
            .expect_err("truncated attribute must fail closed instead of recording a partial path");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(out.is_empty());
    }

    #[test]
    fn row_rejects_malformed_short_attribute_length() {
        let mut msg = unix_diag_head(TCP_LISTEN as u8, 77);
        let mut rqlen = Vec::with_capacity(8);
        rqlen.extend_from_slice(&2u32.to_ne_bytes());
        rqlen.extend_from_slice(&64u32.to_ne_bytes());
        push_nlattr(&mut msg, UNIX_DIAG_RQLEN, &rqlen);
        push_nlattr(&mut msg, UNIX_DIAG_NAME, b"/var/sock/ok.sock\0");
        // Append a malformed attribute claiming length 2 (< 4-byte header).
        msg.extend_from_slice(&2u16.to_ne_bytes());
        msg.extend_from_slice(&0u16.to_ne_bytes());

        let mut out = BTreeMap::new();
        let err = row(&msg, 0, msg.len(), &mut out)
            .expect_err("malformed attribute length < 4 must return InvalidData");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(out.is_empty());
    }

    #[test]
    fn parse_datagram_rejects_truncated_nlmsg_length_and_trailing_header() {
        let mut out = BTreeMap::new();
        // Header claims 64 bytes in a 20-byte datagram.
        let mut oversized = nlmsg(SOCK_DIAG_BY_FAMILY, &[0u8; 4]);
        oversized[0..4].copy_from_slice(&64u32.to_ne_bytes());
        let err = parse_datagram(&oversized, &mut out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Header claims length 12 (< 16-byte nlmsghdr).
        let mut too_short = nlmsg(SOCK_DIAG_BY_FAMILY, &[]);
        too_short[0..4].copy_from_slice(&12u32.to_ne_bytes());
        let err = parse_datagram(&too_short, &mut out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Trailing truncated header (< 16 bytes) after a valid NOOP frame.
        let mut trailing = nlmsg(NLMSG_NOOP, &[]);
        trailing.extend_from_slice(&[0u8; 8]);
        let err = parse_datagram(&trailing, &mut out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Unaligned message followed by incomplete padding bytes.
        let mut bad_pad = nlmsg(NLMSG_NOOP, &[1u8]);
        bad_pad.push(0); // needs 3 pad bytes to align 17 -> 20, only 1 present.
        let err = parse_datagram(&bad_pad, &mut out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(out.is_empty());
    }

    #[test]
    fn parse_datagram_handles_nlmsg_error_bounds_and_overflow_safely() {
        let mut out = BTreeMap::new();

        // Short NLMSG_ERROR (16 bytes, missing the 4-byte error code) must fail cleanly.
        let short_err = nlmsg(NLMSG_ERROR, &[]);
        let err = parse_datagram(&short_err, &mut out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // NLMSG_ERROR with i32::MIN must not panic on negation.
        let min_err = nlmsg(NLMSG_ERROR, &i32::MIN.to_ne_bytes());
        let err = parse_datagram(&min_err, &mut out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Positive error code is invalid netlink framing.
        let pos_err = nlmsg(NLMSG_ERROR, &5i32.to_ne_bytes());
        let err = parse_datagram(&pos_err, &mut out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Negative OS errno maps to its OS error.
        let eacces = nlmsg(NLMSG_ERROR, &(-libc::EACCES).to_ne_bytes());
        let err = parse_datagram(&eacces, &mut out).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EACCES));

        // Netlink ACK (code == 0) is skipped cleanly before NLMSG_DONE.
        let mut ack_then_done = Vec::new();
        push_nlmsg(&mut ack_then_done, &nlmsg(NLMSG_ERROR, &0i32.to_ne_bytes()));
        push_nlmsg(&mut ack_then_done, &nlmsg(NLMSG_DONE, &[]));
        assert!(parse_datagram(&ack_then_done, &mut out).unwrap());
    }

    #[test]
    fn parse_datagram_skips_noop_rejects_overrun_and_decodes_padded_rows() {
        let mut body = unix_diag_head(TCP_LISTEN as u8, 12345);
        let mut rqlen = Vec::with_capacity(8);
        rqlen.extend_from_slice(&3u32.to_ne_bytes());
        rqlen.extend_from_slice(&64u32.to_ne_bytes());
        push_nlattr(&mut body, UNIX_DIAG_RQLEN, &rqlen);
        // Path length 7 + NUL = 8 -> attribute len 12 (aligned), followed by an unaligned path row.
        push_nlattr(&mut body, UNIX_DIAG_NAME, b"/var/sock/a\0");

        let mut abstract_body = unix_diag_head(TCP_LISTEN as u8, 54321);
        push_nlattr(&mut abstract_body, UNIX_DIAG_RQLEN, &rqlen);
        push_nlattr(&mut abstract_body, UNIX_DIAG_NAME, b"\0abstract");

        let mut datagram = Vec::new();
        push_nlmsg(&mut datagram, &nlmsg(NLMSG_NOOP, &[0xaa]));
        push_nlmsg(&mut datagram, &nlmsg(SOCK_DIAG_BY_FAMILY, &body));
        push_nlmsg(&mut datagram, &nlmsg(SOCK_DIAG_BY_FAMILY, &abstract_body));
        push_nlmsg(&mut datagram, &nlmsg(NLMSG_DONE, &[]));

        let mut out = BTreeMap::new();
        assert!(parse_datagram(&datagram, &mut out).unwrap());
        assert_eq!(out.len(), 1);
        assert_eq!(out.get("/var/sock/a"), Some(&(12345, 3, 64)));

        let overrun = nlmsg(NLMSG_OVERRUN, &[]);
        let err = parse_datagram(&overrun, &mut out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn unix_listeners_reads_live_kernel_dump_for_bound_socket() {
        struct CleanDir(PathBuf);
        impl Drop for CleanDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let suffix = hex_encode(&random_bytes::<8>().unwrap());
        let dir = CleanDir(std::env::temp_dir().join(format!("sd-{suffix}")));
        std::fs::create_dir(&dir.0).unwrap();
        let sock_path = dir.0.join("l.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let _c1 = UnixStream::connect(&sock_path).unwrap();
        let _c2 = UnixStream::connect(&sock_path).unwrap();

        let table = match unix_listeners() {
            Ok(table) => table,
            // A kernel with no AF_UNIX diag handler answers Unsupported by name (the kernel's -ENOENT, mapped in
            // parse_datagram), the same answer the off-Linux read gives: the live tooth skips there, as
            // child.rs's live systemd-run tooth skips with no user bus.
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                eprintln!("skipping live sock_diag tooth: {e}");
                return;
            }
            Err(e) => panic!("sock_diag dump answers on Linux: {e}"),
        };
        let key = sock_path.to_string_lossy();
        let (_inode, queue, max) = table
            .get(key.as_ref())
            .copied()
            .unwrap_or_else(|| panic!("sock_diag missing live listener {key}: {table:?}"));
        assert_eq!(queue, 2);
        assert!(max >= 2);
        drop(listener);
    }
}
