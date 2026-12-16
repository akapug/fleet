//! The kernel's fork stream: the process events connector (netlink `NETLINK_CONNECTOR`, `CN_IDX_PROC`), which hands a
//! listener one FORK event per task created (threads included) with its parent's pid and tgid, one EXEC per exec and
//! one EXIT per task gone. A reader of /proc sees only what is still there when it looks; this stream names every
//! birth's parent even when the child lived a millisecond (gen3 76fc9ae2e988, fleetd/bones/births.py `listen`).
//!
//! Unprivileged since Linux 6.6 (read live on the gen5 hub 12-12 as uid 1000, kernel 7.0: FORK, EXEC and EXIT arrived); an
//! older kernel refuses the subscribe without CAP_NET_ADMIN or ignores its event filter, and a listener in a pid namespace
//! of its own hears nothing of the host. The caller says so; this file only subscribes, drains and decodes.
//!
//! `decode` is pure, so a recorded datagram is a test fixture; `ForkStream` owns the socket and unsubscribes on drop.

/// One decoded event. Pids are the kernel's (the host's pid namespace); a thread's `pid` is its tid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcEvent {
    /// A task created. The parent fields name the kernel's `real_parent`, not necessarily the creating thread
    /// (`CLONE_PARENT` and `CLONE_THREAD` can inherit a parent). `child_pid != child_tgid` is a thread.
    Fork { parent_pid: u32, parent_tgid: u32, child_pid: u32, child_tgid: u32 },
    /// A task exec'd.
    Exec { pid: u32, tgid: u32 },
    /// A task gone, with the parent it was reaped by (or the process a thread belonged to).
    Exit { pid: u32, tgid: u32, parent_pid: u32, parent_tgid: u32 },
}

/// The connector's index and value for process events (linux/connector.h).
const CN_IDX_PROC: u32 = 1;
const CN_VAL_PROC: u32 = 1;
/// `enum proc_cn_mcast_op`.
#[cfg(any(target_os = "linux", test))]
const MCAST_LISTEN: u32 = 1;
#[cfg(target_os = "linux")]
const MCAST_IGNORE: u32 = 2;
/// `enum what` (linux/cn_proc.h) for the three events this stream asks for.
const EV_FORK: u32 = 0x0000_0001;
const EV_EXEC: u32 = 0x0000_0002;
const EV_EXIT: u32 = 0x8000_0000;
/// The events a listener asks the kernel to send it (Linux 6.6+ filters per socket; an exit, comm or uid event this
/// does not name never costs a receive).
#[cfg(any(target_os = "linux", test))]
const WANTED: u32 = EV_FORK | EV_EXEC | EV_EXIT;
const NLMSG_DONE: u16 = 3;
const NLMSG_HDR: usize = 16;
const CN_MSG: usize = 20;
/// `struct proc_event`'s head: what (u32), cpu (u32), timestamp_ns (u64); the event's body follows.
const EV_HEAD: usize = 16;

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(*data.get(at..)?.first_chunk()?))
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(*data.get(at..)?.first_chunk()?))
}

/// The FORK, EXEC and EXIT events in one datagram from the connector. Non-events and malformed frames with a valid
/// outer boundary are skipped. If that boundary is invalid, no next frame can be located reliably.
pub fn decode(mut data: &[u8]) -> Vec<ProcEvent> {
    let mut out = Vec::new();
    while let Some(len) = u32_at(data, 0).map(|len| len as usize) {
        if len < NLMSG_HDR {
            break;
        }
        let Some((frame, rest)) = data.split_at_checked(len) else { break };
        out.extend(decode_frame(frame));
        // Netlink pads between frames to four bytes. Check the small padding against the remaining slice, not len.
        let Some(next) = rest.get((4 - len % 4) % 4..) else { break };
        data = next;
    }
    out
}

fn decode_frame(frame: &[u8]) -> Option<ProcEvent> {
    if u16_at(frame, 4)? != NLMSG_DONE {
        return None;
    }
    let connector = frame.get(NLMSG_HDR..)?;
    if u32_at(connector, 0)? != CN_IDX_PROC || u32_at(connector, 4)? != CN_VAL_PROC {
        return None;
    }
    // A process connector message contains exactly one payload; its length excludes netlink frame padding.
    let payload = connector.get(CN_MSG..)?;
    if usize::from(u16_at(connector, 16)?) != payload.len() {
        return None;
    }
    let body = payload.get(EV_HEAD..)?;
    let word = |i: usize| u32_at(body, 4 * i);
    match u32_at(payload, 0)? {
        EV_FORK => {
            Some(ProcEvent::Fork { parent_pid: word(0)?, parent_tgid: word(1)?, child_pid: word(2)?, child_tgid: word(3)? })
        }
        EV_EXEC => Some(ProcEvent::Exec { pid: word(0)?, tgid: word(1)? }),
        // exit_code and exit_signal sit between the task and its parent.
        EV_EXIT => Some(ProcEvent::Exit { pid: word(0)?, tgid: word(1)?, parent_pid: word(4)?, parent_tgid: word(5)? }),
        _ => None,
    }
}

