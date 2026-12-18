//! BOUNDS. Never a whole read of a growing log: each file is followed by a cursor ([`fleetd_infra::tail::Tail`]), so a
//! look costs a stat and the bytes appended since, at most `seats.orca_daemon_log_read_bytes` per file per look (the
//! rest is read by the next look), whole lines only: a line still being written is read whole on the next look. A file
//! replaced (a rotation) or cut short (a truncation) is read again from its start; the stamps keep the newest line.
//!
//! UNREADABLE IS UNKNOWN. A log that will not read adds nothing (the map keeps what earlier looks read), and a pid whose
//! birth will not read leads nothing: the leader is `None`, never a guess.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use fleetd_infra::tail::Tail;

use crate::census::{ProcFs, RealProc};

pub const DAEMON_LOG: [&str; 2] = ["logs", "daemon.log"];
pub const ROTATED: &str = ".1";
const PTY_EVENT: &[u8] = b"\"session-created\"";
const USER_HZ: f64 = 100.0;

/// {ptyId: (pid, created epoch s)}.
pub type Leaders = HashMap<String, (i64, f64)>;

/// The daemon log under Orca's user-data dir, already home-expanded.
pub fn daemon_log(user_data: &str) -> PathBuf {
    DAEMON_LOG.iter().fold(PathBuf::from(user_data), |path, part| path.join(part))
}

const CURSOR_RACY_S: f64 = 2.0;
const HEAD_READ_BUF_BYTES: usize = 512;
type CursorStamp = (u64, u64, u64, u32, i128, i128);

fn cursor_stat(path: &Path) -> Option<(CursorStamp, bool)> {
    use std::os::unix::fs::MetadataExt;
    // Follow symlinks on purpose, matching `head_of` and `Tail::read`.
    let m = std::fs::metadata(path).ok()?;
    if !m.is_file() {
        return None;
    }
    let mtime_ns = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
    let ctime_ns = i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec());
    let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
    let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
        .max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
    let settled = now - changed >= CURSOR_RACY_S;
    Some(((m.dev(), m.ino(), m.len(), m.mode(), mtime_ns, ctime_ns), settled))
}

/// A cursor on one of the log's names that also knows the generation it is reading by its first line.
struct Cursor {
    path: PathBuf,
    tail: Tail,
    head: Vec<u8>,
    last_stamp: Option<CursorStamp>,
}

impl Cursor {
    fn new(path: &Path) -> Self {
        Cursor { path: path.to_path_buf(), tail: Tail::new(path), head: Vec::new(), last_stamp: None }
    }

    /// The whole lines appended since the last look, at most `max` bytes; a new generation is read from its start.
    fn read(&mut self, max: u64) -> io::Result<Vec<u8>> {
        let before = cursor_stat(&self.path);
        if self.tail.at() > 0 && !self.head.is_empty() {
            if let Some((stamp, true)) = before {
                if self.last_stamp == Some(stamp) && self.tail.at() == stamp.2 {
                    return Ok(Vec::new());
                }
            }
            let now = match head_of(&self.path, max) {
                Ok(now) => now,
                Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(err) => {
                    self.last_stamp = None;
                    return Err(err);
                }
            };
            if now != self.head {
                let path = self.path.clone();
                *self = Cursor::new(&path);
            }
        }
        let delta = match self.tail.read(max) {
            Ok(delta) => delta,
            Err(err) => {
                self.last_stamp = None;
                return Err(err);
            }
        };
        if delta.reset {
            self.head.clear();
        }
        // A cursor past 0 has read a whole first line, so the head is that line.
        if self.head.is_empty() && self.tail.at() > 0 {
            self.head = head_of(&self.path, max)?;
        }
        self.last_stamp = match before {
            Some((stamp, true))
                if self.tail.at() == stamp.2
                    && !self.head.is_empty()
                    && cursor_stat(&self.path).is_some_and(|(after, settled)| settled && after == stamp) =>
            {
                Some(stamp)
            }
            _ => None,
        };
        Ok(delta.bytes)
    }
}

