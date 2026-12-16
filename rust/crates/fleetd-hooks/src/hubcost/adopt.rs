//! The scope without a process: the resident's adopt thread (`hub_cost.scope_adopt`, gen3 `2d0a1f4b60` + `77190698ec`).
//!
//! A call's first line writes one ask line to `<state_root>/.state/hub-cost/.adopt` with shell builtins; this thread
//! validates the ask (unit name + CRC32 nonce, allowed properties with no duplicates, integer wire bounds,
//! `CollectMode == inactive-or-failed`, and `/proc/<pid>/cmdline` running `<traps>/scripts/<tool_use_id>.sh`) and asks
//! the user systemd manager over a peer-to-peer D-Bus connection (`super::sdbus`) that it closes once the asks it read
//! are answered. The manager sends every unit's change to each open connection and unloads no finished unit while one
//! of them has not read its share, so a connection kept between asks stops the cleanup of every scope on the box.
//!
//! `HooksDuty` / `SnapshotClock` is the ONE starter (`14d5be5362e7`): `hubcost_trap` never starts an adopt thread or
//! creates `.adopt`. On stop (`request_stop` / `Drop`) or when `hub_cost.scope_adopt` is false, the FIFO is unlinked
//! (only if it is a FIFO) so no later call blocks writing to an unread pipe. Each thread makes its own FIFO and its
//! stop unlinks only that one: a new front starts before the front it replaces stops.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use fleetd_infra::fs::{create_fifo, open_fifo_rdwr, open_fifo_wronly_nonblock, read_no_follow};
use serde_json::Value;

use super::sdbus::{DbusVal, Manager, ScopeProp, SdbusError};
use super::setting;

pub const ADOPT_FIFO: &str = ".adopt";
pub const SCRIPTS_DIR: &str = "scripts";
pub const ADOPT_LINE_MAX: usize = 4096;

/// Allowed properties a call's first line may ask the adopt thread for, and each one's D-Bus signature.
/// Includes gen5's `TasksMax` (`hub_cost.scope_tasks_max`) alongside gen3's call-scope properties.
fn allowed_prop_sig(name: &str) -> Option<&'static str> {
    match name {
        "PIDs" => Some("au"),
        "Slice" | "CollectMode" => Some("s"),
        "RuntimeMaxUSec"
        | "CPUQuotaPerSecUSec"
        | "CPUQuotaPeriodUSec"
        | "MemoryHigh"
        | "IOWeight"
        | "TasksMax" => Some("t"),
        _ => None,
    }
}

fn is_safe_path_str(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'+' | b'-'))
}

fn is_safe_tool_use_id(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains('/')
        && !s.contains("..")
        && is_safe_path_str(s)
}

