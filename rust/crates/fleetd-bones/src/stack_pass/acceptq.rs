//! The front's accept queue, read from the kernel and never from the front: the hub layer's `accept queue <socket>` rows.
//!
//! This reads each listener's accept queue the way `ss -lx` does, over the kernel's sock_diag netlink
//! (fleetd_infra::sockdiag::unix_listeners: UNIX_DIAG_RQLEN). One netlink dump a look; no process, no socket file opened,
//! nothing sent to the front. `/proc/net/unix` names listeners but carries no queue depth, which is why this is netlink.
//!
//!   listeners   `ACCEPT_SOCKETS` (`fleetd.sock`, `fleetd-seat.sock`): socket names under the front's run directory (`<state root>/run`). A name
//!   that is a symlink is read as the listener it points at, and the row is named by the listener's own file
//!   name; two names on one listener are one row.
//!   judge       ok while the queue is at or under `stack.hub.accept_queue_floor`. Above it, the read at least
//!   `stack.hub.accept_trend_s` earlier decides: above the floor then too and not fallen since reads BROKEN;
//!   fallen (draining) reads ok; no such read yet, or the earlier read under the floor, reads unmeasured.
//!   start       the owner of the listener (the resident unit process holding its socket inode in /proc/<pid>/fd, read
//!   only when the queue is above the floor) younger than `stack.hub.accept_start_grace_s`, or, when the
//!   owner is the process serve-phase.json names, a phase other than "ready": unmeasured, never broken.
//!
//! A broken row is a broken hub item, so it reaches the stack's lead the way every hub row does.

use super::look::LookSettings;
use super::{LayerState, StackItem};
use crate::kernel::clock_hm;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

pub const NAME: &str = "accept queue";
/// Read rows a reading carries back: the judge needs one read at least `accept_trend_s` old; this only bounds the ring.
const RING_MAX: usize = 16;

#[derive(Clone, Debug, PartialEq)]
pub struct Phase {
    pub pid: u32,
    pub phase: String,
    pub since: f64,
}

