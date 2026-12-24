//! THE DEFECT. The owner moved the hub from wired to wifi; a seat's `morph-proxy@` held its one upstream socket on
//! the removed wired IPv6, and the next request waited on a TCP retransmission timeout: the seat hung about 15
//! minutes until the unit was restarted by hand.
//!
//! EVENT FIRST, BOUNDED BACKSTOP. The kernel's own address groups (rtnetlink NEWADDR/DELADDR, subscribed before the first
//! reconciliation) mark the address view dirty; a ready batch is drained before one reconciliation. `proxyaddr.sweep_s` is
//! the backstop for a quietly lost final notification. One address dump and one read of the two TCP tables find the
//! ESTABLISHED binds whose local address left; healthy sweeps never walk process fd tables, and stale binds share one owner
//! walk. Discovery is not authority: each act rechecks its exact service, pid incarnation, held socket and current address
//! absence; a re-add or UNKNOWN cancels it. Failed acts back off inside one sweep, at most `proxyaddr.retry_max` per
//! seat/proxy incarnation episode, then one CRASHED alert, never a loop.
//!
//! A DEAD PROXY. Each sweep also asks for the running seats whose own proxy is gone ([`Parts::revive`], duty 2's
//! `SeatsDuty::revive_proxies`) and has each started again: at most `proxyaddr.retry_max` sweeps in a row for one seat, then one
//! CRASHED alert. A sweep that finds the seat's proxy up gives its tries back; a restart of the front does not (the record keeps
//! them): each release restarts it, and a proxy that can not stand would be started and told as crashed at every one.
//!
//! WHAT IT DOES NOT DO. A proxy that is not unit-backed (a `run-*.scope`, a bare process) is named `unrestartable`, never
//! killed. A process in a matching unit of a manager other than this uid's user manager is not a restart target.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use fleetd_infra::netlink::{self, RouteSocket};
use fleetd_infra::wait::readable;
use serde_json::{json, Map, Value};

use crate::proxyanswers::{Answers, Host};
use crate::proxywatch::STATE_NAME;
use fleetd_seats::record::valid_name;

/// This owner's name in `<global>/pieces/off.json`: uninstalling it stops every restart.
pub const PIECE: &str = "proxy-address";
pub const RTMGRP_IPV4_IFADDR: u32 = 0x10;
pub const RTMGRP_IPV6_IFADDR: u32 = 0x100;
pub const RTM_NEWADDR: u16 = 20;
pub const RTM_DELADDR: u16 = 21;
pub const RTM_GETADDR: u16 = 22;
pub const NLMSG_ERROR: u16 = 2;
pub const NLMSG_DONE: u16 = 3;
pub const NLMSG_OVERRUN: u16 = 4;
const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_DUMP: u16 = 0x300;
const NLM_F_DUMP_INTR: u16 = 0x10;
pub const IFA_ADDRESS: u16 = 1;
pub const IFA_LOCAL: u16 = 2;
/// The nlmsghdr: length, type, flags, seq, pid.
pub const HDR: usize = 16;
pub const AF_INET: u8 = 2;
pub const AF_INET6: u8 = 10;
/// The socket state `/proc/net/tcp*` writes for ESTABLISHED, the only one a request can be waiting on.
const ESTABLISHED: &str = "01";
/// How many of the last removals (and alerts) the record keeps.
pub const KEEP_LAST: usize = 20;
/// One datagram's read.
const RECV_MAX: usize = 65535;

pub type Setting = Arc<dyn Fn(&str) -> Value + Send + Sync>;

pub(crate) fn num(s: &Setting, key: &str) -> f64 {
    s(key).as_f64().unwrap_or(0.0)
}

pub(crate) fn int(s: &Setting, key: &str) -> i64 {
    let v = s(key);
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).unwrap_or(0)
}

pub(crate) fn words(s: &Setting, key: &str) -> Vec<String> {
    s(key).as_array().map(|a| a.iter().filter_map(Value::as_str).filter(|w| !w.is_empty()).map(str::to_owned).collect()).unwrap_or_default()
}

/// The shipped defaults of every `proxyaddr.*` and `proxyanswers.*` key (settings/proxy-address.json) with `over` on top: the
/// setting a node with no settings file reads, and a test's.
pub fn defaults(over: &[(&str, Value)]) -> Setting {
    let doc: Value = serde_json::from_str(include_str!("settings/proxy-address.json")).unwrap_or(Value::Null);
    let mut values: HashMap<String, Value> = doc
        .get("keys")
        .and_then(Value::as_object)
        .map(|keys| keys.iter().map(|(k, v)| (k.clone(), v.get("default").cloned().unwrap_or(Value::Null))).collect())
        .unwrap_or_default();
    for (k, v) in over {
        values.insert((*k).to_owned(), v.clone());
    }
    Arc::new(move |key: &str| values.get(key).cloned().unwrap_or(Value::Null))
}

/// Seconds on a monotonic clock: what deadlines and backoffs are judged on.
pub fn monotonic() -> f64 {
    static BASE: OnceLock<Instant> = OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_secs_f64()
}

pub use fleetd_infra::time::now_epoch as wall;