/// A file's first line, its newline included, read to at most `max` bytes (fewer when the file is shorter or has no newline that early).
fn head_of(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let linked = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_symlink(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,   // the open below answers a missing file
        Err(err) => return Err(err),
    };
    let file = if linked {
        if !std::fs::metadata(path)?.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{}: not a regular file", path.display())));
        }
        std::fs::File::open(path)?
    } else {
        fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)?
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{}: not a regular file", path.display())));
    }
    let mut head = Vec::new();
    io::BufReader::with_capacity(HEAD_READ_BUF_BYTES, file.take(max)).read_until(b'\n', &mut head)?;
    Ok(head)
}

/// What one log keeps between looks: a cursor on each of its two names, and the map they built.
struct Held {
    rotated: Cursor,
    live: Cursor,
    map: Leaders,
}

/// Each log's own lock, so two logs never wait on each other's disk reads; the map's lock is held only to find it.
static HELD: Mutex<BTreeMap<PathBuf, Arc<Mutex<Held>>>> = Mutex::new(BTreeMap::new());

/// `seats.orca_leaders_max`'s shipped default, for a settings layer that cannot name the key (a test stub).
pub const LEADERS_MAX_DEFAULT: usize = 4096;

/// `seats.orca_leaders_max` as the last look read it, for the census (0 until a look).
static LEADERS_MAX: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn pty_leaders(log: &Path, max_bytes: u64, keep: usize) -> Leaders {
    LEADERS_MAX.store(keep, std::sync::atomic::Ordering::Relaxed);
    let one = {
        let mut all = HELD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(all.entry(log.to_path_buf()).or_insert_with(|| {
            let mut rotated = log.as_os_str().to_owned();
            rotated.push(ROTATED);
            Arc::new(Mutex::new(Held { rotated: Cursor::new(Path::new(&rotated)), live: Cursor::new(log), map: Leaders::new() }))
        }))
    };
    let mut guard = one.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let held = &mut *guard;
    for cursor in [&mut held.rotated, &mut held.live] {
        let bytes = match cursor.read(max_bytes) {
            Ok(bytes) => bytes,
            Err(_) => continue,
        };
        for line in bytes.split(|b| *b == b'\n') {
            if let Some((pty, pid, at)) = created(line) {
                if held.map.get(&pty).is_none_or(|old| old.1 <= at) {
                    held.map.insert(pty, (pid, at));
                }
            }
        }
    }
    keep_newest(&mut held.map, keep);
    held.map.clone()
}

/// Drop the ptys created longest ago until at most `keep` remain.
fn keep_newest(map: &mut Leaders, keep: usize) {
    if map.len() <= keep {
        return;
    }
    let mut stamps: Vec<f64> = map.values().map(|(_, at)| *at).collect();
    stamps.sort_by(|a, b| b.total_cmp(a));
    let floor = stamps[keep.saturating_sub(1).min(stamps.len() - 1)];
    map.retain(|_, (_, at)| *at >= floor);
    // Equal stamps at the floor may leave more than `keep`: drop by pty id, oldest stamp first, to the bound.
    if map.len() > keep {
        let mut order: Vec<(f64, String)> = map.iter().map(|(pty, (_, at))| (*at, pty.clone())).collect();
        order.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_, pty) in order.into_iter().take(map.len() - keep) {
            map.remove(&pty);
        }
    }
}

fn created(line: &[u8]) -> Option<(String, i64, f64)> {
    if !line.windows(PTY_EVENT.len()).any(|w| w == PTY_EVENT) {
        return None;
    }
    let event: serde_json::Value = serde_json::from_slice(line).ok()?;
    let at = parse_stamp(event.get("ts")?.as_str()?)?;
    let pty = event.get("sessionId")?.as_str().filter(|p| !p.is_empty())?;
    // A JSON integer only: Python's `type(pid) is int` refuses a float and a bool.
    let pid = match event.get("pid")? {
        serde_json::Value::Number(n) => n.as_i64().filter(|p| *p > 0)?,
        _ => return None,
    };
    Some((pty.to_owned(), pid, at))
}