/// The subscribe (or unsubscribe) message: an nlmsghdr, a cn_msg to the process connector and its `struct proc_input`
/// (the op and the events wanted).
#[cfg(any(target_os = "linux", test))]
fn mcast_request(op: u32, events: u32, port: u32) -> Vec<u8> {
    let payload = 8usize;
    let total = NLMSG_HDR + CN_MSG + payload;
    let mut msg = Vec::with_capacity(total);
    msg.extend_from_slice(&(total as u32).to_ne_bytes());
    msg.extend_from_slice(&NLMSG_DONE.to_ne_bytes());
    msg.extend_from_slice(&0u16.to_ne_bytes());
    msg.extend_from_slice(&0u32.to_ne_bytes());
    msg.extend_from_slice(&port.to_ne_bytes());
    for word in [CN_IDX_PROC, CN_VAL_PROC, 0, 0] {
        msg.extend_from_slice(&word.to_ne_bytes());
    }
    msg.extend_from_slice(&(payload as u16).to_ne_bytes());
    msg.extend_from_slice(&0u16.to_ne_bytes());
    msg.extend_from_slice(&op.to_ne_bytes());
    msg.extend_from_slice(&events.to_ne_bytes());
    msg
}

/// One subscription to the fork stream. Drop unsubscribes and closes it.
#[cfg(target_os = "linux")]
pub struct ForkStream {
    sock: crate::netlink::NetlinkSocket,
    port: u32,
    buf: Vec<u8>,
}

/// The most datagrams one `drain` reads: a storm faster than the reader still returns to its caller, whose budget rules.
#[cfg(target_os = "linux")]
const DRAIN_MAX: usize = 8192;

#[cfg(target_os = "linux")]
impl ForkStream {
    /// Subscribe, asking for a receive queue of `rcvbuf` bytes (the kernel queues events between two drains). Err when
    /// the connector does not open or refuses the subscribe (a kernel before 6.6 without CAP_NET_ADMIN, a sandbox that
    /// refuses AF_NETLINK); nothing is held then.
    pub fn open(rcvbuf: usize) -> std::io::Result<ForkStream> {
        let sock = crate::netlink::NetlinkSocket::bound(libc::NETLINK_CONNECTOR, CN_IDX_PROC)?;
        // The default queue still works: an overrun says so as a lost count.
        let _ = sock.set_rcvbuf(rcvbuf);
        let port = sock.port()?;
        sock.send(&mcast_request(MCAST_LISTEN, WANTED, port))?;
        Ok(ForkStream { sock, port, buf: vec![0u8; 1 << 16] })
    }

    /// Every event queued now, appended to `out`, never waiting; Ok(how many receives the kernel refused because its
    /// queue overran, each a run of events dropped).
    pub fn drain(&mut self, out: &mut Vec<ProcEvent>) -> std::io::Result<u64> {
        let mut lost = 0;
        for _ in 0..DRAIN_MAX {
            match self.sock.recv_kernel_nowait(&mut self.buf) {
                Ok(Some(n)) => out.extend(decode(&self.buf[..n])),
                Ok(None) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if crate::netlink::is_overrun(&e) => lost += 1,
                Err(e) => return Err(e),
            }
        }
        Ok(lost)
    }
}