fn euid() -> u32 {
    fleetd_infra::peer::effective_uid()
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

// -- the event source ---------------------------------------------------------------------------------------------------

fn align(n: usize) -> usize {
    (n + 3) & !3
}

fn u16_at(data: &[u8], at: usize) -> u16 {
    u16::from_ne_bytes([data[at], data[at + 1]])
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

/// One nlmsghdr as the kernel writes it.
pub fn header(length: u32, ntype: u16, flags: u16, seq: u32, pid: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(HDR);
    out.extend_from_slice(&length.to_ne_bytes());
    out.extend_from_slice(&ntype.to_ne_bytes());
    out.extend_from_slice(&flags.to_ne_bytes());
    out.extend_from_slice(&seq.to_ne_bytes());
    out.extend_from_slice(&pid.to_ne_bytes());
    out
}

/// {type: raw value} of one rtnetlink message's attribute list (the first of each type).
fn attrs(payload: &[u8]) -> HashMap<u16, &[u8]> {
    let (mut out, mut at) = (HashMap::new(), 0);
    while at + 4 <= payload.len() {
        let (rlen, rtype) = (u16_at(payload, at) as usize, u16_at(payload, at + 2));
        if rlen < 4 {
            break;
        }
        out.entry(rtype).or_insert(&payload[at + 4..(at + rlen).min(payload.len())]);
        at += align(rlen);
    }
    out
}

fn address_of(family: u8, raw: &[u8]) -> Option<IpAddr> {
    match (family, raw.len()) {
        (AF_INET, 4) => Some(IpAddr::V4(Ipv4Addr::new(raw[0], raw[1], raw[2], raw[3]))),
        (AF_INET6, 16) => {
            let mut b = [0u8; 16];
            b.copy_from_slice(raw);
            Some(IpAddr::V6(Ipv6Addr::from(b)))
        }
        _ => None,
    }
}

/// [(type, address, ifindex)] of one netlink read: RTM_NEWADDR and RTM_DELADDR only; an address that does not decode is
/// dropped (a family this build does not name is not a removal it can act on).
pub fn parse(data: &[u8]) -> Vec<(u16, IpAddr, u32)> {
    let (mut out, mut at) = (Vec::new(), 0);
    while at + HDR <= data.len() {
        let (length, ntype) = (u32_at(data, at) as usize, u16_at(data, at + 4));
        if length < HDR {
            break;
        }
        let body = &data[at + HDR..(at + length).min(data.len()).max(at + HDR)];
        if (ntype == RTM_NEWADDR || ntype == RTM_DELADDR) && body.len() >= 8 {
            let (family, index) = (body[0], u32_at(body, 4));
            let found = attrs(&body[8..]);
            let raw = found.get(&IFA_LOCAL).filter(|r| !r.is_empty()).or_else(|| found.get(&IFA_ADDRESS));
            if let Some(address) = raw.and_then(|r| address_of(family, r)) {
                out.push((ntype, address, index));
            }
        }
        at += align(length);
    }
    out
}

/// Whether a complete dump ended: Some(true) at NLMSG_DONE. Interrupted, errored or truncated dumps are None (UNKNOWN),
/// never proof of absence.
pub fn dump_done(data: &[u8]) -> Option<bool> {
    let (mut at, mut done) = (0, false);
    while at + HDR <= data.len() {
        let (length, ntype, flags) = (u32_at(data, at) as usize, u16_at(data, at + 4), u16_at(data, at + 6));
        if length < HDR || at + length > data.len() || flags & NLM_F_DUMP_INTR != 0 {
            return None;
        }
        let body = &data[at + HDR..at + length];
        let failed = ntype == NLMSG_DONE && !body.is_empty() && (body.len() < 4 || u32_at(body, 0) as i32 != 0);
        if ntype == NLMSG_ERROR || ntype == NLMSG_OVERRUN || failed {
            return None;
        }
        done |= ntype == NLMSG_DONE;
        at += align(length);
    }
    (at == data.len()).then_some(done)
}

/// The addresses a dump's datagrams name, read one `recv` at a time until NLMSG_DONE. None (UNKNOWN) on any failed,
/// interrupted or truncated datagram, or a read that fails.
pub fn read_dump(recv: &mut dyn FnMut() -> Option<Vec<u8>>) -> Option<HashSet<IpAddr>> {
    let mut found = HashSet::new();
    loop {
        let data = recv()?;
        let complete = dump_done(&data)?;
        for (ntype, address, _) in parse(&data) {
            if ntype == RTM_NEWADDR {
                found.insert(address);
            }
        }
        if complete {
            return Some(found);
        }
    }
}

/// The addresses assigned on this node now: one RTM_GETADDR dump on a socket of its own, bounded by `timeout`. None
/// is UNKNOWN, never "gone". The batch/sweep snapshot and every act's final recheck share this read.
pub fn current_addresses(timeout: Duration) -> Option<HashSet<IpAddr>> {
    let sock = RouteSocket::open(0).ok()?;
    let mut request = header(24, RTM_GETADDR, NLM_F_REQUEST | NLM_F_DUMP, 1, 0);
    request.extend_from_slice(&[0u8; 8]);
    sock.send(&request).ok()?;
    let deadline = Instant::now() + timeout;
    let mut buf = vec![0u8; RECV_MAX];
    read_dump(&mut || {
        let left = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
        if readable(&[sock.as_raw_fd()], Some(left)).ok()?.is_empty() {
            return None;
        }
        let n = sock.recv(&mut buf).ok()?;
        Some(buf[..n].to_vec())
    })
}

/// The address as `/proc/net/tcp*` writes it: each 32-bit word little-endian, upper-case hex, no separators.
fn table_hex(address: IpAddr) -> String {
    let raw: Vec<u8> = match address {
        IpAddr::V4(a) => a.octets().to_vec(),
        IpAddr::V6(a) => a.octets().to_vec(),
    };
    raw.chunks(4).flat_map(|w| w.iter().rev().copied().collect::<Vec<_>>()).map(|b| format!("{b:02X}")).collect()
}

/// An IPv4 address as the v6 table spells a dual-stack socket bound to it (`::ffff:a.b.c.d`).
pub fn mapped(address: Ipv4Addr) -> IpAddr {
    IpAddr::V6(address.to_ipv6_mapped())
}

fn family_word(address: IpAddr) -> &'static str {
    if address.is_ipv6() {
        "inet6"
    } else {
        "inet"
    }
}

fn table_rows(text: &str) -> impl Iterator<Item = (&str, u64)> {
    text.lines().skip(1).filter_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 10 || fields[3] != ESTABLISHED {
            return None;
        }
        let local = fields[1].rsplit_once(':').map_or(fields[1], |(a, _)| a);
        fields[9].parse::<u64>().ok().map(|inode| (local, inode))
    })
}

/// {inode} of every ESTABLISHED socket whose LOCAL address is `address`, from the two tables. An IPv4 address is looked
/// for in the v6 table too, as its `::ffff:` mapping (the shape a dual-stack proxy's upstream socket takes).
pub fn local_sockets(address: IpAddr, tables: &[PathBuf; 2]) -> BTreeSet<u64> {
    let mut wanted = HashSet::from([table_hex(address)]);
    if let IpAddr::V4(v4) = address {
        wanted.insert(table_hex(mapped(v4)));
    }
    let mut out = BTreeSet::new();
    for table in tables {
        // A table this kernel lacks names no socket; an act needs a socket it names, so a missing one restarts nothing.
        let Ok(text) = read_text(table) else { continue };
        out.extend(table_rows(&text).filter(|(local, _)| wanted.contains(*local)).map(|(_, inode)| inode));
    }
    out
}

fn decode_table_address(hex: &str, v6: bool) -> Option<IpAddr> {
    if !hex.is_ascii() || !hex.len().is_multiple_of(2) {
        return None;
    }
    let raw: Vec<u8> = hex
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| std::str::from_utf8(pair).ok().and_then(|s| u8::from_str_radix(s, 16).ok()))
        .collect::<Option<_>>()?;
    let raw: Vec<u8> = raw.chunks(4).flat_map(|w| w.iter().rev().copied().collect::<Vec<_>>()).collect();
    match (v6, raw.len()) {
        (true, 16) if raw[..12] == [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff] => address_of(AF_INET, &raw[12..]),
        (true, 16) => address_of(AF_INET6, &raw),
        (false, 4) => address_of(AF_INET, &raw),
        _ => None,
    }
}