/// Who holds a listener's socket inode: a resident unit's name or None, the pid, and its start age in seconds.
#[derive(Clone, Debug, PartialEq)]
pub struct Owner {
    pub unit: Option<String>,
    pub pid: u32,
    pub age_s: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SocketSample {
    pub path: PathBuf,
    pub inode: Option<u64>,
    pub queue: Option<u64>,
    pub max: Option<u64>,
    pub why: Option<String>,
    pub owner: Option<Owner>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AcceptReading {
    /// Row name (the listener's own file name) to its sample.
    pub sockets: BTreeMap<String, SocketSample>,
    pub phase: Option<Phase>,
    pub why: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AcceptState {
    pub last: Option<AcceptReading>,
    /// [(at, {listener name: queue})] of the looks that read a queue, oldest first.
    pub ring: Vec<(f64, BTreeMap<String, u64>)>,
}

pub type ListenerTable = BTreeMap<String, (u64, u64, u64)>;

/// The live reader: the kernel's sock_diag dump (fleetd_infra::sockdiag).
pub fn unix_listeners() -> io::Result<ListenerTable> {
    fleetd_infra::sockdiag::unix_listeners()
}

pub fn phase(root: &Path) -> Option<Phase> {
    let raw = super::look::read(&root.join("serve-phase.json")).ok()?;
    let doc: serde_json::Value = serde_json::from_str(&raw).ok()?;
    Some(Phase {
        pid: doc.get("pid")?.as_u64()? as u32,
        phase: doc.get("phase")?.as_str()?.to_owned(),
        since: doc.get("since").and_then(|s| s.as_f64()).unwrap_or_default(),
    })
}

/// `os.path.realpath` without requiring the path to exist: canonicalize when it resolves, else the joined path with `.`
/// and `..` folded (a missing socket still names the path a listener would have).
fn realpath(path: &Path) -> PathBuf {
    if let Ok(p) = std::fs::canonicalize(path) {
        return p;
    }
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn sample(
    look: &LookSettings,
    root: &Path,
    read: &dyn Fn() -> io::Result<ListenerTable>,
) -> Option<AcceptReading> {
    if look.accept_sockets.is_empty() {
        return None;
    }
    let mut out = AcceptReading {
        phase: phase(root),
        ..Default::default()
    };
    let table = match read() {
        Ok(t) => t
            .iter()
            .map(|(p, v)| (realpath(Path::new(p)).to_string_lossy().into_owned(), *v))
            .collect::<ListenerTable>(),
        Err(e) => {
            out.why = Some(format!("sock_diag unread: {e}"));
            return Some(out);
        }
    };
    let run = root.join("run");
    let mut seen = std::collections::BTreeSet::new();
    for given in &look.accept_sockets {
        let path = realpath(&run.join(given));
        if !seen.insert(path.clone()) {
            continue; // fleetd-seat.sock -> fleetd.sock: one listener, one row
        }
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        match table.get(path.to_string_lossy().as_ref()) {
            Some(&(inode, queue, max)) => {
                out.sockets.insert(
                    name,
                    SocketSample {
                        path,
                        inode: Some(inode),
                        queue: Some(queue),
                        max: Some(max),
                        why: None,
                        owner: None,
                    },
                );
            }
            None => {
                let why = format!("no listener on {}", path.display());
                out.sockets.insert(
                    name,
                    SocketSample {
                        path,
                        inode: None,
                        queue: None,
                        max: None,
                        why: Some(why),
                        owner: None,
                    },
                );
            }
        }
    }
    Some(out)
}

fn start_age(proc: &Path, pid: u32) -> Option<f64> {
    let raw = super::look::text(&proc.join(pid.to_string()).join("stat"))?;
    let after = raw.rsplit_once(')')?.1;
    let ticks: u64 = after.split_whitespace().nth(19)?.parse().ok()?;
    let up: f64 = super::look::text(&proc.join("uptime"))?.split_whitespace().next()?.parse().ok()?;
    Some((up - ticks as f64 / 100.0).max(0.0))
}

fn holds(proc: &Path, pid: u32, inode: u64) -> bool {
    let want = format!("socket:[{inode}]");
    let fds = match std::fs::read_dir(proc.join(pid.to_string()).join("fd")) {
        Ok(d) => d,
        Err(_) => return false,
    };
    fds.filter_map(|e| e.ok()).any(|fd| {
        std::fs::read_link(fd.path())
            .ok()
            .and_then(|t| t.to_str().map(str::to_owned))
            .is_some_and(|t| t == want)
    })
}

pub fn owner(inode: u64, candidates: &[(Option<String>, u32)], proc: &Path) -> Option<Owner> {
    for (unit, pid) in candidates {
        if *pid != 0 && holds(proc, *pid, inode) {
            return Some(Owner {
                unit: unit.clone(),
                pid: *pid,
                age_s: start_age(proc, *pid),
            });
        }
    }
    None
}

pub fn derive(
    state: &mut AcceptState,
    sample: Option<AcceptReading>,
    at: f64,
    look: &LookSettings,
    candidates: &[(Option<String>, u32)],
    proc: &Path,
) {
    let Some(mut got) = sample else { return };
    let mut row = BTreeMap::new();
    for (name, sock) in &mut got.sockets {
        let Some(queue) = sock.queue else { continue };
        row.insert(name.clone(), queue);
        if queue > look.accept_queue_floor as u64 {
            if let Some(inode) = sock.inode {
                sock.owner = owner(inode, candidates, proc);
            }
        }
    }
    state.ring.push((at, row));
    let keep = 4.0 * look.accept_trend_s.max(look.look_s);
    state.ring.retain(|(t, _)| at - *t <= keep);
    if state.ring.len() > RING_MAX {
        let excess = state.ring.len() - RING_MAX;
        state.ring.drain(..excess);
    }
    state.last = Some(got);
}

fn judge(
    look: &LookSettings,
    name: &str,
    sock: &SocketSample,
    phase: Option<&Phase>,
    ring: &[(f64, BTreeMap<String, u64>)],
    at: f64,
) -> (LayerState, String) {
    let floor = look.accept_queue_floor;
    let queue = sock.queue.unwrap_or_default() as f64;
    if queue <= floor {
        return (
            LayerState::Ok,
            format!("{} waiting unaccepted on {name} (backlog {})", sock.queue.unwrap_or_default(), sock.max.unwrap_or_default()),
        );
    }
    let (unit, pid, age) = match &sock.owner {
        Some(o) => (o.unit.clone(), Some(o.pid), o.age_s),
        None => (None, None, None),
    };
    let who = match pid {
        Some(p) => format!("{} pid {}", unit.as_deref().unwrap_or("owner unit unread"), p),
        None => "owner unread".to_owned(),
    };
    let ours = match (phase, pid) {
        (Some(p), Some(owner_pid)) if p.pid == owner_pid => Some(p),
        _ => None,
    };
    if let Some(p) = ours {
        if p.phase != "ready" {
            return (
                LayerState::Unmeasured,
                format!("{who}: {} waiting on {name} in its start window (serve-phase {})", sock.queue.unwrap_or_default(), p.phase),
            );
        }
    }
    if let Some(a) = age {
        if a < look.accept_start_grace_s {
            return (
                LayerState::Unmeasured,
                format!(
                    "{who}: {} waiting on {name}, {}s after its start (inside {}s)",
                    sock.queue.unwrap_or_default(),
                    a as u64,
                    look.accept_start_grace_s as u64
                ),
            );
        }
    }
    let earlier = ring
        .iter()
        .rev()
        .find(|(t, row)| at - *t >= look.accept_trend_s && row.contains_key(name));
    let said = match ours {
        Some(p) => format!("; serve-phase {} since {}", p.phase, clock_hm(Some(p.since))),
        None => String::new(),
    };
    let Some(&(before_at, ref before_row)) = earlier else {
        return (
            LayerState::Unmeasured,
            format!(
                "{who}: {} waiting unaccepted on {name}, one read above {}; the trend needs a read {}s apart{}",
                sock.queue.unwrap_or_default(),
                floor as u64,
                look.accept_trend_s as u64,
                said
            ),
        );
    };
    let before = before_row[name];
    let gap = at - before_at;
    if (before as f64) <= floor {
        return (
            LayerState::Unmeasured,
            format!(
                "{who}: {} waiting unaccepted on {name}, up from {} {}s ago (first read above {}){}",
                sock.queue.unwrap_or_default(),
                before,
                gap as u64,
                floor as u64,
                said
            ),
        );
    }
    let queue_now = sock.queue.unwrap_or_default();
    if queue_now < before {
        return (
            LayerState::Ok,
            format!(
                "{who}: {} waiting on {name}, draining from {} {}s ago{}",
                queue_now,
                before,
                gap as u64,
                said
            ),
        );
    }
    (
        LayerState::Broken,
        format!(
            "{who}: {} waiting unaccepted on {name}, {} {} {}s ago: it accepts nothing{}",
            queue_now,
            if queue_now > before { "up from" } else { "still" },
            before,
            gap as u64,
            said
        ),
    )
}

pub fn items(state: &AcceptState, look: &LookSettings, at: f64) -> Vec<StackItem> {
    let Some(got) = &state.last else { return Vec::new() };
    let bar = format!(
        "<= {} waiting, or draining over {}s",
        look.accept_queue_floor as u64,
        look.accept_trend_s as u64
    );
    if let Some(why) = &got.why {
        return vec![StackItem::new(NAME, LayerState::Unmeasured, why.clone(), bar)];
    }
    let mut out = Vec::new();
    for (name, sock) in &got.sockets {
        let label = format!("{NAME} {name}");
        if sock.queue.is_none() {
            out.push(StackItem::new(
                label,
                LayerState::Unmeasured,
                sock.why.clone().unwrap_or_else(|| "unread".into()),
                bar.clone(),
            ));
            continue;
        }
        let (state, words) = judge(look, name, sock, got.phase.as_ref(), &state.ring, at);
        out.push(StackItem::new(label, state, words, bar.clone()));
    }
    out
}