fn is_adopt_value(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

fn is_adopt_slice(s: &str) -> bool {
    s.ends_with(".slice") && s.len() > ".slice".len() && is_adopt_value(s)
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// IEEE CRC32 over UTF-8 bytes, matching `rules/hub_cost.ts` `crc32Utf8` and Python's `zlib.crc32`.
pub fn crc32_utf8(s: &str) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in s.as_bytes() {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// A validated adopt ask ready for `StartTransientUnit`.
#[derive(Clone, Debug, PartialEq)]
pub struct AdoptAsk {
    pub unit: String,
    pub pid: u32,
    pub props: Vec<ScopeProp>,
}

/// Validate one ask line `<tool_use_id> <unit> <n> <property> <signature> <value>...` against `folder` and `proc_root`
/// (gen3 `hubcost._adopt_ask` with all `77190698ec` boundary checks).
pub fn parse_adopt_ask(line: &str, folder: &Path, proc_root: &Path) -> Option<AdoptAsk> {
    let words: Vec<&str> = line.split_whitespace().collect();
    if words.len() < 3 || !is_safe_tool_use_id(words[0]) {
        return None;
    }
    let tool_use_id = words[0];
    let unit = words[1];
    let rest = &words[2..];

    let inner = unit.strip_prefix("fleet-call-")?.strip_suffix(".scope")?;
    let (pid_str, nonce_str) = inner.split_once('-')?;
    if !is_ascii_digits(pid_str) || !is_ascii_digits(nonce_str) {
        return None;
    }
    let pid: u32 = pid_str.parse().ok()?;
    if pid == 0 {
        return None;
    }
    let nonce: u32 = nonce_str.parse().ok()?;
    if nonce != (crc32_utf8(tool_use_id) & 0x0FFF_FFFF) {
        return None;
    }

    if !is_ascii_digits(rest[0]) {
        return None;
    }
    let count: usize = rest[0].parse().ok()?;
    if count > 16 {
        return None;
    }

    let mut at = 1usize;
    let mut props = Vec::with_capacity(count);
    let mut seen = BTreeSet::new();
    let mut seen_pids: Option<Vec<u32>> = None;
    let mut seen_slice: Option<String> = None;

    for _ in 0..count {
        if at + 2 > rest.len() {
            return None;
        }
        let name = rest[at];
        let sig = rest[at + 1];
        if allowed_prop_sig(name) != Some(sig) || !seen.insert(name) {
            return None;
        }
        if sig == "au" {
            let n_str = *rest.get(at + 2)?;
            if !is_ascii_digits(n_str) {
                return None;
            }
            let n: usize = n_str.parse().ok()?;
            if n > 16 || at + 3 + n > rest.len() {
                return None;
            }
            let mut nums = Vec::with_capacity(n);
            for &v_str in &rest[at + 3..at + 3 + n] {
                if !is_ascii_digits(v_str) {
                    return None;
                }
                let num: u32 = v_str.parse().ok()?;
                if num == 0 {
                    return None;
                }
                nums.push(num);
            }
            if name == "PIDs" {
                seen_pids = Some(nums.clone());
            }
            props.push(ScopeProp {
                name: name.to_string(),
                sig: sig.to_string(),
                value: DbusVal::Array(nums.into_iter().map(DbusVal::U32).collect()),
            });
            at += 3 + n;
        } else {
            let val_str = *rest.get(at + 2)?;
            if !is_adopt_value(val_str) {
                return None;
            }
            let value = if sig == "t" {
                if !is_ascii_digits(val_str) {
                    return None;
                }
                let num: u64 = val_str.parse().ok()?;
                DbusVal::U64(num)
            } else {
                if name == "CollectMode" && val_str != "inactive-or-failed" {
                    return None;
                }
                if name == "Slice" {
                    seen_slice = Some(val_str.to_string());
                }
                DbusVal::Str(val_str.to_string())
            };
            props.push(ScopeProp {
                name: name.to_string(),
                sig: sig.to_string(),
                value,
            });
            at += 3;
        }
    }

    if at != rest.len() {
        return None;
    }
    if seen_pids.as_deref() != Some(&[pid]) {
        return None;
    }
    if !seen_slice.as_deref().is_some_and(is_adopt_slice) {
        return None;
    }

    // Verify `/proc/<pid>/cmdline` runs THIS call's wrapper script (`argv[1]` or `argv[2]`).
    let cmdline_path = proc_root.join(pid.to_string()).join("cmdline");
    let (raw, _) = read_no_follow(&cmdline_path, 8192, false).ok()?;
    let argv: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
    let script = folder.join(SCRIPTS_DIR).join(format!("{tool_use_id}.sh"));
    let expected = script.as_os_str().as_encoded_bytes();
    let matches_script = argv.get(1).is_some_and(|a| *a == expected)
        || argv.get(2).is_some_and(|a| *a == expected);
    if !matches_script {
        return None;
    }

    Some(AdoptAsk {
        unit: unit.to_string(),
        pid,
        props,
    })
}

/// Remove a stale adopt FIFO, ignoring missing paths and never unlinking a non-FIFO (gen3 `77190698ec` `_unlink_fifo`).
pub fn unlink_fifo(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_fifo() {
        let _ = fs::remove_file(path);
    }
}

/// Trait implemented by `sdbus::Manager` and test fakes to make a transient scope.
pub trait ScopeMaker: Send + Sync {
    fn start_transient_unit(&self, unit: &str, props: &[ScopeProp]) -> Result<Option<String>, SdbusError>;
    fn close(&self);
}

impl ScopeMaker for Manager {
    fn start_transient_unit(&self, unit: &str, props: &[ScopeProp]) -> Result<Option<String>, SdbusError> {
        Manager::start_transient_unit(self, unit, props, "fail")
    }

    fn close(&self) {
        Manager::close(self);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdoptStats {
    pub made: u64,
    pub refused: u64,
    pub failed: u64,
    pub last_error: Option<String>,
}

pub struct Handle {
    stop: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    /// The FIFO this thread reads, with the device and inode it had when made.
    fifo: Option<(PathBuf, u64, u64)>,
    wake: Mutex<Option<File>>,
    stats: Arc<Mutex<AdoptStats>>,
    join: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Handle {
    fn idle() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(true)),
            running: Arc::new(AtomicBool::new(false)),
            fifo: None,
            wake: Mutex::new(None),
            stats: Arc::new(Mutex::new(AdoptStats::default())),
            join: Mutex::new(None),
        }
    }

    pub fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn stats(&self) -> AdoptStats {
        self.stats.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Signal the adopt thread to end, unlink the FIFO so no later call writes to an unread pipe, and wake its reader.
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some((path, dev, ino)) = &self.fifo {
            if fs::symlink_metadata(path).is_ok_and(|m| (m.dev(), m.ino()) == (*dev, *ino)) {
                unlink_fifo(path);
            }
        }
        if let Some(ref mut wake) = *self.wake.lock().unwrap_or_else(|e| e.into_inner()) {
            let _ = wake.write_all(b"\n");
        }
    }

    fn stop_and_join(&self) {
        self.request_stop();
        // If another reader shared this FIFO and consumed the first wake newline, pulse again until our reader exits.
        for _ in 0..20 {
            if !self.running.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
            if let Some(ref mut wake) = *self.wake.lock().unwrap_or_else(|e| e.into_inner()) {
                let _ = wake.write_all(b"\n");
            }
        }
        if let Some(h) = self.join.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
        let _ = self.wake.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn flag(settings: &BTreeMap<String, Value>, key: &str, default: bool) -> bool {
    setting(settings, key).and_then(Value::as_bool).unwrap_or(default)
}

fn num(settings: &BTreeMap<String, Value>, key: &str, default: f64) -> f64 {
    setting(settings, key)
        .and_then(Value::as_f64)
        .filter(|f| f.is_finite() && *f > 0.0)
        .unwrap_or(default)
}

/// Start the resident's adopt thread for `state_root` when `hub_cost.scope_adopt` is on and `<state_root>/.state/hub-cost`
/// already exists (`77190698ec` + `14d5be5362e7`). When `hub_cost.scope_adopt` is off, unlinks any stale `.adopt` FIFO.
pub fn spawn_tracked(
    state_root: PathBuf,
    settings: BTreeMap<String, Value>,
    active: Option<mpsc::Sender<()>>,
) -> Handle {
    let folder = state_root.join(".state/hub-cost");
    let fifo = folder.join(ADOPT_FIFO);
    if !flag(&settings, "hub_cost.scope_adopt", true) {
        unlink_fifo(&fifo);
        return Handle::idle();
    }
    let Some(fifo_str) = fifo.to_str() else {
        return Handle::idle();
    };
    if !is_safe_path_str(fifo_str) || !folder.is_dir() {
        return Handle::idle();
    }
    let timeout = fleetd_infra::time::safe_duration_secs(num(&settings, "hub_cost.scope_adopt_wait_s", 0.5).clamp(0.01, 30.0));
    let factory: Arc<dyn Fn() -> Arc<dyn ScopeMaker> + Send + Sync> =
        Arc::new(move || Arc::new(Manager::new(None, timeout)));
    spawn_with_maker(folder, PathBuf::from("/proc"), factory, active).unwrap_or_else(|_| Handle::idle())
}

/// Spawn an adopt thread on `folder/.adopt` using a caller-supplied `ScopeMaker` factory and `proc_root`.
pub fn spawn_with_maker(
    folder: PathBuf,
    proc_root: PathBuf,
    maker_factory: Arc<dyn Fn() -> Arc<dyn ScopeMaker> + Send + Sync>,
    active: Option<mpsc::Sender<()>>,
) -> Result<Handle, String> {
    fs::create_dir_all(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    let fifo = folder.join(ADOPT_FIFO);
    unlink_fifo(&fifo); // an earlier front's: it reads its own pipe until it stops, and calls from now on find ours
    match create_fifo(&fifo, 0o600) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("mkfifo {}: {e}", fifo.display())),
    }
    let meta = fs::symlink_metadata(&fifo).map_err(|e| format!("lstat {}: {e}", fifo.display()))?;
    if !meta.file_type().is_fifo() {
        return Err(format!("{} is not a fifo", fifo.display()));
    }
    let mut rdwr = open_fifo_rdwr(&fifo).map_err(|e| format!("open rdwr {}: {e}", fifo.display()))?;
    let wake = open_fifo_wronly_nonblock(&fifo).map_err(|e| format!("open wake {}: {e}", fifo.display()))?;
    let made = rdwr.metadata().map_err(|e| format!("stat {}: {e}", fifo.display()))?;

    let stop = Arc::new(AtomicBool::new(false));
    let running = Arc::new(AtomicBool::new(true));
    let stats = Arc::new(Mutex::new(AdoptStats::default()));

    let t_stop = Arc::clone(&stop);
    let t_running = Arc::clone(&running);
    let t_stats = Arc::clone(&stats);
    let join = thread::Builder::new()
        .name("hub-cost-adopt".into())
        .spawn(move || {
            let _active = active;
            let mut maker: Option<Arc<dyn ScopeMaker>> = None;
            let mut buf: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 65536];
            loop {
                let n = match rdwr.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                        if t_stop.load(Ordering::SeqCst) {
                            break;
                        }
                        continue;
                    }
                    Err(_) => break,
                };
                if t_stop.load(Ordering::SeqCst) {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&line_bytes);
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Some(ask) = parse_adopt_ask(trimmed, &folder, &proc_root) else {
                        t_stats.lock().unwrap_or_else(|e| e.into_inner()).refused += 1;
                        continue;
                    };
                    let m = maker.get_or_insert_with(&*maker_factory);
                    match m.start_transient_unit(&ask.unit, &ask.props) {
                        Ok(_) => {
                            t_stats.lock().unwrap_or_else(|e| e.into_inner()).made += 1;
                        }
                        Err(e) => {
                            let mut s = t_stats.lock().unwrap_or_else(|e| e.into_inner());
                            s.failed += 1;
                            s.last_error = Some(format!("{}: {e}", ask.unit));
                        }
                    }
                }
                if buf.len() > ADOPT_LINE_MAX {
                    buf.clear(); // no line the trap writes is this long: drop whole, never grow
                }
                if let Some(m) = &maker {
                    m.close();
                }
            }
            t_running.store(false, Ordering::SeqCst);
        })
        .map_err(|e| format!("spawn hub-cost-adopt: {e}"))?;

    Ok(Handle {
        stop,
        running,
        fifo: Some((fifo, made.dev(), made.ino())),
        wake: Mutex::new(Some(wake)),
        stats,
        join: Mutex::new(Some(join)),
    })
}