/// One TCP-table snapshot: {local address: {established inode}}, IPv4-mapped v6 folded into IPv4 so a dual-stack socket
/// compares with the kernel's IPv4 assignment. No process walk. None (UNKNOWN) when no table reads, a table fails to read,
/// or a table that read before (`known`) is gone; a table this kernel never had contributes nothing.
pub fn bound_sockets(tables: &[PathBuf; 2], known: &mut HashSet<PathBuf>) -> Option<BTreeMap<IpAddr, BTreeSet<u64>>> {
    let (mut out, mut readable_any) = (BTreeMap::<IpAddr, BTreeSet<u64>>::new(), false);
    for (v6, table) in [(false, &tables[0]), (true, &tables[1])] {
        let text = match read_text(table) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if known.contains(table) {
                    return None;
                }
                continue;
            }
            Err(_) => return None,
        };
        readable_any = true;
        known.insert(table.clone());
        for (local, inode) in table_rows(&text) {
            if let Some(address) = decode_table_address(local, v6) {
                out.entry(address).or_default().insert(inode);
            }
        }
    }
    readable_any.then_some(out)
}

/// A /proc or state file's bytes, its last component never followed (fleetd-infra's one reader).
fn read_bytes(path: &Path) -> Vec<u8> {
    fleetd_infra::fs::read_regular(path).unwrap_or_default()
}

fn read_text(path: &Path) -> io::Result<String> {
    String::from_utf8(fleetd_infra::fs::read_regular(path)?).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))
}

/// Whether `pid` holds one of `inodes`: only this candidate's descriptors, never a second estate-wide walk.
pub fn holds_socket(pid: u32, inodes: &BTreeSet<u64>, proc_root: &Path) -> bool {
    let wanted: HashSet<String> = inodes.iter().map(|i| format!("socket:[{i}]")).collect();
    let Ok(entries) = std::fs::read_dir(proc_root.join(pid.to_string()).join("fd")) else { return false };
    entries.flatten().any(|e| std::fs::read_link(e.path()).is_ok_and(|t| wanted.contains(t.to_string_lossy().as_ref())))
}

/// A same-user process incarnation: (start time, uid, cgroup bytes). A pid alone is not custody.
pub type Identity = (u64, u32, Vec<u8>);

/// The process's incarnation, or None when unreadable or another user's.
pub fn process_identity(pid: u32, proc_root: &Path) -> Option<Identity> {
    let folder = proc_root.join(pid.to_string());
    let uid = std::fs::metadata(&folder).ok()?.uid();
    let stat = fleetd_infra::fs::read_regular(&folder.join("stat")).ok()?;
    let close = stat.iter().rposition(|b| *b == b')')?;
    let fields: Vec<&[u8]> = stat[close + 1..].split(|b| b.is_ascii_whitespace()).filter(|f| !f.is_empty()).collect();
    let start = std::str::from_utf8(fields.get(19)?).ok()?.parse::<u64>().ok()?;
    let group = read_bytes(&folder.join("cgroup"));
    (uid == euid() && !group.is_empty()).then_some((start, uid, group))
}

/// {inode: [pid]} for the pids holding one of `inodes`, by one walk of every process's fd table; with `identities`, only
/// a pid whose incarnation read the same before and after its walk, recorded there.
pub fn socket_owners(inodes: &BTreeSet<u64>, proc_root: &Path, mut identities: Option<&mut BTreeMap<u32, Identity>>) -> BTreeMap<u64, Vec<u32>> {
    let want: HashMap<String, u64> = inodes.iter().map(|i| (format!("socket:[{i}]"), *i)).collect();
    let mut out = BTreeMap::<u64, Vec<u32>>::new();
    if want.is_empty() {
        return out;
    }
    let Ok(entries) = std::fs::read_dir(proc_root) else { return out };
    let mut pids: Vec<u32> = entries.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect();
    pids.sort_unstable();
    for pid in pids {
        let identity = if identities.is_some() {
            match process_identity(pid, proc_root) {
                Some(id) => Some(id),
                None => continue,
            }
        } else {
            None
        };
        let Ok(fds) = std::fs::read_dir(proc_root.join(pid.to_string()).join("fd")) else { continue };
        let held: BTreeSet<u64> = fds
            .flatten()
            .filter_map(|e| std::fs::read_link(e.path()).ok())
            .filter_map(|t| want.get(t.to_string_lossy().as_ref()).copied())
            .collect();
        if let Some(ids) = identities.as_deref_mut() {
            if process_identity(pid, proc_root) != identity {
                continue;
            }
            ids.insert(pid, identity.unwrap_or_default());
        }
        for inode in held {
            out.entry(inode).or_default().push(pid);
        }
    }
    out
}

/// The systemd unit a pid runs in, from its cgroup's last line, or None outside a unit. A slice is not a unit a pid runs
/// IN: naming `app.slice` would ask the manager to restart the desktop's slice.
pub fn unit_of(pid: u32, proc_root: &Path) -> Option<String> {
    let raw = String::from_utf8_lossy(&read_bytes(&proc_root.join(pid.to_string()).join("cgroup"))).trim().to_owned();
    let last = raw.lines().last()?;
    let path = last.split_once("::").map_or(last, |(_, p)| p);
    let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    (!name.is_empty() && !name.ends_with(".slice")).then(|| name.to_owned())
}

pub fn argv_of(pid: u32, proc_root: &Path) -> Vec<String> {
    read_bytes(&proc_root.join(pid.to_string()).join("cmdline")).split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| String::from_utf8_lossy(p).into_owned()).collect()
}

/// The seat a configured service template names (one `%s`, ending `.service`); an arbitrary containing service is none.
pub fn unit_seat(unit: Option<&str>, units: &[String]) -> Option<String> {
    let unit = unit?;
    for template in units {
        if template.matches("%s").count() != 1 || !template.ends_with(".service") {
            continue;
        }
        let (head, tail) = template.split_once("%s")?;
        if unit.len() > head.len() + tail.len() && unit.starts_with(head) && unit.ends_with(tail) {
            let seat = &unit[head.len()..unit.len() - tail.len()];
            if valid_name(seat) {
                return Some(seat.to_owned());
            }
        }
    }
    None
}