pub fn parse_stamp(stamp: &str) -> Option<f64> {
    let stamp = stamp.strip_suffix('Z').unwrap_or(stamp);
    let (whole, frac) = stamp.split_once('.').unwrap_or((stamp, ""));
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let frac: f64 = format!("0.{}", if frac.is_empty() { "0" } else { frac }).parse().ok()?;
    Some(fleetd_infra::time::strptime_epoch(whole)? as f64 + frac)
}

/// Is the terminal read time still at startup? Allow only the rounding of btime (whole seconds) and the start tick,
/// not the configurable slack for matching daemon records to pids. Linux coalesces tty access time updates, so a
/// matching time alone cannot rule out recent input: the caller must also check the screen.
pub(super) fn read_time_at_start(pid: i64, proc_root: &Path) -> bool {
    let born = born_with_boot(pid, proc_root, boot_time_of(proc_root));
    let read = std::fs::metadata(proc_root.join(pid.to_string()).join("fd/0")).and_then(|m| m.accessed()).ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok());
    matches!((born, read), (Some(born), Some(read)) if (read.as_secs_f64() - born).abs() <= 1.0 + 1.0 / USER_HZ)
}

fn born_with_boot(pid: i64, proc_root: &Path, boot: Option<f64>) -> Option<f64> {
    #[cfg(target_os = "macos")]
    if proc_root == Path::new("/proc") {
        let _ = boot;
        let pid_u32 = u32::try_from(pid).ok()?;
        return fleetd_infra::proc::macos_bsdinfo(pid_u32)
            .ok()
            .flatten()
            .map(|info| info.start_epoch_secs());
    }
    let boot = boot?;
    let pid = i32::try_from(pid).ok()?;
    let raw = match (RealProc { root: proc_root.to_path_buf() }).file(pid, "stat") {
        Ok(raw) => raw,
        Err(_) => return None,
    };
    let right = raw.iter().rposition(|b| *b == b')')?;
    let ticks: f64 = raw
        .get(right + 2..)?
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty())
        .nth(19)
        .and_then(|field| std::str::from_utf8(field).ok()?.parse::<f64>().ok().filter(|v| v.is_finite()))?;
    Some(boot + ticks / USER_HZ)
}

/// Read `<proc_root>/stat`'s `btime` once per batch; for the real `/proc`, the kernel's boot timestamp is immutable
/// for the lifetime of the host boot, so it is read once per process.
pub fn boot_time_of(proc_root: &Path) -> Option<f64> {
    if proc_root == Path::new("/proc") {
        static REAL_BOOT: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
        if let Some(&b) = REAL_BOOT.get() {
            return Some(b);
        }
        #[cfg(target_os = "macos")]
        let b = fleetd_infra::proc::host_boot_epoch()?;
        #[cfg(not(target_os = "macos"))]
        let b = boot_time(proc_root).ok()?;
        let _ = REAL_BOOT.set(b);
        return Some(b);
    }
    boot_time(proc_root).ok()
}

/// `/proc/stat`'s `btime` line: the boot's epoch second.
fn boot_time(proc_root: &Path) -> io::Result<f64> {
    use std::io::Read;
    let path = proc_root.join("stat");
    let file = fleetd_infra::fs::open_no_follow(&path, std::fs::OpenOptions::new().read(true), true)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{}: not a regular file", path.display())));
    }
    for line in io::BufReader::new(file.take(1 << 20)).lines() {
        if let Some(value) = line?.strip_prefix("btime ") {
            return value.trim().parse::<f64>().ok().filter(|v| v.is_finite()).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, format!("{}: btime is not a finite number", path.display()))
            });
        }
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, format!("{}: no btime line", path.display())))
}

pub fn leader_of(pty: &str, leaders: &Leaders, slack_s: f64, proc_root: &Path, boot: Option<f64>) -> Option<i64> {
    let (pid, at) = *leaders.get(pty)?;
    let born = born_with_boot(pid, proc_root, boot)?;
    ((born - at).abs() <= slack_s).then_some(pid)
}