#[cfg(target_os = "linux")]
impl Drop for ForkStream {
    fn drop(&mut self) {
        let _ = self.sock.send(&mcast_request(MCAST_IGNORE, WANTED, self.port));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn native_frame(what: u32, body: &[u32]) -> Vec<u8> {
        let mut frame = vec![0; NLMSG_HDR + CN_MSG + EV_HEAD];
        frame[4..6].copy_from_slice(&NLMSG_DONE.to_ne_bytes());
        frame[16..20].copy_from_slice(&CN_IDX_PROC.to_ne_bytes());
        frame[20..24].copy_from_slice(&CN_VAL_PROC.to_ne_bytes());
        frame[36..40].copy_from_slice(&what.to_ne_bytes());
        for word in body {
            frame.extend_from_slice(&word.to_ne_bytes());
        }
        set_lengths(&mut frame);
        frame
    }

    fn set_lengths(frame: &mut [u8]) {
        let len = frame.len();
        frame[..4].copy_from_slice(&(len as u32).to_ne_bytes());
        frame[32..34].copy_from_slice(&((len - NLMSG_HDR - CN_MSG) as u16).to_ne_bytes());
    }

    #[test]
    fn native_frames_decode_in_order_across_padding() {
        let mut datagram = native_frame(EV_FORK, &[8, 7, 10, 10]);
        let mut ignored = native_frame(0, &[]);
        ignored.push(0);
        set_lengths(&mut ignored);
        datagram.extend(ignored);
        datagram.extend([0; 3]);
        datagram.extend(native_frame(EV_EXEC, &[10, 10]));
        datagram.extend(native_frame(EV_EXIT, &[10, 10, 0, 17, 8, 7]));
        assert_eq!(
            decode(&datagram),
            vec![
                ProcEvent::Fork { parent_pid: 8, parent_tgid: 7, child_pid: 10, child_tgid: 10 },
                ProcEvent::Exec { pid: 10, tgid: 10 },
                ProcEvent::Exit { pid: 10, tgid: 10, parent_pid: 8, parent_tgid: 7 },
            ]
        );
    }

    #[test]
    fn unrelated_or_incomplete_frames_do_not_obscure_the_next_frame() {
        let exec = native_frame(EV_EXEC, &[21, 20]);
        let mut wrong_type = exec.clone();
        wrong_type[4..6].copy_from_slice(&0u16.to_ne_bytes());
        let mut wrong_index = exec.clone();
        wrong_index[16..20].copy_from_slice(&2u32.to_ne_bytes());
        let mut wrong_value = exec.clone();
        wrong_value[20..24].copy_from_slice(&2u32.to_ne_bytes());
        let mut short_len = exec.clone();
        short_len[32..34].copy_from_slice(&(EV_HEAD as u16).to_ne_bytes());
        let mut long_len = exec.clone();
        long_len[32..34].copy_from_slice(&((EV_HEAD + 12) as u16).to_ne_bytes());
        let short_body = native_frame(EV_EXEC, &[21]);
        let mut no_connector = exec[..NLMSG_HDR].to_vec();
        no_connector[..4].copy_from_slice(&(NLMSG_HDR as u32).to_ne_bytes());
        for mut frame in [wrong_type, wrong_index, wrong_value, short_len, long_len, short_body, no_connector] {
            assert!(decode(&frame).is_empty());
            frame.extend_from_slice(&exec);
            assert_eq!(decode(&frame), vec![ProcEvent::Exec { pid: 21, tgid: 20 }]);
        }
    }

    #[test]
    fn invalid_outer_boundary_stops_at_the_end_of_the_valid_prefix() {
        let exec = native_frame(EV_EXEC, &[21, 20]);
        let mut datagram = exec.clone();
        datagram.extend_from_slice(&exec[..NLMSG_HDR]);
        assert_eq!(decode(&datagram), vec![ProcEvent::Exec { pid: 21, tgid: 20 }]);
    }

    #[cfg(target_endian = "little")]
    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// Datagrams read live on the hub 12-12 (kernel 7.0, uid 1000): python 287161 ran `sh -c '/bin/true; /bin/true'`.
    #[cfg(target_endian = "little")]
    #[test]
    fn recorded_fork_exec_exit_decode_to_parent_and_child() {
        let fork = hex("4c0000000300000070010000000000000100000001000000700100000000000028000000010000000b0000004ea9c9a8b4e70000b9610400b9610400c9610400c96104000000000000000000");
        let exec = hex("4c00000003000000910100000000000001000000010000009101000000000000280000000200000005000000dc5bd0a8b4e70000c9610400c961040000000000000000000000000000000000");
        let exit = hex("4c00000003000000930100000000000001000000010000009301000000000000280000000000008005000000cbf81aa9b4e70000ca610400ca6104000000000011000000c9610400c9610400");
        assert_eq!(
            decode(&fork),
            vec![ProcEvent::Fork { parent_pid: 287161, parent_tgid: 287161, child_pid: 287177, child_tgid: 287177 }]
        );
        assert_eq!(decode(&exec), vec![ProcEvent::Exec { pid: 287177, tgid: 287177 }]);
        assert_eq!(
            decode(&exit),
            vec![ProcEvent::Exit { pid: 287178, tgid: 287178, parent_pid: 287177, parent_tgid: 287177 }]
        );
        // Two messages in one datagram decode in order; a truncated tail is skipped, never read past.
        let mut two = fork.clone();
        two.extend_from_slice(&exec);
        assert_eq!(decode(&two).len(), 2);
        assert!(decode(&fork[..40]).is_empty());
        let mut short = fork.clone();
        short.truncate(60);
        short[0] = 60;
        assert!(decode(&short).is_empty(), "a fork body cut short is no event");
    }

    #[test]
    fn the_subscribe_names_the_connector_op_and_events() {
        let msg = mcast_request(MCAST_LISTEN, WANTED, 42);
        assert_eq!(msg.len(), 44);
        assert_eq!(u32_at(&msg, 0), Some(44));
        assert_eq!(u32_at(&msg, 12), Some(42));
        assert_eq!(u32_at(&msg, 16), Some(CN_IDX_PROC));
        assert_eq!(u32_at(&msg, 36), Some(MCAST_LISTEN));
        assert_eq!(u32_at(&msg, 40), Some(WANTED));
    }
}