/// (seat, unit) for a pid that is a seat proxy: a configured unit template's instance under this uid's USER manager, or a
/// bare process whose comm is one of `processes` and whose `-config` sits in `<seats>/<seat>/`.
pub fn seat_of(pid: u32, units: &[String], processes: &[String], proc_root: &Path) -> Option<(String, Option<String>)> {
    let folder = proc_root.join(pid.to_string());
    let unit = unit_of(pid, proc_root);
    let group = String::from_utf8_lossy(&read_bytes(&folder.join("cgroup"))).into_owned();
    if let Some(seat) = unit_seat(unit.as_deref(), units) {
        if group.contains(&format!("/user@{}.service/", euid())) {
            return Some((seat, unit));
        }
    }
    let comm = String::from_utf8_lossy(&read_bytes(&folder.join("comm"))).trim().to_owned();
    if processes.contains(&comm) {
        let config = fleetd_seats::proxy::config_of(&argv_of(pid, proc_root))?;
        let seat = Path::new(&config).parent()?.file_name()?.to_string_lossy().into_owned();
        if !seat.is_empty() {
            return Some((seat, unit));
        }
    }
    None
}

/// `systemctl --user show -p ActiveState -- <unit>` of one unit, bounded: (active, None) or (false, why the read failed).
pub fn unit_active(unit: &str) -> (bool, Option<String>) {
    if unit.is_empty() || unit.starts_with('-') || unit.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return (false, Some(format!("invalid unit name: {unit}")));
    }
    let mut cmd = std::process::Command::new("systemctl");
    cmd.args(["--user", "show", "-p", "ActiveState", "--", unit]);
    match fleetd_infra::child::bounded(&mut cmd, None, Duration::from_secs(10)) {
        Err(e) => (false, Some(format!("systemctl read failed: {e}"))),
        Ok(done) if !done.finished() => (false, Some("systemctl read failed: timed out".into())),
        Ok(done) if !done.ok() => {
            let said = if done.err.is_empty() { done.out_text() } else { done.err_text() };
            (false, Some(format!("systemctl exited {}: {}", done.code().unwrap_or(-1), said.trim().chars().take(200).collect::<String>())))
        }
        Ok(done) => (done.out_text().contains("ActiveState=active"), None),
    }
}

pub fn piece_off(global: &Path) -> Option<String> {
    match fleetd_infra::fs::read_regular(&global.join("pieces").join("off.json")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(_) => Some("the pieces off document is unreadable; nothing restarts".into()),
        Ok(raw) => match serde_json::from_slice::<Value>(&raw) {
            Ok(Value::Object(m)) => m.contains_key(PIECE).then(|| format!("the {PIECE} piece is uninstalled; nothing restarts")),
            _ => Some("the pieces off document is unreadable; nothing restarts".into()),
        },
    }
}

// -- the watcher --------------------------------------------------------------------------------------------------------

/// One seat proxy found holding a socket on a stale bind.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub seat: String,
    pub unit: Option<String>,
    pub pids: Vec<u32>,
    pub identities: BTreeMap<u32, Identity>,
    pub inodes: BTreeSet<u64>,
}

type EpisodeKey = (String, Option<String>, Vec<(u32, Identity)>);

#[derive(Clone, Debug)]
struct Attempt {
    count: i64,
    inodes: BTreeSet<u64>,
    at: Option<f64>,
}

type Snapshot = (Vec<IpAddr>, Vec<(IpAddr, Vec<u64>)>);

/// A datagram source the watcher drains: the netlink subscription, or a test's socket.
pub trait EventSock: Send {
    fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    fn raw_fd(&self) -> RawFd;
}

impl EventSock for RouteSocket {
    fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        RouteSocket::recv(self, buf)
    }
    fn raw_fd(&self) -> RawFd {
        self.as_raw_fd()
    }
}

impl EventSock for UnixDatagram {
    fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        UnixDatagram::recv(self, buf)
    }
    fn raw_fd(&self) -> RawFd {
        self.as_raw_fd()
    }
}

pub type Restart = Box<dyn FnMut(&str) -> (i32, String) + Send>;
pub type Addresses = Box<dyn FnMut() -> Option<HashSet<IpAddr>> + Send>;
/// Start each dead seat proxy but those of the named seats, whose tries are used up; -> one row for each dead one.
pub type Revive = Box<dyn FnMut(&BTreeSet<String>) -> Result<Vec<Value>, String> + Send>;
pub type Notify = Box<dyn FnMut(&Value) -> Result<(), String> + Send>;
pub type Clock = Box<dyn Fn() -> f64 + Send>;

/// What the watcher is built over; every seam a test replaces is here, the defaults are the node's own.
pub struct Parts {
    pub setting: Setting,
    pub global_dir: PathBuf,
    pub proc_root: PathBuf,
    pub restart: Restart,
    pub addresses: Addresses,
    /// None: dead proxies are not looked for.
    pub revive: Option<Revive>,
    pub notify: Option<Notify>,
    pub now: Clock,
    pub clock: Clock,
    pub answers: Option<Answers>,
}

impl Parts {
    pub fn new(setting: Setting, global_dir: &Path) -> Parts {
        Parts {
            setting,
            global_dir: global_dir.to_path_buf(),
            proc_root: PathBuf::from("/proc"),
            restart: Box::new(|unit: &str| crate::proxywatch::systemctl_restart_unit(unit)),
            addresses: Box::new(|| current_addresses(Duration::from_secs(2))),
            revive: None,
            notify: None,
            now: Box::new(monotonic),
            clock: Box::new(wall),
            answers: None,
        }
    }
}

/// The watcher's state, owned by its thread's turn (or a test's): one reconciliation at a time.
pub struct Core {
    setting: Setting,
    global_dir: PathBuf,
    proc_root: PathBuf,
    restart: Restart,
    addresses: Addresses,
    revive: Option<Revive>,
    /// How many sweeps in a row each seat's proxy was found dead and started; the record's `dead`, read at the start.
    dead: BTreeMap<String, i64>,
    notify: Option<Notify>,
    now: Clock,
    clock: Clock,
    closed: Arc<AtomicBool>,
    watching: Arc<AtomicBool>,
    published: Arc<Mutex<Value>>,
    removals: u64,
    last: Vec<Value>,
    touched: Vec<String>,
    pub error: Option<String>,
    sweep_at: f64,
    attempts: BTreeMap<EpisodeKey, Attempt>,
    snapshot: Option<Snapshot>,
    table_paths: HashSet<PathBuf>,
    unknown_tries: i64,
    unknown_at: Option<f64>,
    alerts: Vec<Value>,
    completed: Option<f64>,
    answers: Option<Answers>,
    answers_status: Value,
    /// How many estate-wide fd walks this watcher made (a healthy sweep makes none; a dirty batch one).
    pub owner_walks: u64,
    /// A test's hook between discovery and the act: the window a re-add, a recycled pid or a dropped socket must not slip.
    pub after_discovery: Option<Box<dyn FnMut() + Send>>,
}

/// The record's `dead` as the watcher before this one left it; none where it does not read.
fn kept_tries(global_dir: &Path) -> BTreeMap<String, i64> {
    let raw = fleetd_infra::fs::read_regular(&global_dir.join(".state").join(STATE_NAME)).unwrap_or_default();
    let doc: Value = serde_json::from_slice(&raw).unwrap_or_default();
    let tries = doc["dead"].as_object().into_iter().flatten();
    tries.filter_map(|(seat, n)| Some((seat.clone(), n.as_i64().filter(|n| *n > 0)?))).collect()
}