/// The pty leaders held per Orca daemon log: one map per log, each pty's newest session-created line, at most
/// `seats.orca_leaders_max` a log.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{peek, shallow_hash, take_sampled, HeapSize, Reading};
    let reading = Reading::new("seats.host.leaders", "host/leaders.rs:HELD", "seats.orca_leaders_max");
    let reading = match LEADERS_MAX.load(std::sync::atomic::Ordering::Relaxed) {
        0 => reading,
        max => reading.bound(max),
    };
    let logs: Vec<Arc<Mutex<Held>>> = match peek(&HELD) {
        Ok(held) => held.values().cloned().collect(),
        Err(why) => return vec![reading.skipped(why)],
    };
    let (mut ptys, mut bytes, mut sampled) = (0usize, 0usize, false);
    for log in logs {
        match peek(&log) {
            Ok(held) => {
                ptys += held.map.len();
                bytes += shallow_hash(&held.map) + held.rotated.head.capacity() + held.live.head.capacity() + held.rotated.path.heap_bytes() + held.live.path.heap_bytes();
                sampled |= take_sampled();
            }
            Err(why) => return vec![reading.entries(ptys).skipped(why)],
        }
    }
    let reading = reading.entries(ptys).bytes(bytes as u64);
    vec![if sampled { reading.estimate() } else { reading }]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Past `seats.orca_leaders_max` the ptys created longest ago go first, ties by id, to exactly the bound.
    #[test]
    fn the_pty_map_keeps_the_newest_ptys_to_its_bound() {
        let mut map: Leaders = (0..10).map(|i| (format!("p{i}"), (100 + i as i64, i as f64))).collect();
        map.insert("tie-a".into(), (1, 7.0));
        keep_newest(&mut map, 3);
        let mut kept: Vec<&str> = map.keys().map(String::as_str).collect();
        kept.sort();
        assert_eq!(kept, vec!["p8", "p9", "tie-a"], "{map:?}");
        keep_newest(&mut map, 5);
        assert_eq!(map.len(), 3, "under the bound nothing goes");
        let kinds: Vec<String> = census().into_iter().map(|r| r.bound_kind).collect();
        assert_eq!(kinds, vec!["seats.orca_leaders_max".to_string()]);
    }

    #[test]
    fn stamps_read_as_timegm_and_refuse_what_strptime_refuses() {
        assert_eq!(parse_stamp("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(parse_stamp("2026-11-14T19:58:20.649Z"), Some(1_794_686_300.649));
        assert_eq!(parse_stamp("2024-02-29T00:00:00Z"), Some(1_709_164_800.0));
        for bad in ["2026-13-14T19:58:20Z", "2026-02-29T00:00:00Z", "2026-11-14 19:58:20Z", "2026-11-14T24:00:00Z",
                    "26-11-14T00:00:00Z", "2026-11-14T00:00:00.5aZ", ""] {
            assert_eq!(parse_stamp(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_a_whole_session_created_line_names_a_leader() {
        use serde_json::{json, Value};
        let line = |pid: Value, pty: Value| {
            json!({"src": "daemon", "event": "session-created", "pid": pid, "sessionId": pty, "ts": "2026-11-14T00:00:00Z"})
                .to_string()
        };
        assert_eq!(created(line(json!(10), json!("p")).as_bytes()), Some(("p".into(), 10, 1_794_614_400.0)));
        for bad in [line(json!(10.0), json!("p")), line(json!(true), json!("p")), line(json!(0), json!("p")),
                    line(json!(-3), json!("p")), line(json!(10), json!("")), line(json!(10), json!(7)),
                    line(json!(10), json!("p")).replace("session-created", "session-attached")] {
            assert_eq!(created(bad.as_bytes()), None, "{bad}");
        }
        assert_eq!(created(br#"{"event":"session-created","pid":10,"sessionId":"p"}"#), None, "no stamp");
    }

    #[test]
    fn parse_stamp_rejects_repeated_z_and_boot_time_rejects_non_finite() {
        assert_eq!(parse_stamp("2026-11-14T00:00:00ZZZ"), None);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("leaders-hardening-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for bad in ["btime NaN\n", "btime inf\n", "btime -inf\n"] {
            std::fs::write(dir.join("stat"), bad).unwrap();
            assert!(boot_time(&dir).is_err(), "non-finite {bad:?} must fail");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