fn hold<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Core {
    fn units(&self) -> Vec<String> {
        words(&self.setting, "proxyaddr.units")
    }

    fn processes(&self) -> Vec<String> {
        words(&self.setting, "proxyaddr.processes")
    }

    fn tables(&self) -> [PathBuf; 2] {
        [self.proc_root.join("net").join("tcp"), self.proc_root.join("net").join("tcp6")]
    }

    fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn piece_off(&self) -> Option<String> {
        piece_off(&self.global_dir)
    }

    fn discovered(&mut self) {
        if let Some(hook) = self.after_discovery.as_mut() {
            hook();
        }
    }

    /// Every seat proxy holding an ESTABLISHED socket on this local address (one estate walk).
    pub fn seats_on(&mut self, address: IpAddr) -> Vec<Found> {
        let mut identities = BTreeMap::new();
        self.owner_walks += 1;
        let owners = socket_owners(&local_sockets(address, &self.tables()), &self.proc_root, Some(&mut identities));
        let found = self.classify(&owners, &identities);
        self.discovered();
        found
    }

    /// Classify an already-resolved batch without another estate walk, sorted by (seat, unit).
    fn classify(&self, owners: &BTreeMap<u64, Vec<u32>>, identities: &BTreeMap<u32, Identity>) -> Vec<Found> {
        let (units, processes) = (self.units(), self.processes());
        let mut found = BTreeMap::<(String, String), Found>::new();
        for (inode, pids) in owners {
            for pid in pids {
                let Some((seat, unit)) = seat_of(*pid, &units, &processes, &self.proc_root) else { continue };
                let Some(identity) = identities.get(pid) else { continue };
                if process_identity(*pid, &self.proc_root).as_ref() != Some(identity) {
                    continue;
                }
                let key = (seat.clone(), unit.clone().unwrap_or_default());
                let row = found.entry(key).or_insert_with(|| Found { seat, unit, pids: Vec::new(), identities: BTreeMap::new(), inodes: BTreeSet::new() });
                row.inodes.insert(*inode);
                if !row.pids.contains(pid) {
                    row.pids.push(*pid);
                    row.identities.insert(*pid, identity.clone());
                }
            }
        }
        found.into_values().collect()
    }

    fn custody(&self, found: &Found, pids: &[u32], inodes: &BTreeSet<u64>) -> Vec<u32> {
        let (units, processes) = (self.units(), self.processes());
        let want = (found.seat.clone(), found.unit.clone());
        pids.iter()
            .copied()
            .filter(|pid| {
                let id = found.identities.get(pid);
                process_identity(*pid, &self.proc_root).as_ref() == id
                    && seat_of(*pid, &units, &processes, &self.proc_root).as_ref() == Some(&want)
                    && holds_socket(*pid, inodes, &self.proc_root)
                    && process_identity(*pid, &self.proc_root).as_ref() == id
            })
            .collect()
    }

    /// One address left this node: restart every seat proxy that held a socket on it. -> the record row. `present` is the
    /// address set read after the event (None: read it here). An address still assigned is a flap that came back, and
    /// nothing is touched.
    pub fn removed(&mut self, address: IpAddr, present: Option<Option<HashSet<IpAddr>>>, candidates: Option<Vec<Found>>) -> Value {
        let present = match present {
            Some(p) => p,
            None => (self.addresses)(),
        };
        let mut row = Map::new();
        row.insert("at".into(), json!(round3((self.clock)())));
        row.insert("address".into(), json!(address.to_string()));
        row.insert("family".into(), json!(family_word(address)));
        let (mut seats, mut rows, mut why): (Vec<String>, Vec<Value>, Option<String>) = (Vec::new(), Vec::new(), None);
        let finish = |mut row: Map<String, Value>, seats: Vec<String>, rows: Vec<Value>, why: Option<String>| {
            row.insert("seats".into(), json!(seats));
            row.insert("rows".into(), Value::Array(rows));
            if let Some(why) = why {
                row.insert("why".into(), json!(why));
            }
            Value::Object(row)
        };
        let Some(present) = present else {
            return finish(row, seats, rows, Some("the address set does not read; nothing restarts (UNKNOWN, never 'gone')".into()));
        };
        if present.contains(&address) {
            return finish(row, seats, rows, Some("the address is still assigned; nothing restarts".into()));
        }
        if let Some(off) = self.piece_off() {
            return finish(row, seats, rows, Some(off));
        }
        let explicit = candidates.is_some();
        let list = match candidates {
            Some(c) => c,
            None => self.seats_on(address),
        };
        for mut found in list {
            if self.closed() {
                break;
            }
            // Recheck the actual connection and its process incarnation after discovery, not just a cached pid/name.
            let pids: Vec<u32> = if explicit {
                let inodes: BTreeSet<u64> = local_sockets(address, &self.tables()).intersection(&found.inodes).copied().collect();
                self.custody(&found, &found.pids, &inodes)
            } else {
                let fresh = self.seats_on(address).into_iter().find(|r| (&r.seat, &r.unit) == (&found.seat, &found.unit));
                found.pids.iter().copied().filter(|pid| fresh.as_ref().is_some_and(|f| f.identities.get(pid) == found.identities.get(pid))).collect()
            };
            if pids.is_empty() {
                continue;
            }
            found.pids = pids;
            let current = (self.addresses)();
            if current.as_ref().is_none_or(|c| c.contains(&address)) || self.closed() || self.piece_off().is_some() {
                why = Some("address/custody changed or UNKNOWN before the act; nothing further restarts".into());
                break;
            }
            // The address dump can block. Re-prove custody once more after it, not just before that wait.
            let mut inodes = local_sockets(address, &self.tables());
            if explicit {
                inodes = inodes.intersection(&found.inodes).copied().collect();
            }
            let pids = self.custody(&found, &found.pids, &inodes);
            if pids.is_empty() || self.closed() {
                continue;
            }
            found.pids = pids;
            // A bare proxy's containing service is NOT a proxy restart target. A scope has no restart either.
            let manager = format!("/user@{}.service/", euid());
            let in_manager = found.pids.iter().any(|pid| found.identities.get(pid).is_some_and(|id| String::from_utf8_lossy(&id.2).contains(&manager)));
            let (rc, err) = match (&found.unit, unit_seat(found.unit.as_deref(), &self.units()).as_deref() == Some(found.seat.as_str()) && in_manager) {
                (Some(unit), true) => (self.restart)(unit),
                (unit, _) => (1, format!("no configured user proxy unit ({}): a transient scope has no restart", unit.as_deref().unwrap_or("no unit"))),
            };
            let mut said = Map::new();
            said.insert("seat".into(), json!(found.seat));
            said.insert("unit".into(), json!(found.unit));
            said.insert("pids".into(), json!(found.pids));
            said.insert("rc".into(), json!(rc));
            said.insert("action".into(), json!(if rc == 0 { "restarted" } else { "unrestartable" }));
            if rc != 0 {
                said.insert("err".into(), json!(err));
            }
            seats.push(found.seat.clone());
            rows.push(Value::Object(said));
        }
        if seats.is_empty() && why.is_none() {
            why = Some("no seat proxy held a socket on it".into());
        }
        finish(row, seats, rows, why)
    }

    /// Keep one row in the record and count it (an answers row or a dead proxy's is not an address removal).
    pub fn record(&mut self, row: Value) {
        let seats: Vec<String> = row["seats"].as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
        if !seats.is_empty() && row["family"] != "answers" && row["family"] != "dead" {
            self.removals += 1;
            self.touched.extend(seats);
            let cut = self.touched.len().saturating_sub(KEEP_LAST);
            self.touched.drain(..cut);
        }
        self.last.push(row);
        let cut = self.last.len().saturating_sub(KEEP_LAST);
        self.last.drain(..cut);
        self.save();
    }

    /// The earliest sweep/retry; the thread's one poll owns the wait, not another timer.
    pub fn deadline(&self) -> f64 {
        let mut due = self.sweep_at;
        for a in self.attempts.values() {
            if let Some(at) = a.at {
                due = due.min(at);
            }
        }
        if let Some(at) = self.unknown_at {
            due = due.min(at);
        }
        due
    }

    /// Geometric retry slots that sum to less than one sweep.
    fn backoff(&self, count: i64) -> f64 {
        let sweep = num(&self.setting, "proxyaddr.sweep_s");
        if !sweep.is_finite() || sweep <= 0.0 {
            return 0.0;
        }
        let exp = int(&self.setting, "proxyaddr.retry_max")
            .saturating_sub(count)
            .saturating_add(1)
            .clamp(0, 1023) as i32;
        sweep / 2f64.powi(exp)
    }

    fn due_attempts_to(&mut self, now: f64, to: f64) {
        for a in self.attempts.values_mut() {
            if a.at.is_some_and(|at| at <= now) {
                a.at = Some(to);
            }
        }
    }

    /// One deterministic resident turn: the addresses, then, on a sweep, the dead proxies.
    pub fn tick(&mut self, dirty: bool) {
        let sweeping = (self.now)() >= self.sweep_at;
        self.reconcile(dirty);
        if sweeping {
            self.revive_dead();
        }
    }

    /// Have each dead seat proxy started, within `proxyaddr.retry_max` sweeps in a row for one seat.
    fn revive_dead(&mut self) {
        if self.closed() || self.piece_off().is_some() {
            return;
        }
        let Some(revive) = self.revive.as_mut() else { return };
        let retry_max = int(&self.setting, "proxyaddr.retry_max");
        let spent: BTreeSet<String> = self.dead.iter().filter(|(_, tries)| **tries >= retry_max).map(|(seat, _)| seat.clone()).collect();
        let rows = match revive(&spent) {
            Ok(rows) => rows,
            Err(why) => {
                self.error = Some(format!("dead seat proxies were not looked for: {why}"));
                self.save();
                return;
            }
        };
        let seat_of = |row: &Value| row["seat"].as_str().unwrap_or_default().to_owned();
        let named: BTreeSet<String> = rows.iter().map(seat_of).collect();
        let counted = self.dead.len();
        self.dead.retain(|seat, _| named.contains(seat));
        if self.dead.len() != counted {
            self.save();
        }
        for row in rows {
            let seat = seat_of(&row);
            if spent.contains(&seat) {
                continue;
            }
            let tries = self.dead.entry(seat.clone()).or_insert(0);
            *tries += 1;
            let tries = *tries;
            self.record(json!({"at": round3((self.clock)()), "address": "its proxy was dead", "family": "dead", "seats": [seat], "rows": [row]}));
            if tries >= retry_max {
                let mut alert = row.as_object().cloned().unwrap_or_default();
                alert.entry("err").or_insert_with(|| json!("each start came up and died again"));
                self.crashed(alert, "dead", tries);
                self.save();
            }
        }
    }

    /// One CRASHED alert: kept in the record, and told once.
    fn crashed(&mut self, mut alert: Map<String, Value>, address: &str, attempts: i64) {
        alert.insert("state".into(), json!("CRASHED"));
        alert.insert("address".into(), json!(address));
        alert.insert("attempts".into(), json!(attempts));
        let alert = Value::Object(alert);
        self.alerts.push(alert.clone());
        let cut = self.alerts.len().saturating_sub(KEEP_LAST);
        self.alerts.drain(..cut);
        if !self.closed() {
            if let Some(notify) = self.notify.as_mut() {
                if let Err(why) = notify(&alert) {
                    self.error = Some(format!("proxy recovery alert failed: {why}"));
                }
            }
        }
    }

    /// The address half of a turn. A dirty batch never postpones the independent sweep deadline.
    fn reconcile(&mut self, dirty: bool) {
        let now = (self.now)();
        if self.closed() || (!dirty && now < self.deadline()) {
            return;
        }
        let prior_error = self.error.clone();
        let sweeping = now >= self.sweep_at;
        if sweeping {
            self.sweep_at = now + num(&self.setting, "proxyaddr.sweep_s");
        }
        let retry_max = int(&self.setting, "proxyaddr.retry_max");
        let Some(present) = (self.addresses)() else {
            self.error = Some("the address set does not read (UNKNOWN); nothing restarts".into());
            // Cap expedited read retries too. The ordinary backstop can observe recovery, but never acts on UNKNOWN.
            if self.unknown_at.is_none_or(|at| now >= at) {
                self.unknown_tries += 1;
                self.unknown_at = (self.unknown_tries < retry_max).then(|| now + self.backoff(self.unknown_tries));
            }
            let to = self.unknown_at.unwrap_or(self.sweep_at);
            self.due_attempts_to(now, to);
            self.save();
            return;
        };
        self.error = None;
        (self.unknown_tries, self.unknown_at) = (0, None);
        let tables = self.tables();
        let Some(sockets) = bound_sockets(&tables, &mut self.table_paths) else {
            self.error = Some("the socket tables do not read (UNKNOWN); nothing restarts".into());
            let to = self.sweep_at;
            self.due_attempts_to(now, to);
            self.save();
            return;
        };
        let stale: BTreeMap<IpAddr, BTreeSet<u64>> = sockets.iter().filter(|(bind, _)| !present.contains(bind)).map(|(b, i)| (*b, i.clone())).collect();
        let mut seen: Vec<IpAddr> = present.iter().copied().collect();
        seen.sort();
        let snapshot: Snapshot = (seen, sockets.iter().map(|(b, i)| (*b, i.iter().copied().collect())).collect());
        let retry = self.attempts.values().any(|a| a.at.is_some_and(|at| at <= now));
        if self.snapshot.as_ref() == Some(&snapshot) && !retry && !sweeping {
            if prior_error.is_some() {
                self.save();
            }
            return;
        }
        self.snapshot = Some(snapshot);
        if stale.is_empty() {
            self.attempts.clear();
            self.save();
            return;
        }
        let stale_inodes: BTreeSet<u64> = stale.values().flatten().copied().collect();
        let mut identities = BTreeMap::new();
        self.owner_walks += 1;
        let owners = socket_owners(&stale_inodes, &self.proc_root, Some(&mut identities));
        // A partial or unreadable owner census must not reset an exhausted retry budget: only positive disappearance of
        // these stale socket binds retires their episode.
        self.attempts.retain(|_, a| !a.inodes.is_disjoint(&stale_inodes));
        let mut acted = HashSet::new();
        for (address, inodes) in &stale {
            let mine: BTreeMap<u64, Vec<u32>> = inodes.iter().map(|i| (*i, owners.get(i).cloned().unwrap_or_default())).collect();
            let candidates = self.classify(&mine, &identities);
            self.discovered();
            for found in candidates {
                let key: EpisodeKey = (found.seat.clone(), found.unit.clone(), found.identities.iter().map(|(p, i)| (*p, i.clone())).collect());
                if let Some(prior) = self.attempts.get_mut(&key) {
                    prior.inodes.extend(found.inodes.iter().copied());
                }
                let prior = self.attempts.get(&key).cloned();
                if acted.contains(&key) || prior.as_ref().is_some_and(|p| p.at.is_none_or(|at| now < at)) {
                    continue;
                }
                let row = self.removed(*address, Some(Some(present.clone())), Some(vec![found.clone()]));
                self.record(row.clone());
                let Some(result) = row["rows"].as_array().and_then(|r| r.first()).cloned() else {
                    // A failed final custody/address recheck is not a restart attempt.
                    continue;
                };
                acted.insert(key.clone());
                let count = prior.map_or(0, |p| p.count) + 1;
                let failed = result["rc"].as_i64().unwrap_or(1) != 0;
                let exhausted = count >= retry_max;
                let at = (failed && !exhausted).then(|| (self.now)() + self.backoff(count));
                self.attempts.insert(key, Attempt { count, inodes: found.inodes.clone(), at });
                if failed && exhausted {
                    self.crashed(result.as_object().cloned().unwrap_or_default(), &address.to_string(), count);
                }
            }
        }
        let to = self.sweep_at;
        self.due_attempts_to(now, to);
        self.save();
    }

    pub fn status(&self) -> Value {
        let answers = match &self.answers {
            Some(a) => a.status(),
            None => self.answers_status.clone(),
        };
        json!({
            "watching": self.watching.load(Ordering::SeqCst),
            "removals": self.removals,
            "touched": self.touched,
            "last": self.last,
            "error": self.error,
            "units": self.units(),
            "processes": self.processes(),
            "alerts": self.alerts,
            "dead": self.dead,
            "answers": answers,
        })
    }

    /// Publish the status and write it when it changed.
    pub fn save(&mut self) {
        let doc = self.status();
        *hold(&self.published) = doc.clone();
        let path = self.global_dir.join(".state").join(STATE_NAME);
        let Ok(bytes) = serde_json::to_vec(&doc) else { return };
        if fleetd_infra::fs::read_regular(&path).is_ok_and(|old| old == bytes) {
            return;
        }
        let _ = std::fs::create_dir_all(self.global_dir.join(".state"));
        let _ = fleetd_infra::fs::replace_atomic(&path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
    }

    /// The answers follower's turn on this thread: same restart act, piece switch and record.
    fn answers_turn(&mut self, f: impl FnOnce(&mut Answers, &mut dyn Host)) {
        let Some(mut answers) = self.answers.take() else { return };
        let before = answers.status();
        self.answers_status = before.clone();
        f(&mut answers, self);
        self.answers_status = answers.status();
        self.answers = Some(answers);
        if self.answers_status != before {
            self.save();
        }
    }
}

impl Host for Core {
    fn restart(&mut self, unit: &str) -> (i32, String) {
        (self.restart)(unit)
    }
    fn record(&mut self, row: Value) {
        Core::record(self, row);
    }
    fn piece_off(&mut self) -> Option<String> {
        Core::piece_off(self)
    }
}

/// The resident: a thread over the netlink subscription (and the answers follower) and the state it reconciles.
pub struct Watcher {
    core: Arc<Mutex<Core>>,
    closed: Arc<AtomicBool>,
    watching: Arc<AtomicBool>,
    published: Arc<Mutex<Value>>,
    completed: Arc<Mutex<Option<f64>>>,
    started: f64,
    /// Blocking waits the thread entered: the first proves its initial reconciliation finished.
    pub waits: Arc<AtomicU64>,
    bell: Mutex<Option<UnixDatagram>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    setting: Setting,
}

impl Watcher {
    pub fn new(parts: Parts) -> Watcher {
        let closed = Arc::new(AtomicBool::new(false));
        let watching = Arc::new(AtomicBool::new(false));
        let published = Arc::new(Mutex::new(Value::Null));
        let started = (parts.clock)();
        let now = (parts.now)();
        let setting = Arc::clone(&parts.setting);
        let answers_status = parts.answers.as_ref().map_or(Value::Null, Answers::status);
        let dead = kept_tries(&parts.global_dir);
        let core = Core {
            setting: parts.setting,
            global_dir: parts.global_dir,
            proc_root: parts.proc_root,
            restart: parts.restart,
            addresses: parts.addresses,
            revive: parts.revive,
            dead,
            notify: parts.notify,
            now: parts.now,
            clock: parts.clock,
            closed: Arc::clone(&closed),
            watching: Arc::clone(&watching),
            published: Arc::clone(&published),
            removals: 0,
            last: Vec::new(),
            touched: Vec::new(),
            error: None,
            sweep_at: now,
            attempts: BTreeMap::new(),
            snapshot: None,
            table_paths: HashSet::new(),
            unknown_tries: 0,
            unknown_at: None,
            alerts: Vec::new(),
            completed: None,
            answers: parts.answers,
            answers_status,
            owner_walks: 0,
            after_discovery: None,
        };
        let initial = core.status();
        *hold(&published) = initial;
        Watcher {
            core: Arc::new(Mutex::new(core)),
            closed,
            watching,
            published,
            completed: Arc::new(Mutex::new(None)),
            started,
            waits: Arc::new(AtomicU64::new(0)),
            bell: Mutex::new(None),
            thread: Mutex::new(None),
            setting,
        }
    }

    /// The state, for a deterministic turn (a test's) or a read; the thread holds it only for one turn at a time.
    pub fn core(&self) -> MutexGuard<'_, Core> {
        hold(&self.core)
    }

    pub fn tick(&self, dirty: bool) {
        self.core().tick(dirty);
    }

    pub fn deadline(&self) -> f64 {
        self.core().deadline()
    }

    /// The last published record (never blocks on a turn in flight).
    pub fn status(&self) -> Value {
        let mut doc = hold(&self.published).clone();
        if let Some(m) = doc.as_object_mut() {
            m.insert("watching".into(), json!(self.watching.load(Ordering::SeqCst)));
        }
        doc
    }

    pub fn watching(&self) -> bool {
        self.watching.load(Ordering::SeqCst)
    }

    pub fn pass_clock(&self) -> Value {
        json!({"name": "proxyaddr", "last": *hold(&self.completed), "every": num(&self.setting, "proxyaddr.sweep_s"), "since": self.started})
    }

    /// Watch this node's addresses through the kernel's own groups. False (nothing started) where this process may not
    /// have a netlink socket.
    pub fn start(&self) -> bool {
        self.start_with(|groups| RouteSocket::open(groups).ok().map(|s| Box::new(s) as Box<dyn EventSock>))
    }

    /// `start` over a socket `open(groups)` answers (a test's datagram socket). The subscription is open before any
    /// reconciliation, so a removal racing the first dump is queued on the watched socket.
    pub fn start_with(&self, open: impl FnOnce(u32) -> Option<Box<dyn EventSock>>) -> bool {
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }
        if let Some(t) = hold(&self.thread).as_ref() {
            return !t.is_finished();
        }
        let Some(sock) = open(RTMGRP_IPV4_IFADDR | RTMGRP_IPV6_IFADDR) else { return false };
        {
            let mut core = self.core();
            let follows = core.answers.as_mut().map(Answers::start);
            if follows == Some(false) {
                if let Some(a) = core.answers.as_mut() {
                    a.close();
                }
            }
        }
        let Ok((bell, ring)) = UnixDatagram::pair() else { return false };
        *hold(&self.bell) = Some(ring);
        {
            // The first reconciliation waits for the first sweep (or the first address event), never the start: a release
            // restarts the front every few minutes, and a dump plus two TCP-table reads at each start would be paid at every
            // one. A removal while the front was down is a lost notification, which `proxyaddr.sweep_s` already bounds.
            let mut core = self.core();
            core.sweep_at = (core.now)() + num(&core.setting, "proxyaddr.sweep_s");
            let doc = core.status();
            *hold(&core.published) = doc;
        }
        self.watching.store(true, Ordering::SeqCst);
        let (core, closed, watching, completed, waits) =
            (Arc::clone(&self.core), Arc::clone(&self.closed), Arc::clone(&self.watching), Arc::clone(&self.completed), Arc::clone(&self.waits));
        // The socket is dropped (closed) when `run` returns, before the thread ends.
        let spawned = std::thread::Builder::new().name("proxyaddr".into()).spawn(move || {
            run(&core, &closed, sock, &bell, &completed, &waits);
            watching.store(false, Ordering::SeqCst);
            hold(&core).save();
        });
        match spawned {
            Ok(t) => {
                *hold(&self.thread) = Some(t);
                true
            }
            Err(_) => {
                self.watching.store(false, Ordering::SeqCst);
                false
            }
        }
    }

    /// Stop: no act starts after this returns. A restart in flight is waited for (it has its own bound), never
    /// abandoned with the thread still able to restart more seats.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Some(ring) = hold(&self.bell).take() {
            let _ = ring.send(b"x");
        }
        if let Some(t) = hold(&self.thread).take() {
            let _ = t.join();
        }
        if let Some(a) = self.core().answers.as_mut() {
            a.close();
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.close();
    }
}

fn wait_duration(due: f64, now: f64) -> Duration {
    let delta = due - now;
    if delta.is_nan() {
        Duration::from_secs(1)
    } else if delta <= 0.0 {
        Duration::ZERO
    } else {
        fleetd_infra::time::safe_duration_secs(delta.min(1e9))
    }
}

/// The thread: reconcile, then one poll over the bell, the subscription and (between batches) the answers follower,
/// bounded by the earliest deadline.
fn run(core: &Mutex<Core>, closed: &AtomicBool, mut sock: Box<dyn EventSock>, bell: &UnixDatagram, completed: &Mutex<Option<f64>>, waits: &AtomicU64) {
    let mut dirty = false;
    let mut buf = vec![0u8; RECV_MAX];
    while !closed.load(Ordering::SeqCst) {
        let (timeout, answers_fd) = fleetd_infra::dutyio::fold("proxyaddr", || {
            let mut c = hold(core);
            c.tick(dirty);
            c.completed = Some((c.clock)());
            *hold(completed) = c.completed;
            dirty = false;
            let now = (c.now)();
            c.answers_turn(|a, host| a.tick(now, host));
            let mut due = c.deadline();
            let mut fd = None;
            if let Some(a) = c.answers.as_ref() {
                if a.wants_fd(now) {
                    fd = a.raw_fd();
                }
                if let Some(more) = a.deadline(now) {
                    due = due.min(more);
                }
            }
            (wait_duration(due, now), fd)
        });
        let mut watched = vec![bell.as_raw_fd(), sock.raw_fd()];
        watched.extend(answers_fd);
        waits.fetch_add(1, Ordering::SeqCst);
        let Ok(mut ready) = readable(&watched, Some(timeout)) else { break };
        if closed.load(Ordering::SeqCst) {
            break;
        }
        if let Some(fd) = answers_fd.filter(|fd| ready.contains(fd)) {
            let _ = fd;
            hold(core).answers_turn(|a, _| a.readable());
        }
        // One ready batch, not one census per notification. Stop at the deadline even in a storm.
        while ready.contains(&sock.raw_fd()) && !closed.load(Ordering::SeqCst) {
            match fleetd_infra::dutyio::fold("proxyaddr", || sock.recv(&mut buf)) {
                Ok(n) => dirty = dirty || n > 0,
                Err(e) if netlink::is_overrun(&e) => {
                    dirty = true;
                    break;
                }
                Err(e) => {
                    hold(core).error = Some(format!("the netlink socket does not read ({e})"));
                    return;
                }
            }
            {
                let c = hold(core);
                if (c.now)() >= c.deadline() {
                    break;
                }
            }
            ready = match readable(&[bell.as_raw_fd(), sock.raw_fd()], Some(Duration::ZERO)) {
                Ok(r) => r,
                Err(_) => return,
            };
        }
    }
}
