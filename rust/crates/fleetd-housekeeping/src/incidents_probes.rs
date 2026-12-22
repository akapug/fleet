//! Compact native probes and repairs for Duty 13's resident incident watch (`incidents.rs`).
//!
//! All file reads use `fleetd_infra::fs` bounded no-follow helpers; all subprocess calls use
//! `fleetd_infra::child::bounded`. Linux-specific live readers (`/proc`, `/sys`, `systemctl`)
//! compile cleanly on non-Linux hosts via `#[cfg(target_os = "linux")]` stubs.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

const INCIDENT_CACHE_MAX_ENTRIES: usize = 4;
const HOOK_DRIFT_CACHE_CAP: usize = 256;
const LOGIN_EXPIRY_CACHE_CAP: usize = 64;
const BASELOAD_LOG_CACHE_CAP: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StatStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
}

#[cfg(unix)]
fn stat_stamp_from_meta(m: &fs::Metadata) -> StatStamp {
    use std::os::unix::fs::MetadataExt as _;
    StatStamp {
        dev: m.dev(),
        ino: m.ino(),
        len: m.len(),
        mtime_sec: m.mtime(),
        mtime_nsec: m.mtime_nsec(),
        ctime_sec: m.ctime(),
        ctime_nsec: m.ctime_nsec(),
    }
}

#[cfg(not(unix))]
fn stat_stamp_from_meta(m: &fs::Metadata) -> StatStamp {
    let (s, ns) = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos() as i64));
    StatStamp {
        dev: 0,
        ino: 0,
        len: m.len(),
        mtime_sec: s,
        mtime_nsec: ns,
        ctime_sec: s,
        ctime_nsec: ns,
    }
}

fn path_stamp(path: &Path) -> Option<StatStamp> {
    let m = fs::symlink_metadata(path).ok()?;
    Some(stat_stamp_from_meta(&m))
}

fn regular_file_stamp(path: &Path) -> Option<StatStamp> {
    let m = fs::symlink_metadata(path).ok()?;
    m.file_type().is_file().then(|| stat_stamp_from_meta(&m))
}

struct CachedReleaseUnits {
    root: PathBuf,
    routes_stamp: Option<StatStamp>,
    duties_stamp: Option<StatStamp>,
    rendered_timers: Vec<String>,
    dropped_units: BTreeSet<String>,
}

static RELEASE_UNITS_CACHE: OnceLock<Mutex<Vec<CachedReleaseUnits>>> = OnceLock::new();

fn release_units_cache() -> &'static Mutex<Vec<CachedReleaseUnits>> {
    RELEASE_UNITS_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "housekeeping.incidents.release_units_cache",
                "incidents_probes.rs:RELEASE_UNITS_CACHE",
                "stat-keyed release routes.json and unit_duties.json cache",
            )
            .bound(INCIDENT_CACHE_MAX_ENTRIES);
            let Some(held) = RELEASE_UNITS_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        Mutex::new(Vec::new())
    })
}

fn load_release_units_cached(root: &Path) -> (Vec<String>, BTreeSet<String>) {
    let routes_path = root.join("routes.json");
    let duties_path = root.join("scripts").join("unit_duties.json");
    let routes_stamp = path_stamp(&routes_path);
    let duties_stamp = path_stamp(&duties_path);
    if let Ok(held) = release_units_cache().lock() {
        if let Some(hit) = held.iter().find(|e| {
            e.root == root && e.routes_stamp == routes_stamp && e.duties_stamp == duties_stamp
        }) {
            return (hit.rendered_timers.clone(), hit.dropped_units.clone());
        }
    }
    let read_json = |p: &Path| -> Value {
        read_regular(p)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null)
    };
    let rendered_timers: Vec<String> = read_json(&routes_path)
        .get("timers")
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .map(|(name, row)| {
                    format!(
                        "{}.timer",
                        row.get("unit").and_then(Value::as_str).unwrap_or(name)
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let mut dropped_units = BTreeSet::new();
    if let Some(units_obj) = read_json(&duties_path)
        .get("units")
        .and_then(Value::as_object)
    {
        for (base, row) in units_obj {
            if row.get("owner").and_then(Value::as_str) == Some("DROPPED") {
                for kind in row
                    .get("kinds")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    dropped_units.insert(format!("{base}.{kind}"));
                }
            }
        }
    }
    if let Ok(mut held) = release_units_cache().lock() {
        held.retain(|e| e.root != root);
        if held.len() >= INCIDENT_CACHE_MAX_ENTRIES {
            held.remove(0);
        }
        held.push(CachedReleaseUnits {
            root: root.to_path_buf(),
            routes_stamp,
            duties_stamp,
            rendered_timers: rendered_timers.clone(),
            dropped_units: dropped_units.clone(),
        });
    }
    (rendered_timers, dropped_units)
}

struct CachedSeatRecords {
    key: (PathBuf, Option<PathBuf>),
    dir_stamps: Vec<(PathBuf, Option<StatStamp>)>,
    file_stamps: Vec<(PathBuf, Option<StatStamp>)>,
    records: BTreeMap<String, serde_json::Map<String, Value>>,
}

static ACTIVE_SEAT_RECORDS_CACHE: OnceLock<Mutex<Vec<CachedSeatRecords>>> = OnceLock::new();

fn active_seat_records_cache() -> &'static Mutex<Vec<CachedSeatRecords>> {
    ACTIVE_SEAT_RECORDS_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "housekeeping.incidents.active_seat_records_cache",
                "incidents_probes.rs:ACTIVE_SEAT_RECORDS_CACHE",
                "stat-keyed active seat records cache for incidents probes",
            )
            .bound(INCIDENT_CACHE_MAX_ENTRIES);
            let Some(held) = ACTIVE_SEAT_RECORDS_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        Mutex::new(Vec::new())
    })
}

struct CachedBudgetsDuties {
    path: PathBuf,
    stamp: Option<StatStamp>,
    duties: Option<Vec<Value>>,
}

static BUDGETS_DUTIES_CACHE: OnceLock<Mutex<Vec<CachedBudgetsDuties>>> = OnceLock::new();

fn budgets_duties_cache() -> &'static Mutex<Vec<CachedBudgetsDuties>> {
    BUDGETS_DUTIES_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "housekeeping.incidents.budgets_duties_cache",
                "incidents_probes.rs:BUDGETS_DUTIES_CACHE",
                "stat-keyed checks/budgets.json duties cache",
            )
            .bound(INCIDENT_CACHE_MAX_ENTRIES);
            let Some(held) = BUDGETS_DUTIES_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        Mutex::new(Vec::new())
    })
}

fn load_budgets_duties_cached(repo: &Path) -> Option<Vec<Value>> {
    let path = repo.join("checks/budgets.json");
    let stamp = path_stamp(&path);
    if let Ok(held) = budgets_duties_cache().lock() {
        if let Some(hit) = held.iter().find(|e| e.path == path && e.stamp == stamp) {
            return hit.duties.clone();
        }
    }
    let duties = read_no_follow(&path, 256 * 1024, false)
        .ok()
        .and_then(|(bytes, _)| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|doc| doc.get("duties").and_then(Value::as_array).cloned());
    if let Ok(mut held) = budgets_duties_cache().lock() {
        held.retain(|e| e.path != path);
        if held.len() >= INCIDENT_CACHE_MAX_ENTRIES {
            held.remove(0);
        }
        held.push(CachedBudgetsDuties {
            path,
            stamp,
            duties: duties.clone(),
        });
    }
    duties
}

use fleetd_infra::fs::{read_no_follow, read_regular};
use fleetd_infra::time::UtcTimestamp;
use serde_json::Value;

use crate::incidents::{HogCandidate, LeadSample, PressureReading, ProbeReading, QuotaRoom, RepairResult, Status};

const MIB: u64 = 1 << 20;

/// Read `/proc/pressure/{io,memory}` `full avg10` values on Linux (returns `None` on non-Linux
/// or when PSI files are absent/unreadable).
pub fn read_host_pressure(pressure_dir: &Path) -> Option<PressureReading> {
    let parse_full_avg10 = |name: &str| -> Option<f64> {
        let bytes = read_no_follow(&pressure_dir.join(name), 4096, false).ok()?.0;
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            if !line.starts_with("full ") {
                continue;
            }
            for tok in line.split_whitespace() {
                if let Some(val) = tok.strip_prefix("avg10=") {
                    if let Ok(x) = val.parse::<f64>() {
                        if x.is_finite() {
                            return Some(x);
                        }
                    }
                }
            }
        }
        None
    };
    let io = parse_full_avg10("io");
    let mem = parse_full_avg10("memory");
    if io.is_none() && mem.is_none() {
        return None;
    }
    Some(PressureReading {
        io_full_avg10: io.unwrap_or(0.0),
        memory_full_avg10: mem.unwrap_or(0.0),
    })
}

/// Live host PSI reader (Linux `/proc/pressure`, `None` on non-Linux).
pub fn live_host_pressure() -> Option<PressureReading> {
    #[cfg(target_os = "linux")]
    {
        read_host_pressure(Path::new("/proc/pressure"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Follow-symlink `(dev, ino)` identity (matches POSIX `[ a -ef b ]`).
#[cfg(unix)]
fn followed_dev_ino(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let md = fs::metadata(path)?;
    Ok((md.dev(), md.ino()))
}

#[cfg(not(unix))]
fn followed_dev_ino(path: &Path) -> std::io::Result<(u64, u64)> {
    let _ = fs::metadata(path)?;
    Ok((0, 0))
}

fn describe_stomper(local_bin: &Path) -> String {
    let target = match fs::read_link(local_bin) {
        Ok(t) => t.display().to_string(),
        Err(_) => local_bin.display().to_string(),
    };
    let mtime = fs::symlink_metadata(local_bin)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .map(|s| format!("mtime={s}"))
        .unwrap_or_else(|| "mtime=unknown".into());
    format!("{target} ({mtime})")
}

/// Whether `local_bin` is provably the Grok program's own link, the one state the repair may act on: a link that names a
/// path inside the Grok folder (`grok_bin`'s grandparent) and no longer leads anywhere. A file, a link to another program,
/// a link walking through `..`, or nothing at all is the user's to settle.
fn agent_link_is_ours(grok_bin: &Path, local_bin: &Path) -> bool {
    let (Ok(target), Some(folder)) = (fs::read_link(local_bin), grok_bin.parent().and_then(Path::parent)) else {
        return false;
    };
    !folder.as_os_str().is_empty()
        && !target.components().any(|c| c == std::path::Component::ParentDir)
        && local_bin.parent().is_some_and(|dir| dir.join(&target).starts_with(folder))
        && matches!(fs::metadata(local_bin), Err(e) if e.kind() == ErrorKind::NotFound)
}

/// Native probe for `agent-link-stomped`: checks whether `local_bin` (`~/.local/bin/agent`) resolves
/// to the same file `(dev, ino)` as `grok_bin` (`~/.grok/bin/agent`).
/// If `grok_bin` does not exist, returns UNKNOWN ("not read") rather than silent GREEN. A RED the repair may not touch
/// ([`agent_link_is_ours`]) carries `elsewhere_only`: it is reported once and left as it is.
pub fn probe_agent_link(grok_bin: &Path, local_bin: &Path) -> ProbeReading {
    let mut reading = read_agent_link(grok_bin, local_bin);
    if reading.status == Status::Red && !agent_link_is_ours(grok_bin, local_bin) {
        reading.detail.push_str("; not a link of Grok's own, left as it is");
        reading.meta = Some(serde_json::json!({"elsewhere_only": true}));
    }
    reading
}

fn read_agent_link(grok_bin: &Path, local_bin: &Path) -> ProbeReading {
    let grok_id = match followed_dev_ino(grok_bin) {
        Ok(id) => id,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return ProbeReading::unknown(format!("not read: {} absent", grok_bin.display()));
        }
        Err(e) => {
            return ProbeReading::unknown(format!("cannot stat {}: {e}", grok_bin.display()));
        }
    };
    match followed_dev_ino(local_bin) {
        Ok(local_id) if local_id == grok_id => {
            ProbeReading::green(format!("{} matches {}", local_bin.display(), grok_bin.display()))
        }
        Ok(_) => {
            let who = describe_stomper(local_bin);
            let mut r = ProbeReading::red(format!(
                "{} stomped by {who} (expected {})",
                local_bin.display(),
                grok_bin.display()
            ));
            r.stomper = Some(who);
            r
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let who = if fs::symlink_metadata(local_bin).is_ok() {
                describe_stomper(local_bin)
            } else {
                "missing".to_string()
            };
            let mut r = ProbeReading::red(format!(
                "{} is {who} (expected {})",
                local_bin.display(),
                grok_bin.display()
            ));
            r.stomper = Some(who);
            r
        }
        Err(e) => ProbeReading::unknown(format!("cannot stat {}: {e}", local_bin.display())),
    }
}

/// Atomic temp-symlink + `rename` repair for `agent-link-stomped`: refuses when `grok_bin` is absent, and touches nothing but
/// Grok's own broken link ([`agent_link_is_ours`]).
pub fn repair_agent_link(grok_bin: &Path, local_bin: &Path) -> RepairResult {
    if !grok_bin.exists() {
        return RepairResult {
            ok: false,
            detail: format!("refused: {} does not exist", grok_bin.display()),
        };
    }
    let Some(parent) = local_bin.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return RepairResult {
            ok: false,
            detail: format!("refused: {} has no parent directory", local_bin.display()),
        };
    };
    if !agent_link_is_ours(grok_bin, local_bin) {
        return RepairResult {
            ok: false,
            detail: format!("refused: {} is not a broken link of Grok's own; left as it is", local_bin.display()),
        };
    }
    let stamp = UtcTimestamp::now().map_or(0, |t| t.unix_parts().0);
    let tmp = parent.join(format!(".agent-link-tmp-{}-{stamp}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    #[cfg(unix)]
    if let Err(e) = std::os::unix::fs::symlink(grok_bin, &tmp) {
        return RepairResult {
            ok: false,
            detail: format!("symlink {}: {e}", tmp.display()),
        };
    }
    #[cfg(not(unix))]
    {
        return RepairResult {
            ok: false,
            detail: "symlink repair unsupported on non-unix".into(),
        };
    }
    match fs::rename(&tmp, local_bin) {
        Ok(()) => RepairResult {
            ok: true,
            detail: format!("repointed {} -> {}", local_bin.display(), grok_bin.display()),
        },
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            RepairResult {
                ok: false,
                detail: format!("rename {} -> {}: {e}", tmp.display(), local_bin.display()),
            }
        }
    }
}

struct CachedHookDrift {
    path: PathBuf,
    stamp: StatStamp,
    drifted: Vec<String>,
}

static HOOK_DRIFT_CACHE: OnceLock<Mutex<Vec<CachedHookDrift>>> = OnceLock::new();

fn hook_drift_cache() -> &'static Mutex<Vec<CachedHookDrift>> {
    HOOK_DRIFT_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "housekeeping.incidents.hook_drift_cache",
                "incidents_probes.rs:HOOK_DRIFT_CACHE",
                "stat-keyed hook home settings.json drift cache",
            )
            .bound(HOOK_DRIFT_CACHE_CAP);
            let Some(held) = HOOK_DRIFT_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        Mutex::new(Vec::new())
    })
}

/// Probe `door.hook_homes` `settings.json` files for hook commands an old fleet left there, by fleet's own paths; a hook
/// the user wrote is never stale.
/// Stat-keyed per config file so unchanged hook homes cost zero file reads and zero JSON parses; unreadable
/// or malformed files are never cached.
pub fn probe_hook_homes_drift(homes: &[PathBuf]) -> ProbeReading {
    if homes.is_empty() {
        return ProbeReading::unknown("not read: no hook homes configured");
    }
    let mut drifted = Vec::new();
    let mut checked = 0usize;
    for home in homes {
        let cfg = home.join("settings.json");
        let pre_stamp = regular_file_stamp(&cfg);
        if let Some(stamp) = pre_stamp {
            if let Ok(held) = hook_drift_cache().lock() {
                if let Some(hit) = held.iter().find(|e| e.path == cfg && e.stamp == stamp) {
                    checked += 1;
                    drifted.extend(hit.drifted.iter().cloned());
                    continue;
                }
            }
        }
        let bytes = match read_regular(&cfg) {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if let Ok(mut held) = hook_drift_cache().lock() {
                    held.retain(|e| e.path != cfg);
                }
                continue;
            }
            Err(e) => {
                if let Ok(mut held) = hook_drift_cache().lock() {
                    held.retain(|e| e.path != cfg);
                }
                drifted.push(format!("{}: unread ({e})", home.display()));
                continue;
            }
        };
        checked += 1;
        let doc: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => {
                if let Ok(mut held) = hook_drift_cache().lock() {
                    held.retain(|e| e.path != cfg);
                }
                drifted.push(format!("{}: malformed JSON ({e})", home.display()));
                continue;
            }
        };
        let mut local_drifted = Vec::new();
        if let Some(hooks) = doc.get("hooks").and_then(Value::as_object) {
            for (event, entries) in hooks {
                for item in entries.as_array().into_iter().flatten() {
                    for hook in item.get("hooks").and_then(Value::as_array).into_iter().flatten() {
                        let cmd = hook.get("command").and_then(Value::as_str).unwrap_or("");
                        if fleetd_seats::seathooks::is_retired_fleet_command(cmd) {
                            local_drifted.push(format!("{} {event}: stale hook command", home.display()));
                        }
                    }
                }
            }
        }
        if let Some(stamp) = pre_stamp {
            if regular_file_stamp(&cfg) == Some(stamp) {
                if let Ok(mut held) = hook_drift_cache().lock() {
                    held.retain(|e| e.path != cfg);
                    if held.len() >= HOOK_DRIFT_CACHE_CAP {
                        held.remove(0);
                    }
                    held.push(CachedHookDrift {
                        path: cfg,
                        stamp,
                        drifted: local_drifted.clone(),
                    });
                }
            }
        }
        drifted.extend(local_drifted);
    }
    if !drifted.is_empty() {
        ProbeReading::red(drifted.into_iter().take(6).collect::<Vec<_>>().join("; "))
    } else if checked == 0 {
        ProbeReading::unknown("not read: no settings.json found in configured hook homes")
    } else {
        ProbeReading::green(format!("{checked} hook home(s) clean"))
    }
}

/// Decode an HTTP/1.1 `Transfer-Encoding: chunked` body into plain bytes.
fn decode_chunked(mut raw: &[u8]) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::new();
    loop {
        let Some(crlf) = raw.windows(2).position(|w| w == b"\r\n") else {
            return Err("truncated chunk size line");
        };
        let size_line = std::str::from_utf8(&raw[..crlf]).map_err(|_| "invalid chunk size utf8")?;
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let len = usize::from_str_radix(hex, 16).map_err(|_| "invalid chunk size hex")?;
        raw = &raw[crlf + 2..];
        if len == 0 {
            return Ok(out);
        }
        if raw.len() < len + 2 {
            return Err("truncated chunk payload");
        }
        out.extend_from_slice(&raw[..len]);
        if &raw[len..len + 2] != b"\r\n" {
            return Err("missing chunk CRLF terminator");
        }
        raw = &raw[len + 2..];
    }
}

/// Structured error from `fetch_http_json` so callers can distinguish 404 (e.g. disabled optional
/// board endpoint) and timeouts (subject to Rule 2 PSI pressure gating) from connection/parse errors.
#[derive(Debug, Clone)]
pub enum HttpJsonError {
    InvalidAddr(String),
    Timeout(String),
    NotFound(String),
    Failed(String),
}

/// Bounded HTTP/1.1 JSON GET over TCP with `Transfer-Encoding: chunked` support,
/// deserializing into `T` (e.g. `serde::de::IgnoredAny` for health checks without building a DOM).
fn fetch_http_json_as<T: serde::de::DeserializeOwned>(
    addr: &str,
    path: &str,
    timeout: Duration,
    max_bytes: u64,
) -> Result<T, HttpJsonError> {
    let sock: SocketAddr = addr
        .parse()
        .map_err(|e| HttpJsonError::InvalidAddr(format!("invalid probe address {addr}: {e}")))?;
    let mut stream = TcpStream::connect_timeout(&sock, timeout).map_err(|e| {
        if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
            HttpJsonError::Timeout(format!("connect {addr}{path} timed out: {e}"))
        } else {
            HttpJsonError::Failed(format!("connect {addr}{path} failed: {e}"))
        }
    })?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    if let Err(e) = stream.write_all(req.as_bytes()) {
        return if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
            Err(HttpJsonError::Timeout(format!("write {addr}{path} timed out: {e}")))
        } else {
            Err(HttpJsonError::Failed(format!("write {addr}{path} failed: {e}")))
        };
    }
    let cap = max_bytes.max(MIN_HTTP_JSON_CAP_BYTES);
    let mut buf = Vec::new();
    match stream.take(cap.saturating_add(1)).read_to_end(&mut buf) {
        Ok(_) => {}
        Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
            return Err(HttpJsonError::Timeout(format!("read {addr}{path} timed out: {e}")));
        }
        Err(e) => return Err(HttpJsonError::Failed(format!("read {addr}{path} failed: {e}"))),
    }
    let truncated = (buf.len() as u64) > cap;
    let (head_bytes, raw_body) = if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
        (&buf[..pos], &buf[pos + 4..])
    } else if let Some(pos) = buf.windows(2).position(|w| w == b"\n\n") {
        (&buf[..pos], &buf[pos + 2..])
    } else {
        (buf.as_slice(), &[][..])
    };
    let head_text = String::from_utf8_lossy(head_bytes);
    let mut head_lines = head_text.lines();
    let status_line = head_lines.next().unwrap_or("").trim();
    if status_line.is_empty() {
        return Err(HttpJsonError::Failed(format!("{addr}{path} empty response")));
    }
    if status_line.contains(" 404 ") || status_line.ends_with(" 404") {
        return Err(HttpJsonError::NotFound(format!("{addr}{path} answered {status_line}")));
    }
    if !(status_line.contains(" 200 ") || status_line.ends_with(" 200")) {
        return Err(HttpJsonError::Failed(format!("{addr}{path} answered {status_line}")));
    }
    if truncated {
        return Err(HttpJsonError::Failed(format!(
            "{addr}{path} 200 OK but response exceeded {cap} byte cap"
        )));
    }
    let is_chunked = head_lines.any(|line| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        })
    });
    let body_owned;
    let body: &[u8] = if is_chunked {
        match decode_chunked(raw_body) {
            Ok(decoded) => {
                body_owned = decoded;
                &body_owned
            }
            Err(why) => {
                return Err(HttpJsonError::Failed(format!(
                    "{addr}{path} invalid chunked body: {why}"
                )));
            }
        }
    } else {
        raw_body
    };
    serde_json::from_slice::<T>(body)
        .map_err(|e| HttpJsonError::Failed(format!("{addr}{path} 200 OK but invalid JSON: {e}")))
}

/// Bounded HTTP/1.1 JSON GET over TCP with `Transfer-Encoding: chunked` support.
pub fn fetch_http_json(
    addr: &str,
    path: &str,
    timeout: Duration,
    max_bytes: u64,
) -> Result<Value, HttpJsonError> {
    fetch_http_json_as(addr, path, timeout, max_bytes)
}

/// Minimum byte cap for bounded HTTP JSON reads so response headers always fit.
const MIN_HTTP_JSON_CAP_BYTES: u64 = 4096;

/// Default byte cap for `probe_http_json` (4 MiB: live `/health?format=json` carries `data.ops`
/// and exceeds 1 MiB, so 1 MiB silently truncated valid 200 OK health responses into false RED).
pub(crate) const DEFAULT_HTTP_JSON_MAX_BYTES: u64 = 4 * MIB;

/// Bounded HTTP/1.1 JSON GET probe over TCP with an explicit byte cap.
/// Validates JSON syntax via `serde::de::IgnoredAny` without allocating a full `Value` DOM.
pub(crate) fn probe_http_json_bounded(
    addr: &str,
    path: &str,
    timeout: Duration,
    max_bytes: u64,
) -> ProbeReading {
    match fetch_http_json_as::<serde::de::IgnoredAny>(addr, path, timeout, max_bytes) {
        Ok(_) => ProbeReading::green(format!("{addr}{path} 200 OK")),
        Err(HttpJsonError::InvalidAddr(msg)) => ProbeReading::unknown(msg),
        Err(HttpJsonError::Timeout(msg)) => ProbeReading::red_timeout(msg),
        Err(HttpJsonError::NotFound(msg) | HttpJsonError::Failed(msg)) => ProbeReading::red(msg),
    }
}

/// Bounded HTTP/1.1 JSON GET probe over TCP (used for `web-chat-down` loopback and `console-tailnet-down`).
/// Sends HTTP/1.1 with `Host` and `Connection: close`, decodes `Transfer-Encoding: chunked` when present,
/// validates JSON body, and distinguishes connect/read timeouts (`timed_out: true`) from refusal / non-2xx.
pub fn probe_http_json(addr: &str, path: &str, timeout: Duration) -> ProbeReading {
    probe_http_json_bounded(addr, path, timeout, DEFAULT_HTTP_JSON_MAX_BYTES)
}

struct CachedBaseloadLog {
    path: PathBuf,
    tail_cap: u64,
    stamp: StatStamp,
    flagged: Option<(&'static str, String)>,
}

static BASELOAD_LOG_CACHE: OnceLock<Mutex<Vec<CachedBaseloadLog>>> = OnceLock::new();

fn baseload_log_cache() -> &'static Mutex<Vec<CachedBaseloadLog>> {
    BASELOAD_LOG_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "housekeeping.incidents.baseload_log_cache",
                "incidents_probes.rs:BASELOAD_LOG_CACHE",
                "stat-keyed autoswitch.log tail cache",
            )
            .bound(BASELOAD_LOG_CACHE_CAP);
            let Some(held) = BASELOAD_LOG_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        Mutex::new(Vec::new())
    })
}

/// Bounded tail probe for `baseload-switch-log` (`<state>/<autoswitch.log_file>`).
/// Caches the parsed tail verdict by file stat and recomputes age against live `now`.
pub fn probe_baseload_switch_log(path: &Path, max_age_s: f64, tail_bytes: u64, now: f64) -> ProbeReading {
    const BAD_NEEDLES: [&str; 4] = [
        "nothing was switched",
        "NO TARGET",
        "| RED:",
        "fleet-autoswitch RED:",
    ];
    let md = match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => m,
        Ok(_) => {
            if let Ok(mut held) = baseload_log_cache().lock() {
                held.retain(|e| e.path != path);
            }
            return ProbeReading::red(format!("{} is not a regular file", path.display()));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if let Ok(mut held) = baseload_log_cache().lock() {
                held.retain(|e| e.path != path);
            }
            return ProbeReading::unknown(format!("{} not written yet", path.display()));
        }
        Err(e) => return ProbeReading::unknown(format!("cannot stat {}: {e}", path.display())),
    };
    let mtime_s = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let age_s = (now - mtime_s).max(0.0);
    let tail_cap = tail_bytes.clamp(256, MIB);
    let pre_stamp = stat_stamp_from_meta(&md);

    let cached_hit = baseload_log_cache().lock().ok().and_then(|held| {
        held.iter()
            .find(|e| e.path == path && e.tail_cap == tail_cap && e.stamp == pre_stamp)
            .map(|e| e.flagged.clone())
    });

    let flagged = if let Some(hit) = cached_hit {
        hit
    } else {
        let (bytes, _, fmeta) = match fleetd_infra::fs::read_no_follow_meta(path, tail_cap, true) {
            Ok(got) => got,
            Err(e) => return ProbeReading::unknown(format!("cannot read {}: {e}", path.display())),
        };
        let tail = String::from_utf8_lossy(&bytes);
        let found = tail
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .and_then(|last_line| {
                BAD_NEEDLES
                    .iter()
                    .find(|&&needle| last_line.contains(needle))
                    .map(|&needle| (needle, last_line.to_owned()))
            });
        let post_stamp = stat_stamp_from_meta(&fmeta);
        if fmeta.file_type().is_file() && regular_file_stamp(path) == Some(post_stamp) {
            if let Ok(mut held) = baseload_log_cache().lock() {
                held.retain(|e| !(e.path == path && e.tail_cap == tail_cap));
                if held.len() >= BASELOAD_LOG_CACHE_CAP {
                    held.remove(0);
                }
                held.push(CachedBaseloadLog {
                    path: path.to_path_buf(),
                    tail_cap,
                    stamp: post_stamp,
                    flagged: found.clone(),
                });
            }
        }
        found
    };

    if let Some((needle, last_line)) = flagged {
        return ProbeReading::red(format!("autoswitch log flagged {needle:?}: {last_line}"));
    }
    if max_age_s > 0.0 && mtime_s > 0.0 && age_s > max_age_s {
        return ProbeReading::red(format!(
            "autoswitch log stale ({:.0}s > {:.0}s)",
            age_s, max_age_s
        ));
    }
    ProbeReading::green(format!("autoswitch log fresh ({:.0}s old)", age_s))
}

/// Probe `/sys/class/power_supply/*/uevent` (or a scratch fixture dir) for AC loss / under-wattage USB-PD.
/// Skips `POWER_SUPPLY_SCOPE=Device` (peripherals).
pub fn probe_hub_power_on_ac(dir: &Path) -> ProbeReading {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return ProbeReading::unknown("not read: no power_supply class present");
        }
        Err(e) => return ProbeReading::unknown(format!("cannot read {}: {e}", dir.display())),
    };
    let mut mains_online = false;
    let mut discharging = Vec::new();
    let mut pd_short = Vec::new();
    let mut saw_any = false;
    for entry in entries.flatten() {
        let uevent = entry.path().join("uevent");
        let Ok((bytes, _)) = read_no_follow(&uevent, 16 * 1024, false) else {
            continue;
        };
        let mut kv: BTreeMap<String, String> = BTreeMap::new();
        for line in String::from_utf8_lossy(&bytes).lines() {
            if let Some((k, v)) = line.split_once('=') {
                kv.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
        if kv.get("POWER_SUPPLY_SCOPE").map(String::as_str) == Some("Device") {
            continue;
        }
        saw_any = true;
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = kv.get("POWER_SUPPLY_TYPE").map(String::as_str).unwrap_or("");
        if kind == "Mains" && kv.get("POWER_SUPPLY_ONLINE").map(String::as_str) == Some("1") {
            mains_online = true;
        }
        if kind == "Battery" && kv.get("POWER_SUPPLY_STATUS").map(String::as_str) == Some("Discharging") {
            discharging.push(name.clone());
        }
        let vmax = kv.get("POWER_SUPPLY_VOLTAGE_MAX").and_then(|s| s.parse::<f64>().ok());
        let cmax = kv.get("POWER_SUPPLY_CURRENT_MAX").and_then(|s| s.parse::<f64>().ok());
        let pnow = kv.get("POWER_SUPPLY_POWER_NOW").and_then(|s| s.parse::<f64>().ok());
        if let (Some(v), Some(c), Some(p)) = (vmax, cmax, pnow) {
            let contract_uw = (v * c) / 1e6;
            if contract_uw > 0.0 && p > contract_uw {
                pd_short.push(format!("{name} draw {:.1}W > PD {:.1}W", p / 1e6, contract_uw / 1e6));
            }
        }
    }
    if !saw_any {
        return ProbeReading::unknown("not read: no host power_supply devices");
    }
    if !discharging.is_empty() && mains_online {
        return ProbeReading::red(format!(
            "battery discharging while mains online: {}",
            discharging.join(", ")
        ));
    }
    if !pd_short.is_empty() {
        return ProbeReading::red(format!("USB-PD contract below draw: {}", pd_short.join(", ")));
    }
    ProbeReading::green("AC power healthy")
}

/// Native timer & service census bounds read from `health.timer_*` settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TimerCensusLimits {
    pub max_units: usize,
    pub output_max_bytes: usize,
    pub read_timeout: Duration,
}

impl TimerCensusLimits {
    pub(crate) fn from_settings(settings: &crate::settings::Settings) -> Self {
        let max_units = settings
            .value("health.timer_max_units")
            .as_i64()
            .unwrap_or(4096)
            .clamp(1, 65_536) as usize;
        let output_max_bytes = settings
            .value("health.timer_output_max_bytes")
            .as_i64()
            .unwrap_or(1_048_576)
            .clamp(1, 16_777_216) as usize;
        let read_timeout_s = settings
            .value("health.timer_read_timeout_s")
            .as_f64()
            .filter(|v| v.is_finite())
            .unwrap_or(10.0)
            .clamp(0.1, 30.0);
        Self {
            max_units,
            output_max_bytes,
            read_timeout: fleetd_infra::time::safe_duration_secs(read_timeout_s),
        }
    }
}

/// Query `systemctl --user is-enabled` for a specific list of unit names (~15 ms vs ~1900 ms for
/// full `list-unit-files`), returning `unit_name -> state` for every installed unit (omitting `"not-found"`).
/// Refuses oversize output past `output_max_bytes` as `None` (UNMEASURED, never empty).
#[cfg(target_os = "linux")]
pub(crate) fn read_user_unit_file_states_for(
    units: &[String],
    timeout: Duration,
) -> Option<BTreeMap<String, String>> {
    read_user_unit_file_states_bounded(units, timeout, 1_048_576)
}

#[cfg(target_os = "linux")]
pub(crate) fn read_user_unit_file_states_bounded(
    units: &[String],
    timeout: Duration,
    output_max_bytes: usize,
) -> Option<BTreeMap<String, String>> {
    if units.is_empty() {
        return Some(BTreeMap::new());
    }
    let mut cmd = std::process::Command::new("systemctl");
    cmd.args(["--user", "is-enabled"]);
    for u in units {
        cmd.arg(u);
    }
    let out = fleetd_infra::child::bounded(&mut cmd, None, timeout).ok()?;
    if out.out.len() > output_max_bytes {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.out);
    let lines: Vec<&str> = stdout.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    // `systemctl is-enabled` exits 0 if any unit is enabled, 1 if disabled/masked/static, 4 if all not-found,
    // printing exactly one status line per unit in argument order.
    if lines.len() != units.len() {
        return None;
    }
    let mut map = BTreeMap::new();
    for (unit, state) in units.iter().zip(lines) {
        if state != "not-found" {
            map.insert(unit.clone(), state.to_string());
        }
    }
    Some(map)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn read_user_unit_file_states_for(
    _units: &[String],
    _timeout: Duration,
) -> Option<BTreeMap<String, String>> {
    None
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn read_user_unit_file_states_bounded(
    _units: &[String],
    _timeout: Duration,
    _output_max_bytes: usize,
) -> Option<BTreeMap<String, String>> {
    None
}

fn is_unit_inactive_or_retired(key: &str, unit_files: &BTreeMap<String, String>) -> bool {
    let inactive = |st: &str| matches!(st, "masked" | "masked-runtime" | "disabled");
    if key.contains('.') {
        return unit_files.get(key).is_none_or(|st| inactive(st));
    }
    let timer = unit_files.get(&format!("{key}.timer")).map(String::as_str);
    let service = unit_files.get(&format!("{key}.service")).map(String::as_str);
    match (timer, service) {
        // A timer/oneshot-service pair is governed by its timer; a `static`/`indirect` backing service
        // cannot start on its own once the timer is disabled or masked.
        (Some(t), Some("static" | "indirect")) if inactive(t) => true,
        (Some(t), None) if inactive(t) => true,
        (Some(t), Some(s)) if inactive(t) && inactive(s) => true,
        (None, Some(s)) if inactive(s) => true,
        (None, None) => true,
        _ => false,
    }
}

/// Parsed state of `pauses.jsonl`, shared across `paused-past-due` and `timer-failed` in one pass.
#[derive(Clone, Debug)]
pub enum PauseRegistryLoad {
    Loaded {
        open: BTreeMap<String, f64>,
        malformed: usize,
    },
    Absent,
    Unreadable(String),
}

struct CachedPauseRegistry {
    path: PathBuf,
    stamp: StatStamp,
    open: BTreeMap<String, f64>,
    malformed: usize,
}

static PAUSE_REGISTRY_CACHE: OnceLock<Mutex<Vec<CachedPauseRegistry>>> = OnceLock::new();

fn pause_registry_cache() -> &'static Mutex<Vec<CachedPauseRegistry>> {
    PAUSE_REGISTRY_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "housekeeping.incidents.pause_registry_cache",
                "incidents_probes.rs:PAUSE_REGISTRY_CACHE",
                "stat-keyed pauses.jsonl cache",
            )
            .bound(INCIDENT_CACHE_MAX_ENTRIES);
            let Some(held) = PAUSE_REGISTRY_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        Mutex::new(Vec::new())
    })
}

pub fn load_pause_registry(path: &Path) -> PauseRegistryLoad {
    let pre_stamp = regular_file_stamp(path);
    if let Some(stamp) = pre_stamp {
        if let Ok(held) = pause_registry_cache().lock() {
            if let Some(hit) = held.iter().find(|e| e.path == path && e.stamp == stamp) {
                return PauseRegistryLoad::Loaded {
                    open: hit.open.clone(),
                    malformed: hit.malformed,
                };
            }
        }
    }
    let bytes = match read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if let Ok(mut held) = pause_registry_cache().lock() {
                held.retain(|e| e.path != path);
            }
            return PauseRegistryLoad::Absent;
        }
        Err(e) => {
            if let Ok(mut held) = pause_registry_cache().lock() {
                held.retain(|e| e.path != path);
            }
            return PauseRegistryLoad::Unreadable(format!("cannot read {}: {e}", path.display()));
        }
    };
    let mut open: BTreeMap<String, f64> = BTreeMap::new();
    let mut malformed = 0usize;
    for raw_line in String::from_utf8_lossy(&bytes).lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            malformed += 1;
            continue;
        };
        let item = row.get("item").and_then(Value::as_str).unwrap_or("").trim();
        let key = item.strip_suffix(".timer").unwrap_or(item).to_string();
        if key.is_empty() {
            malformed += 1;
            continue;
        }
        match row.get("op").and_then(Value::as_str) {
            Some("resume") => {
                open.remove(&key);
            }
            Some("add") => {
                let due = match row.get("due") {
                    Some(Value::Number(n)) => n.as_f64(),
                    Some(Value::String(s)) => {
                        UtcTimestamp::parse_iso_utc(s.trim()).map(UtcTimestamp::as_unix_f64)
                    }
                    _ => None,
                };
                match due {
                    Some(d) => {
                        open.insert(key, d);
                    }
                    None => malformed += 1,
                }
            }
            _ => malformed += 1,
        }
    }
    if let Some(stamp) = pre_stamp {
        if regular_file_stamp(path) == Some(stamp) {
            if let Ok(mut held) = pause_registry_cache().lock() {
                held.retain(|e| e.path != path);
                if held.len() >= INCIDENT_CACHE_MAX_ENTRIES {
                    held.remove(0);
                }
                held.push(CachedPauseRegistry {
                    path: path.to_path_buf(),
                    stamp,
                    open: open.clone(),
                    malformed,
                });
            }
        }
    }
    PauseRegistryLoad::Loaded { open, malformed }
}

/// Probe a pre-parsed pause registry for overdue open pauses and malformed lines,
/// skipping overdue entries for fenced legacy units or retired/masked/disabled/uninstalled
/// systemd units when `unit_file_states` is available.
pub fn evaluate_paused_past_due(
    loaded: &PauseRegistryLoad,
    now: f64,
    unit_file_states: Option<&BTreeMap<String, String>>,
    fenced_units: &BTreeSet<String>,
) -> ProbeReading {
    let (open, malformed) = match loaded {
        PauseRegistryLoad::Loaded { open, malformed } => (open, *malformed),
        PauseRegistryLoad::Absent => {
            return ProbeReading::unknown("not read: pause registry file absent");
        }
        PauseRegistryLoad::Unreadable(msg) => return ProbeReading::unknown(msg.clone()),
    };
    let overdue: Vec<String> = open
        .iter()
        .filter(|(k, due)| {
            if **due > now {
                return false;
            }
            if fenced_units.contains(k.as_str())
                || fenced_units.contains(&format!("{k}.timer"))
                || fenced_units.contains(&format!("{k}.service"))
            {
                return false;
            }
            if let Some(files) = unit_file_states {
                if is_unit_inactive_or_retired(k, files) {
                    return false;
                }
            }
            true
        })
        .map(|(k, due)| format!("{k} overdue by {:.0}m", ((now - *due) / 60.0).max(0.0)))
        .collect();
    if overdue.is_empty() && malformed == 0 {
        return ProbeReading::green("no pauses past due");
    }
    let mut parts = overdue;
    if malformed > 0 {
        parts.push(format!("{malformed} malformed pause line(s)"));
    }
    ProbeReading::red(parts.into_iter().take(6).collect::<Vec<_>>().join("; "))
}

/// Live `paused-past-due` probe over a pre-parsed [`PauseRegistryLoad`]: finds overdue non-fenced
/// units (0 `systemctl` calls when none are overdue), queries `systemctl --user is-enabled` ONLY
/// for overdue candidates, and evaluates without re-reading `pauses.jsonl`.
pub(crate) fn probe_paused_past_due_live_loaded(
    loaded: &PauseRegistryLoad,
    now: f64,
    fenced_units: &BTreeSet<String>,
    timeout: Duration,
) -> ProbeReading {
    let mut query_units: Vec<String> = Vec::new();
    if let PauseRegistryLoad::Loaded { open, .. } = loaded {
        for (k, due) in open {
            if *due > now
                || fenced_units.contains(k.as_str())
                || fenced_units.contains(&format!("{k}.timer"))
                || fenced_units.contains(&format!("{k}.service"))
            {
                continue;
            }
            if k.contains('.') {
                query_units.push(k.clone());
            } else {
                query_units.push(format!("{k}.timer"));
                query_units.push(format!("{k}.service"));
            }
        }
        query_units.sort();
        query_units.dedup();
    }
    let unit_files = if query_units.is_empty() {
        None
    } else {
        read_user_unit_file_states_for(&query_units, timeout)
    };
    evaluate_paused_past_due(loaded, now, unit_files.as_ref(), fenced_units)
}

/// Probe `quota-underburn`: projects `used_at_reset = (100 - room_pct) + burn_pct_h * (reset_in_s / 3600)`
/// inside `lead_s`. An unreadable room or slope returns `UNKNOWN`, never `GREEN`.
pub fn probe_quota_underburn(rooms: &[QuotaRoom], lead_s: f64, underburn_pct: f64) -> ProbeReading {
    if rooms.is_empty() {
        return ProbeReading::unknown("no quota headroom readings available");
    }
    let mut red = Vec::new();
    let mut unread = Vec::new();
    for r in rooms {
        let Some(reset_s) = r.reset_in_s else {
            unread.push(format!("{}: reset unread", r.pool));
            continue;
        };
        if reset_s < 0.0 || reset_s > lead_s {
            continue;
        }
        let (Some(room), Some(burn)) = (r.room_pct, r.burn_pct_h) else {
            unread.push(format!("{}: room/burn unread", r.pool));
            continue;
        };
        let used_at_reset = (100.0 - room) + burn * (reset_s / 3600.0);
        if used_at_reset < underburn_pct {
            red.push(format!(
                "{} projected {:.1}% < {:.1}% at reset ({:.1}h left)",
                r.pool,
                used_at_reset,
                underburn_pct,
                reset_s / 3600.0
            ));
        }
    }
    if !red.is_empty() {
        return ProbeReading::red(red.join("; "));
    }
    if !unread.is_empty() {
        return ProbeReading::unknown(unread.join("; "));
    }
    ProbeReading::green(format!("{} pool(s) on pace", rooms.len()))
}

#[derive(Clone, Debug)]
enum CachedCredMeta {
    LoginEnded,
    NoRefreshOrExp,
    Active { exp_s: f64, account: String },
}

struct CachedLoginExpiry {
    path: PathBuf,
    stamp: StatStamp,
    meta: CachedCredMeta,
}

static LOGIN_EXPIRY_CACHE: OnceLock<Mutex<Vec<CachedLoginExpiry>>> = OnceLock::new();

fn login_expiry_cache() -> &'static Mutex<Vec<CachedLoginExpiry>> {
    LOGIN_EXPIRY_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "housekeeping.incidents.login_expiry_cache",
                "incidents_probes.rs:LOGIN_EXPIRY_CACHE",
                "stat-keyed non-secret credential expiry metadata cache",
            )
            .bound(LOGIN_EXPIRY_CACHE_CAP);
            let Some(held) = LOGIN_EXPIRY_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        Mutex::new(Vec::new())
    })
}

fn read_cred_meta_cached(path: &Path) -> Option<CachedCredMeta> {
    let pre_stamp = regular_file_stamp(path);
    if let Some(stamp) = pre_stamp {
        if let Ok(held) = login_expiry_cache().lock() {
            if let Some(hit) = held.iter().find(|e| e.path == path && e.stamp == stamp) {
                return Some(hit.meta.clone());
            }
        }
    }
    let Ok(bytes) = read_regular(path) else {
        if let Ok(mut held) = login_expiry_cache().lock() {
            held.retain(|e| e.path != path);
        }
        return None;
    };
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
        if let Ok(mut held) = login_expiry_cache().lock() {
            held.retain(|e| e.path != path);
        }
        return None;
    };
    let oauth = doc.get("claudeAiOauth").unwrap_or(&doc);
    let meta = if oauth
        .get("loginEnded")
        .is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)))
    {
        CachedCredMeta::LoginEnded
    } else {
        let has_refresh = oauth
            .get("refreshToken")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        match (has_refresh, oauth.get("refreshTokenExpiresAt").and_then(Value::as_f64)) {
            (true, Some(raw_exp)) => {
                // Handle both epoch-ms and epoch-s cleanly.
                let exp_s = if raw_exp > 1e12 { raw_exp / 1000.0 } else { raw_exp };
                let account = ["accountUuid", "organizationUuid"]
                    .map(|k| oauth.get(k).and_then(Value::as_str).unwrap_or(""));
                let account = if account[0].is_empty() {
                    path.display().to_string()
                } else {
                    account.join("/")
                };
                CachedCredMeta::Active { exp_s, account }
            }
            _ => CachedCredMeta::NoRefreshOrExp,
        }
    };
    if let Some(stamp) = pre_stamp {
        if regular_file_stamp(path) == Some(stamp) {
            if let Ok(mut held) = login_expiry_cache().lock() {
                held.retain(|e| e.path != path);
                if held.len() >= LOGIN_EXPIRY_CACHE_CAP {
                    held.remove(0);
                }
                held.push(CachedLoginExpiry {
                    path: path.to_path_buf(),
                    stamp,
                    meta: meta.clone(),
                });
            }
        }
    }
    Some(meta)
}

/// Probe `login-expiry` over `.credentials.json` files: checks `refreshTokenExpiresAt` ONLY (never access token).
/// Caches only non-secret expiry metadata by file stat and always computes remaining time against live `now`.
pub fn probe_login_expiry(creds: &[(String, PathBuf)], warn_s: f64, now: f64) -> ProbeReading {
    if creds.is_empty() {
        return ProbeReading::unknown("not read: no non-proxied credential homes discovered");
    }
    // Each account once, by the login of it that lasts longest: an older copy in another home is no warning.
    let mut lasts: BTreeMap<String, (f64, &str)> = BTreeMap::new();
    let mut ended = 0usize;
    for (seat, path) in creds {
        let Some(meta) = read_cred_meta_cached(path) else {
            continue;
        };
        match meta {
            CachedCredMeta::LoginEnded => {
                ended += 1;
            }
            CachedCredMeta::NoRefreshOrExp => {}
            CachedCredMeta::Active { exp_s, account } => {
                let left_s = exp_s - now;
                // The row warns before a login ends, and for as long after. One that is dead for longer is an old home nobody
                // signs in to: red for good, it would hide the next one that really runs out.
                if left_s < -warn_s {
                    ended += 1;
                    continue;
                }
                let newest = lasts.entry(account).or_insert((left_s, seat));
                if left_s > newest.0 {
                    *newest = (left_s, seat);
                }
            }
        }
    }
    let checked = lasts.len();
    let mut soon: Vec<(f64, &str)> = lasts.into_values().filter(|(left_s, _)| *left_s <= warn_s).collect();
    soon.sort_by(|a, b| a.0.total_cmp(&b.0));
    let expiring: Vec<String> = soon.iter().map(|(left_s, seat)| format!("{seat} refresh expires in {:.1}h", left_s / 3600.0)).collect();
    if !expiring.is_empty() {
        ProbeReading::red(expiring.join("; "))
    } else if checked == 0 {
        ProbeReading::unknown(format!("not read: no refreshTokenExpiresAt found in credential homes ({ended} ended long ago)"))
    } else {
        ProbeReading::green(format!("{checked} login(s) valid, {ended} home(s) ended long ago"))
    }
}

/// Probe `kernel-oom` over cgroup `memory.events` `oom_kill`+`oom_group_kill` deltas for `fleet.slice` and `agents.slice`.
pub fn probe_kernel_oom(slices: &[(&str, u64)], prev: &mut BTreeMap<String, u64>) -> ProbeReading {
    if slices.is_empty() {
        return ProbeReading::unknown("no slice memory.events counters read");
    }
    let mut killed = Vec::new();
    for &(slice, count) in slices {
        let last = prev.insert(slice.to_string(), count);
        if let Some(before) = last {
            if count > before {
                killed.push(format!("{slice} +{} oom_kill(s)", count - before));
            }
        }
    }
    if killed.is_empty() {
        ProbeReading::green("no new kernel OOM kills in watched slices")
    } else {
        ProbeReading::red(killed.join("; "))
    }
}

/// Read Linux cgroup v2 `memory.events` (`oom_kill + oom_group_kill`) for a slice name.
#[cfg(target_os = "linux")]
pub fn read_slice_oom_kills(slice: &str) -> Option<u64> {
    let uid = fleetd_infra::fs::current_uid();
    let candidates = [
        PathBuf::from(format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/{slice}/memory.events")),
        PathBuf::from(format!("/sys/fs/cgroup/{slice}/memory.events")),
    ];
    for p in candidates {
        if let Ok((bytes, _)) = read_no_follow(&p, 4096, false) {
            let mut sum = 0u64;
            let mut found = false;
            for line in String::from_utf8_lossy(&bytes).lines() {
                let mut parts = line.split_whitespace();
                let (Some(k), Some(v)) = (parts.next(), parts.next()) else { continue };
                if matches!(k, "oom_kill" | "oom_group_kill") {
                    if let Ok(n) = v.parse::<u64>() {
                        sum = sum.saturating_add(n);
                        found = true;
                    }
                }
            }
            if found {
                return Some(sum);
            }
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
pub fn read_slice_oom_kills(_slice: &str) -> Option<u64> {
    None
}

/// The `land-flow-speed` bars, each a fleet setting (`incidents.land_flow.*`): the file's freshness
/// bound, the queue-stall bar on `scoreboard.oldest_min`, the landed-per-hour floor on
/// `scoreboard.h6.landed_per_h` (asked only while `scoreboard.depth` is nonzero), and the red-share
/// ceiling on the train gates' red share — `gates.h6.train` when the script emits it, else the
/// widest window it does (`h24`, then `h1`).
#[derive(Debug, Clone, Copy)]
pub struct LandFlowBars {
    pub max_age_s: f64,
    pub oldest_bar_min: f64,
    pub landed_per_h_min: f64,
    pub train_red_max: f64,
}

fn land_flow_num(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.is_finite())
}

fn land_flow_fmt(v: f64) -> String {
    let s = format!("{v}");
    if s.ends_with(".0") { s[..s.len() - 2].to_string() } else { s }
}

struct CachedLandFlowFile {
    path: PathBuf,
    cap: u64,
    stamp: StatStamp,
    mtime_s: Option<f64>,
    compact_doc: Value,
}

static LAND_FLOW_CACHE: OnceLock<Mutex<Vec<CachedLandFlowFile>>> = OnceLock::new();

fn land_flow_cache() -> &'static Mutex<Vec<CachedLandFlowFile>> {
    LAND_FLOW_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "housekeeping.incidents.land_flow_cache",
                "incidents_probes.rs:LAND_FLOW_CACHE",
                "stat-keyed compact land-flow.json summary cache",
            )
            .bound(INCIDENT_CACHE_MAX_ENTRIES);
            let Some(held) = LAND_FLOW_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        Mutex::new(Vec::new())
    })
}

/// Extract only the tiny subset of fields [`probe_land_flow`] inspects so the cache never retains a
/// multi-hundred-KiB JSON DOM in RAM.
fn compact_land_flow_doc(doc: &Value) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(v) = doc.get("now") {
        out.insert("now".into(), v.clone());
    }
    if let Some(sb) = doc.get("scoreboard").and_then(Value::as_object) {
        let mut csb = serde_json::Map::new();
        if let Some(v) = sb.get("oldest_min") {
            csb.insert("oldest_min".into(), v.clone());
        }
        if let Some(v) = sb.get("depth") {
            csb.insert("depth".into(), v.clone());
        }
        if let Some(h6) = sb.get("h6").and_then(Value::as_object) {
            let mut ch6 = serde_json::Map::new();
            if let Some(v) = h6.get("landed_per_h") {
                ch6.insert("landed_per_h".into(), v.clone());
            }
            csb.insert("h6".into(), Value::Object(ch6));
        }
        out.insert("scoreboard".into(), Value::Object(csb));
    }
    if let Some(gates) = doc.get("gates").and_then(Value::as_object) {
        let mut cg = serde_json::Map::new();
        for w in ["h6", "h24", "h1"] {
            if let Some(train) = gates.get(w).and_then(|g| g.get("train")) {
                let mut cw = serde_json::Map::new();
                cw.insert("train".into(), train.clone());
                cg.insert(w.into(), Value::Object(cw));
            }
        }
        out.insert("gates".into(), Value::Object(cg));
    }
    Value::Object(out)
}

/// Stat-keyed reader for `land-flow-speed` (`incidents.rs`): caches the compact parsed fields by
/// `(path, cap, StatStamp)` so unchanged passes read 0 bytes and run 0 JSON parses while always
/// recomputing freshness against live `now`. Unreadable or invalid JSON is never cached.
pub(crate) fn probe_land_flow_file_cached(
    path: &Path,
    cap: u64,
    bars: &LandFlowBars,
    now: f64,
) -> ProbeReading {
    if let Some(stamp) = regular_file_stamp(path) {
        if let Ok(held) = land_flow_cache().lock() {
            if let Some(hit) = held.iter().find(|e| e.path == path && e.cap == cap && e.stamp == stamp) {
                let file_age_s = hit.mtime_s.map(|m| now - m);
                return probe_land_flow(&hit.compact_doc, file_age_s, bars, now);
            }
        }
    }
    let (bytes, _cut, meta) = match fleetd_infra::fs::read_no_follow_meta(path, cap, false) {
        Ok(t) => t,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if let Ok(mut held) = land_flow_cache().lock() {
                held.retain(|e| e.path != path);
            }
            return ProbeReading::unknown(format!("not read: {} absent", path.display()));
        }
        Err(e) => {
            if let Ok(mut held) = land_flow_cache().lock() {
                held.retain(|e| e.path != path);
            }
            return ProbeReading::unknown(format!("not read: {}: {e}", path.display()));
        }
    };
    let mtime_s = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64());
    let file_age_s = mtime_s.map(|m| now - m);
    let doc: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => {
            if let Ok(mut held) = land_flow_cache().lock() {
                held.retain(|e| e.path != path);
            }
            return ProbeReading::unknown(format!("not read: {} is not JSON", path.display()));
        }
    };
    if !doc.is_object() {
        if let Ok(mut held) = land_flow_cache().lock() {
            held.retain(|e| e.path != path);
        }
        return ProbeReading::unknown(format!("not read: {} is not a JSON object", path.display()));
    }
    let compact = compact_land_flow_doc(&doc);
    let stamp = stat_stamp_from_meta(&meta);
    if meta.file_type().is_file() && regular_file_stamp(path) == Some(stamp) {
        if let Ok(mut held) = land_flow_cache().lock() {
            held.retain(|e| !(e.path == path && e.cap == cap));
            if held.len() >= INCIDENT_CACHE_MAX_ENTRIES {
                held.remove(0);
            }
            held.push(CachedLandFlowFile {
                path: path.to_path_buf(),
                cap,
                stamp,
                mtime_s,
                compact_doc: compact.clone(),
            });
        }
    }
    probe_land_flow(&compact, file_age_s, bars, now)
}

/// `land-flow-speed` over the JSON `scripts/land-flow` writes: UNKNOWN when the document is stale
/// (its `now` epoch, else the file's mtime age, older than `bars.max_age_s`), RED on the first bar
/// that trips — "stall" (`oldest_min`), "p50" (`depth` > 0 and `h6.landed_per_h` under its floor),
/// "eject" (the train gates' red share over its ceiling, `h6` window else the widest emitted) —
/// else GREEN. The detail starts with the
/// bar's word: `fleet tuning`'s brackets match `stall|p50` strict and `eject` loose on it.
pub fn probe_land_flow(doc: &Value, file_age_s: Option<f64>, bars: &LandFlowBars, now: f64) -> ProbeReading {
    let age_s = land_flow_num(doc.get("now")).map(|t| now - t).or(file_age_s);
    let Some(age_s) = age_s else {
        return ProbeReading::unknown("not read: land-flow.json carries no timestamp");
    };
    if age_s > bars.max_age_s {
        return ProbeReading::unknown(format!(
            "not read: land-flow.json stale ({}s old > {}s bound)",
            land_flow_fmt(age_s),
            land_flow_fmt(bars.max_age_s)
        ));
    }
    let scoreboard = &doc["scoreboard"];
    let (Some(oldest_min), Some(depth)) = (
        land_flow_num(scoreboard.get("oldest_min")).filter(|n| *n >= 0.0),
        scoreboard.get("depth").and_then(Value::as_u64),
    ) else {
        return ProbeReading::unknown("not read: incomplete land-flow scoreboard");
    };
    let depth = depth as f64;
    let landed_per_h = land_flow_num(scoreboard["h6"].get("landed_per_h")).filter(|n| *n >= 0.0);
    if oldest_min < bars.oldest_bar_min && depth > 0.0 && landed_per_h.is_none() {
        return ProbeReading::unknown("not read: queued work without h6.landed_per_h");
    }
    // scripts/land-flow emits gates.h1 and gates.h24 today; h6 is the window the bar names, so it
    // wins when present and the widest emitted window stands in otherwise.
    let gates = doc.get("gates");
    let picked = ["h6", "h24", "h1"].iter().find_map(|w| {
        gates
            .and_then(|g| g.get(*w))
            .and_then(|h| h.get("train"))
            .map(|t| (*w, t))
    });
    // No train window is normal when no gate ran. An incomplete window is not a measurement.
    let (window, train_n, train_green) = match picked {
        Some((w, train)) => match (train["n"].as_u64(), train["green"].as_u64()) {
            (Some(n), Some(green)) if green <= n => (Some(w), n, green),
            _ => return ProbeReading::unknown("not read: inconsistent land-flow train counts"),
        },
        None => (None, 0, 0),
    };
    let train_red_share = (train_n > 0).then(|| (train_n - train_green) as f64 / train_n as f64);
    let mut meta = serde_json::Map::new();
    meta.insert("oldest_min".into(), Value::from(oldest_min));
    meta.insert("depth".into(), Value::from(depth));
    if let Some(lph) = landed_per_h {
        meta.insert("h6_landed_per_h".into(), Value::from(lph));
    }
    if let Some(w) = window {
        meta.insert("train_gates_window".into(), Value::from(w));
    }
    if let Some(share) = train_red_share {
        meta.insert("train_red_share".into(), Value::from(share));
    }
    let with_meta = |mut r: ProbeReading| {
        r.meta = Some(Value::Object(meta.clone()));
        r
    };
    if oldest_min >= bars.oldest_bar_min {
        return with_meta(ProbeReading::red(format!(
            "stall oldest_min={} >= {} depth={}",
            land_flow_fmt(oldest_min),
            land_flow_fmt(bars.oldest_bar_min),
            land_flow_fmt(depth)
        )));
    }
    if depth > 0.0 {
        if let Some(lph) = landed_per_h {
            if lph < bars.landed_per_h_min {
                return with_meta(ProbeReading::red(format!(
                    "p50 h6 landed_per_h={} < {} depth={}",
                    land_flow_fmt(lph),
                    land_flow_fmt(bars.landed_per_h_min),
                    land_flow_fmt(depth)
                )));
            }
        }
    }
    if let Some(share) = train_red_share {
        if share > bars.train_red_max {
            return with_meta(ProbeReading::red(format!(
                "eject {} train gates red share {} > {} (n={} green={})",
                window.unwrap_or("?"),
                land_flow_fmt(share),
                land_flow_fmt(bars.train_red_max),
                train_n,
                train_green
            )));
        }
    }
    with_meta(ProbeReading::green(format!(
        "green oldest_min={} depth={} h6 landed_per_h={}",
        land_flow_fmt(oldest_min),
        land_flow_fmt(depth),
        landed_per_h.map(land_flow_fmt).unwrap_or_else(|| "unread".into())
    )))
}

/// Probe `dead-lead` 3-arm check over lead seats:
/// (a) trailing failed deliveries >= `failed_bar`,
/// (b) newest turn is an API error / StopFailure,
/// (c) context % > `ctx_pct_bar`.
pub fn probe_dead_lead(leads: &[LeadSample], failed_bar: usize, ctx_pct_bar: f64) -> ProbeReading {
    if leads.is_empty() {
        return ProbeReading::unknown("not read: no lead seats registered");
    }
    let mut findings = Vec::new();
    for lead in leads {
        let mut arms = Vec::new();
        if lead.trailing_failed_deliveries >= failed_bar {
            arms.push(format!("{} failed deliveries", lead.trailing_failed_deliveries));
        }
        if lead.newest_api_error {
            arms.push("newest turn API error".into());
        }
        if let Some(pct) = lead.context_pct {
            if pct > ctx_pct_bar {
                arms.push(format!("context {:.0}% > {:.0}%", pct, ctx_pct_bar));
            }
        }
        if !arms.is_empty() {
            let action = match &lead.rewind_path {
                Some(p) => format!("fold relaunch from {}", p.display()),
                None => format!("fleet seat eclo {} --dry-run", lead.seat),
            };
            findings.push(format!("{} ({}) -> {action}", lead.seat, arms.join(", ")));
        }
    }
    if findings.is_empty() {
        ProbeReading::green(format!("{} lead seat(s) healthy", leads.len()))
    } else {
        ProbeReading::red(findings.join("; "))
    }
}

/// Report-only probe for `hog-tool-child` (auto-kill explicitly disabled).
pub fn probe_hog_tool_child(candidates: &[HogCandidate], max_s: f64, cpu_pct: f64) -> ProbeReading {
    let hogs: Vec<String> = candidates
        .iter()
        .filter(|c| c.age_s >= max_s && c.cpu_pct >= cpu_pct)
        .map(|c| format!("pid {} ({}) {:.0}s {:.0}% cpu", c.pid, c.label, c.age_s, c.cpu_pct))
        .collect();
    if hogs.is_empty() {
        ProbeReading::green("no orphan hog tool children")
    } else {
        ProbeReading::red(format!("report-only (auto-kill disabled): {}", hogs.join("; ")))
    }
}

/// Incremental `chat-signing-gap` probe: loads keyring, machine key states, and alias map ONCE per
/// pass, lists room names without reading every room summary, and verifies each room incrementally
/// via per-room [`fleetd_chat::store::RoomVerifyCursor`] (0 bytes read / 0 Ed25519 verifies on
/// unchanged rooms; seek-to-offset on append; full rescan on truncation/rotation/suffix-proof mismatch).
///
/// The store is opened exactly as the front's duty 9 opens it (`ChatDuty::new(chat_dir, state_root)
/// .with_settings_root(global)`): `chat_state_root` is the front's state root (its `keys`, `admin-key.json`
/// and machine key states) and `fleet_global` the settings root, so `seats.key_dir` resolves to
/// `<global>/keys` where the seats' key files live. Opened over the housekeeping state root alone the
/// ring was `<global>/.state/keys`, which does not exist, and every seat's own row read BAD-SIG
/// "no local profile" while `fleet chat verify` read it VERIFIED.
#[allow(clippy::too_many_arguments)]
pub(crate) fn probe_chat_signing_gap_incremental(
    chat_dir: &Path,
    chat_state_root: &Path,
    fleet_global: &Path,
    _exempt: &[String],
    window_s: f64,
    now: f64,
    proof_bytes: usize,
    cursor_bytes: u64,
    cursors: &mut BTreeMap<String, fleetd_chat::store::RoomVerifyCursor>,
) -> ProbeReading {
    let store = fleetd_chat::ChatStore::new(chat_dir, chat_state_root).with_settings_root(fleet_global);
    let rooms = match fleetd_chat::read::list_room_names(&store, true) {
        Ok(r) => r,
        Err(e) => return ProbeReading::unknown(format!("chat rooms unread: {e}")),
    };
    if rooms.is_empty() {
        cursors.clear();
        return ProbeReading::unknown("not read: no chat rooms present");
    }
    let ctx = match fleetd_chat::store::VerifyContext::load(&store) {
        Ok(c) => c,
        Err(e) => return ProbeReading::unknown(format!("chat signing keys unread: {e}")),
    };
    let cutoff = (window_s > 0.0).then_some(now - window_s);
    let live_set: BTreeSet<&str> = rooms.iter().take(512).map(String::as_str).collect();
    cursors.retain(|k, _| live_set.contains(k.as_str()));

    // Floor for the per-pass cursor byte budget so a `0` setting cannot stall progress.
    const MIN_CURSOR_BUDGET_BYTES: u64 = 1;
    let lane_cap = cursor_bytes.max(MIN_CURSOR_BUDGET_BYTES);
    let mut pass_budget_left = lane_cap;
    let mut bad = Vec::new();
    let mut backlog = Vec::new();
    for room in rooms.into_iter().take(512) {
        let cursor = cursors.entry(room.clone()).or_default();
        let verdict = store.verify_room_incremental_bounded(
            &room,
            &ctx,
            cutoff,
            proof_bytes,
            pass_budget_left,
            lane_cap,
            cursor,
        );
        pass_budget_left = pass_budget_left.saturating_sub(verdict.bytes_read);
        if verdict.bad_sig > 0 || verdict.mismatch > 0 {
            bad.push(format!("{room}: {} BAD-SIG, {} MISMATCH", verdict.bad_sig, verdict.mismatch));
        } else if verdict.deferred || !cursor.caught_up() {
            backlog.push(format!("{room} (backlog)"));
        } else if let Some(fault) = verdict.fault.filter(|f| f.contains("cursor_bytes")) {
            backlog.push(format!("{room} ({fault})"));
        }
    }
    if !bad.is_empty() {
        ProbeReading::red(bad.into_iter().take(6).collect::<Vec<_>>().join("; "))
    } else if !backlog.is_empty() {
        ProbeReading::unknown(format!(
            "chat signing catching up: {}",
            backlog.into_iter().take(6).collect::<Vec<_>>().join("; ")
        ))
    } else {
        ProbeReading::green("chat signing clean")
    }
}

/// Pure parser for `systemctl show` restart-loop output enforcing `health.timer_output_max_bytes`
/// and `health.timer_max_units`.
pub(crate) fn parse_service_restart_loop_output(
    out: &[u8],
    prev_restarts: &mut BTreeMap<String, u64>,
    max_delta: u64,
    limits: TimerCensusLimits,
) -> ProbeReading {
    if out.len() > limits.output_max_bytes {
        return ProbeReading::unknown(format!(
            "service restart census unread: output {} bytes exceeds health.timer_output_max_bytes ({})",
            out.len(),
            limits.output_max_bytes
        ));
    }
    let mut looping = Vec::new();
    let mut id = String::new();
    let mut sub = String::new();
    let mut nrestarts = 0u64;
    let mut seen_units = 0usize;
    let mut blocks: Vec<(String, String, u64)> = Vec::new();
    let push_block = |id: &str, sub: &str, n: u64, out: &mut Vec<(String, String, u64)>, seen: &mut usize| {
        if id.is_empty() {
            return;
        }
        *seen += 1;
        out.push((id.to_string(), sub.to_string(), n));
    };
    for line in String::from_utf8_lossy(out).lines() {
        if line.trim().is_empty() {
            push_block(&id, &sub, nrestarts, &mut blocks, &mut seen_units);
            id.clear();
            sub.clear();
            nrestarts = 0;
            continue;
        }
        if let Some(v) = line.strip_prefix("Id=") {
            id = v.to_string();
        } else if let Some(v) = line.strip_prefix("SubState=") {
            sub = v.to_string();
        } else if let Some(v) = line.strip_prefix("NRestarts=") {
            nrestarts = v.parse().unwrap_or(0);
        }
    }
    push_block(&id, &sub, nrestarts, &mut blocks, &mut seen_units);
    if seen_units > limits.max_units {
        return ProbeReading::unknown(format!(
            "service restart census refused coverage: {seen_units} units exceed health.timer_max_units ({})",
            limits.max_units
        ));
    }
    for (unit_id, unit_sub, n) in blocks {
        let old = prev_restarts.insert(unit_id.clone(), n);
        if unit_sub == "auto-restart" {
            looping.push(format!("{unit_id} auto-restart (NRestarts={n})"));
        } else if let Some(b) = old {
            if n.saturating_sub(b) > max_delta {
                looping.push(format!("{unit_id} NRestarts +{}(now {n})", n - b));
            }
        }
    }
    if !looping.is_empty() {
        ProbeReading::red(looping.into_iter().take(6).collect::<Vec<_>>().join("; "))
    } else if seen_units == 0 {
        ProbeReading::unknown("not read: systemctl show returned 0 services")
    } else {
        ProbeReading::green(format!("{seen_units} service(s) free of restart loops"))
    }
}

/// Probe `service-restart-loop` via bounded `systemctl --user show` on Linux, narrowing the query to
/// active/activating/failed/reloading/deactivating services when `live_units` is already available.
#[cfg(target_os = "linux")]
pub(crate) fn probe_service_restart_loop(
    prev_restarts: &mut BTreeMap<String, u64>,
    max_delta: u64,
    limits: TimerCensusLimits,
    live_units: Option<&BTreeMap<String, (String, String, String)>>,
) -> ProbeReading {
    if let Some(units) = live_units {
        if units.len() > limits.max_units {
            return ProbeReading::unknown(format!(
                "service restart census refused coverage: {} units exceed health.timer_max_units ({})",
                units.len(),
                limits.max_units
            ));
        }
    }
    let mut cmd = std::process::Command::new("systemctl");
    let target_services: Option<Vec<&str>> = live_units.map(|units| {
        units
            .iter()
            .filter(|(name, (_, active, sub))| {
                name.ends_with(".service")
                    && (matches!(
                        active.as_str(),
                        "active" | "activating" | "failed" | "reloading" | "deactivating"
                    ) || sub == "auto-restart")
            })
            .map(|(name, _)| name.as_str())
            .collect()
    });
    if let Some(ref svcs) = target_services {
        if svcs.is_empty() {
            let total = live_units.map_or(0, |u| u.keys().filter(|k| k.ends_with(".service")).count());
            return if total == 0 {
                ProbeReading::unknown("not read: systemctl returned 0 services")
            } else {
                ProbeReading::green(format!("{total} service(s) free of restart loops"))
            };
        }
        cmd.args([
            "--user",
            "show",
            "--property=Id,SubState,NRestarts",
            "--no-pager",
        ]);
        for s in svcs {
            cmd.arg(s);
        }
    } else {
        cmd.args([
            "--user",
            "show",
            "--all",
            "--type=service",
            "--property=Id,SubState,NRestarts",
            "--no-pager",
        ]);
    }
    let out = match fleetd_infra::child::bounded(&mut cmd, None, limits.read_timeout) {
        Ok(o) if o.status.is_some_and(|s| s.success()) => o.out,
        Ok(_) => return ProbeReading::unknown("systemctl show did not finish cleanly"),
        Err(e) => return ProbeReading::unknown(format!("systemctl show failed: {e}")),
    };
    parse_service_restart_loop_output(&out, prev_restarts, max_delta, limits)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn probe_service_restart_loop(
    _prev_restarts: &mut BTreeMap<String, u64>,
    _max_delta: u64,
    _limits: TimerCensusLimits,
    _live_units: Option<&BTreeMap<String, (String, String, String)>>,
) -> ProbeReading {
    ProbeReading::unknown("not read: systemd restart-loop probe unsupported on non-Linux")
}

/// Pure evaluator for `timer-failed`: checks enabled/loaded rendered timers (skipping masked,
/// disabled, absent/retired, dropped, fenced, or actively paused timers) plus any loaded failed
/// user timer or backing `.service`.
pub fn evaluate_timer_failed(
    rendered_timers: &[String],
    dropped_units: &BTreeSet<String>,
    fenced_units: &BTreeSet<String>,
    live_units: &BTreeMap<String, (String, String, String)>,
    unit_file_states: Option<&BTreeMap<String, String>>,
    paused_keys: &BTreeSet<String>,
) -> ProbeReading {
    let mut off = Vec::new();
    let mut checked = 0usize;
    for unit in rendered_timers {
        let key = unit.strip_suffix(".timer").unwrap_or(unit);
        if dropped_units.contains(unit)
            || fenced_units.contains(unit)
            || fenced_units.contains(key)
            || paused_keys.contains(key)
        {
            continue;
        }
        if let Some(files) = unit_file_states {
            match files.get(unit).map(String::as_str) {
                None | Some("masked" | "masked-runtime" | "disabled") => continue,
                Some(_) => {}
            }
        }
        checked += 1;
        let active = live_units.get(unit).map_or("not loaded", |u| u.1.as_str());
        if !crate::doctor_estate::LIVE_UNIT.contains(&active) {
            off.push(format!("{unit} {active}"));
        }
    }
    // Also surface any loaded user `.timer` (or its backing `.service`) currently in `failed` state.
    for (unit, (_, active, _)) in live_units {
        if active != "failed" {
            continue;
        }
        let is_timer = unit.ends_with(".timer");
        let is_timer_service = unit
            .strip_suffix(".service")
            .is_some_and(|base| live_units.contains_key(&format!("{base}.timer")));
        if !is_timer && !is_timer_service {
            continue;
        }
        let key = unit
            .strip_suffix(".timer")
            .or_else(|| unit.strip_suffix(".service"))
            .unwrap_or(unit);
        if paused_keys.contains(key) || fenced_units.contains(unit) {
            continue;
        }
        if let Some(files) = unit_file_states {
            if matches!(
                files.get(unit).map(String::as_str),
                Some("masked" | "masked-runtime")
            ) {
                continue;
            }
        }
        let entry = format!("{unit} failed");
        if !off.contains(&entry) {
            off.push(entry);
        }
    }
    if !off.is_empty() {
        ProbeReading::red(format!(
            "{} timer issue(s): {}",
            off.len(),
            off.into_iter().take(8).collect::<Vec<_>>().join(", ")
        ))
    } else if checked == 0 {
        ProbeReading::unknown("not read: no enabled rendered timers found")
    } else {
        ProbeReading::green(format!("{checked} enabled timer(s) active or paused"))
    }
}

/// Live `timer-failed` probe filtering out retired/masked/disabled/fenced timers, reusing the pass's
/// shared `user_units()` snapshot and querying `systemctl --user is-enabled` ONLY for the needed units.
#[cfg(test)]
pub(crate) fn probe_timer_failed_live(
    global: &Path,
    settings: &crate::settings::Settings,
    now: f64,
    limits: TimerCensusLimits,
    shared_units: &crate::doctor_estate::Units,
) -> ProbeReading {
    probe_timer_failed_live_with_pauses(global, settings, now, limits, shared_units, None)
}

pub(crate) fn probe_timer_failed_live_with_pauses(
    global: &Path,
    settings: &crate::settings::Settings,
    now: f64,
    limits: TimerCensusLimits,
    shared_units: &crate::doctor_estate::Units,
    shared_pauses: Option<&PauseRegistryLoad>,
) -> ProbeReading {
    let live_units = match shared_units {
        Ok(u) => u,
        Err(why) => return ProbeReading::unknown(format!("not read: {why}")),
    };
    if live_units.len() > limits.max_units {
        return ProbeReading::unknown(format!(
            "timer census refused coverage: {} units exceed health.timer_max_units ({})",
            live_units.len(),
            limits.max_units
        ));
    }
    let release_root = crate::doctor_estate::release_tree();
    let (rendered_timers, dropped_units) = match release_root.as_deref() {
        Some(root) => load_release_units_cached(root),
        None => (Vec::new(), BTreeSet::new()),
    };
    let fenced_units = fenced_legacy_units(settings);
    let owned_pauses;
    let pauses = match shared_pauses {
        Some(loaded) => loaded,
        None => {
            let pause_path = global.join(".state").join(settings.text("pause.registry_file"));
            owned_pauses = load_pause_registry(&pause_path);
            &owned_pauses
        }
    };
    let paused_keys = active_pause_keys_from_loaded(pauses, now);

    // Collect only the exact units `evaluate_timer_failed` inspects so we run `is-enabled` (~15 ms)
    // instead of `list-unit-files` (~1900 ms).
    let mut query_units: Vec<String> = Vec::new();
    for unit in &rendered_timers {
        let key = unit.strip_suffix(".timer").unwrap_or(unit);
        if !dropped_units.contains(unit)
            && !fenced_units.contains(unit)
            && !fenced_units.contains(key)
            && !paused_keys.contains(key)
        {
            query_units.push(unit.clone());
        }
    }
    for (unit, (_, active, _)) in live_units {
        if active != "failed" {
            continue;
        }
        let is_timer = unit.ends_with(".timer");
        let is_timer_service = unit
            .strip_suffix(".service")
            .is_some_and(|base| live_units.contains_key(&format!("{base}.timer")));
        if is_timer || is_timer_service {
            query_units.push(unit.clone());
        }
    }
    query_units.sort();
    query_units.dedup();
    let unit_files = read_user_unit_file_states_bounded(&query_units, limits.read_timeout, limits.output_max_bytes);
    evaluate_timer_failed(
        &rendered_timers,
        &dropped_units,
        &fenced_units,
        live_units,
        unit_files.as_ref(),
        &paused_keys,
    )
}

pub(crate) fn probe_dropped_units_live(shared_units: &crate::doctor_estate::Units) -> ProbeReading {
    let release_root = crate::doctor_estate::release_tree();
    let c = crate::doctor_estate::check_dropped_units(shared_units, release_root.as_deref());
    match c.verdict.as_str() {
        crate::doctor::OK => ProbeReading::green(c.detail),
        crate::doctor::FAULT => ProbeReading::red(c.detail),
        _ => ProbeReading::unknown(c.detail),
    }
}

pub(crate) fn fenced_legacy_units(settings: &crate::settings::Settings) -> BTreeSet<String> {
    let key = match settings.value("legacy_fence.units").is_array() {
        true => "legacy_fence.units",
        false => "prior_fence.units",
    };
    let mut set: BTreeSet<String> = settings.words(key).into_iter().collect();
    // Ensure default fenced legacy follower units are always included even when settings catalog omits legacy_fence.units.
    set.insert("fab-release-follow.timer".into());
    set.insert("fab-release-follow.service".into());
    set
}

fn active_pause_keys_from_loaded(loaded: &PauseRegistryLoad, now: f64) -> BTreeSet<String> {
    match loaded {
        PauseRegistryLoad::Loaded { open, .. } => open
            .iter()
            .filter(|(_, due)| **due > now)
            .map(|(k, _)| k.clone())
            .collect(),
        PauseRegistryLoad::Absent | PauseRegistryLoad::Unreadable(_) => BTreeSet::new(),
    }
}

fn record_is_inactive(rec: &serde_json::Map<String, Value>) -> bool {
    let truthy = |v: &Value| match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    };
    rec.get("retired").is_some_and(truthy)
        || rec.get("retired_at").is_some_and(truthy)
        || rec.get("archived").is_some_and(truthy)
        || rec.get("desired_down").is_some_and(truthy)
}

fn load_seat_record_map(
    global: &Path,
    front_state_root: Option<&Path>,
    seat: &str,
) -> Option<serde_json::Map<String, Value>> {
    let mut candidates = Vec::new();
    if let Some(sr) = front_state_root {
        candidates.push(sr.join("seats").join(format!("{seat}.json")));
    }
    candidates.push(global.join("fleetd-front").join("seats").join(format!("{seat}.json")));
    candidates.push(global.join("seats").join(format!("{seat}.json")));
    candidates.push(global.join("seats").join(seat).join("record.json"));
    for p in candidates {
        if let Ok(bytes) = read_regular(&p) {
            if let Ok(Value::Object(rec)) = serde_json::from_slice::<Value>(&bytes) {
                return Some(rec);
            }
        }
    }
    None
}

/// Filter `door.hook_homes` to skip archived, retired, `desired_down`, or unregistered seat folders
/// under `<global>/seats/<seat>/...` while NEVER skipping live active seats or shared hook homes.
/// When `active_records` is already loaded in the same pass, membership is answered directly without
/// re-reading per-seat JSON or archive files.
pub(crate) fn filter_active_hook_homes_with_records(
    homes: &[PathBuf],
    global: &Path,
    front_state_root: Option<&Path>,
    active_records: Option<&BTreeMap<String, serde_json::Map<String, Value>>>,
) -> Vec<PathBuf> {
    let seats_root = global.join("seats");
    let mut out = Vec::new();
    for home in homes {
        let seat_name = home
            .strip_prefix(&seats_root)
            .ok()
            .and_then(|rel| rel.components().next())
            .and_then(|c| c.as_os_str().to_str());
        let Some(seat) = seat_name else {
            out.push(home.clone());
            continue;
        };
        if let Some(active) = active_records {
            if active.contains_key(seat) {
                out.push(home.clone());
            }
            continue;
        }
        if matches!(
            fleetd_seats::record::archive_read(global, seat),
            Ok(Some(rec)) if rec.get("ended").is_none_or(Value::is_null)
        ) {
            continue;
        }
        let Some(rec) = load_seat_record_map(global, front_state_root, seat) else {
            // Unregistered leftover seat folder under `<global>/seats/<seat>`.
            continue;
        };
        if record_is_inactive(&rec) {
            continue;
        }
        out.push(home.clone());
    }
    out
}

pub(crate) fn discover_active_seat_records(
    fleet_global: &Path,
    front_state_root: Option<&Path>,
) -> Result<BTreeMap<String, serde_json::Map<String, Value>>, String> {
    let mut flat_dirs = Vec::new();
    if let Some(sr) = front_state_root {
        flat_dirs.push(sr.join("seats"));
    }
    let default_front_seats = fleet_global.join("fleetd-front").join("seats");
    if !flat_dirs.contains(&default_front_seats) {
        flat_dirs.push(default_front_seats);
    }
    flat_dirs.push(fleet_global.join("seats"));
    let archive_dir = fleet_global.join(".state").join("seat-archive");

    let mut dir_stamps: Vec<(PathBuf, Option<StatStamp>)> =
        flat_dirs.iter().map(|d| (d.clone(), path_stamp(d))).collect();
    dir_stamps.push((archive_dir.clone(), path_stamp(&archive_dir)));

    let cache_key = (
        fleet_global.to_path_buf(),
        front_state_root.map(Path::to_path_buf),
    );
    if let Ok(held) = active_seat_records_cache().lock() {
        if let Some(hit) = held.iter().find(|e| e.key == cache_key && e.dir_stamps == dir_stamps) {
            if hit.file_stamps.iter().all(|(p, st)| path_stamp(p) == *st) {
                return Ok(hit.records.clone());
            }
        }
    }

    let mut records: BTreeMap<String, serde_json::Map<String, Value>> = BTreeMap::new();
    let mut file_stamps: Vec<(PathBuf, Option<StatStamp>)> = Vec::new();
    let mut saw_dir = false;
    let mut seen_seats: BTreeSet<String> = BTreeSet::new();

    for dir in &flat_dirs {
        let entries = match fs::read_dir(dir) {
            Ok(e) => {
                saw_dir = true;
                e
            }
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("seat records dir {} unreadable: {e}", dir.display())),
        };
        let mut items: Vec<(String, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if stem.starts_with('.') {
                    continue;
                }
                items.push((stem.to_string(), path));
            } else if path.is_dir() {
                items.push((entry.file_name().to_string_lossy().into_owned(), path.join("record.json")));
            }
        }
        // Match load_seat_record_map: try flat records before nested fallbacks.
        items.sort_by_key(|(_, path)| path.parent() != Some(dir.as_path()));
        for (seat, rec_path) in items {
            if seen_seats.contains(&seat) {
                continue;
            }
            // Creating a nested record does not change the flat directory stamp.
            let stamp = path_stamp(&rec_path);
            file_stamps.push((rec_path.clone(), stamp));
            if stamp.is_none() {
                continue;
            }
            let Ok(bytes) = read_regular(&rec_path) else {
                continue;
            };
            let Ok(Value::Object(rec)) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            seen_seats.insert(seat.clone());
            if record_is_inactive(&rec) {
                continue;
            }
            let arch_path = fleetd_seats::record::archive_path(fleet_global, &seat);
            file_stamps.push((arch_path.clone(), path_stamp(&arch_path)));
            if matches!(
                fleetd_seats::record::archive_read(fleet_global, &seat),
                Ok(Some(ar)) if ar.get("ended").is_none_or(Value::is_null)
            ) {
                continue;
            }
            records.insert(seat, rec);
        }
    }
    if !saw_dir {
        return Err("not read: no seat homes yet".into());
    }
    if let Ok(mut held) = active_seat_records_cache().lock() {
        held.retain(|e| e.key != cache_key);
        if held.len() >= INCIDENT_CACHE_MAX_ENTRIES {
            held.remove(0);
        }
        held.push(CachedSeatRecords {
            key: cache_key,
            dir_stamps,
            file_stamps,
            records: records.clone(),
        });
    }
    Ok(records)
}

pub(crate) fn probe_seat_skills_links_live_with_records(
    global: &Path,
    records: &Result<BTreeMap<String, serde_json::Map<String, Value>>, String>,
    settings: &crate::settings::Settings,
) -> ProbeReading {
    let (_fleet_global, fleet_home, fab_global) = crate::estate_roots(global);
    let records = match records {
        Ok(r) => r,
        Err(why) => return ProbeReading::unknown(why.clone()),
    };
    let hub_once = crate::doctor::read_skills_hub(Some(&fab_global)).ok().flatten();
    let mut missing = Vec::new();
    let mut elsewhere = Vec::new();
    let checked = records.len();
    for (seat, rec) in records {
        let chk = crate::doctor::seat_skills_link_check(
            rec,
            settings,
            &fleet_home,
            Some(&fab_global),
            hub_once.as_deref(),
        );
        if chk.verdict == crate::doctor::FAULT {
            if chk.name == crate::doctor::SKILLS_MISSING_NAME {
                missing.push(seat.clone());
            } else {
                elsewhere.push(seat.clone());
            }
        }
    }
    if missing.is_empty() && elsewhere.is_empty() {
        if checked == 0 {
            return ProbeReading::unknown("not read: no seat records found");
        }
        return ProbeReading::green(format!("{checked} seat skills link(s) healthy"));
    }
    let mut parts = Vec::new();
    if !missing.is_empty() {
        parts.push(format!("missing skills link: {}", missing.join(", ")));
    }
    if !elsewhere.is_empty() {
        parts.push(format!("noncanonical skills link (left untouched): {}", elsewhere.join(", ")));
    }
    let mut r = ProbeReading::red(parts.join("; "));
    if missing.is_empty() && !elsewhere.is_empty() {
        r.meta = Some(serde_json::json!({"elsewhere_only": true}));
    }
    r
}

/// Create-only repair for `seat-skills-link` (NEVER touches `elsewhere` / existing paths).
pub fn repair_seat_skills_links_live(
    global: &Path,
    front_state_root: Option<&Path>,
    settings: &crate::settings::Settings,
) -> RepairResult {
    let (fleet_global, fleet_home, fab_global) = crate::estate_roots(global);
    let hub = match crate::doctor::read_skills_hub(Some(&fab_global)) {
        Ok(Some(h)) if h.is_dir() => h,
        _ => {
            return RepairResult {
                ok: false,
                detail: "canonical skills hub absent or unreadable".into(),
            };
        }
    };
    let records = match discover_active_seat_records(&fleet_global, front_state_root) {
        Ok(r) => r,
        Err(why) => return RepairResult { ok: false, detail: why },
    };
    let vendor_words = settings.words("seats.vendor_cli_skills_home");
    let user_home = fleet_home.parent().unwrap_or(&fleet_home).to_path_buf();
    let mut created = Vec::new();
    let mut failed = Vec::new();
    for (seat, rec) in &records {
        let chk = crate::doctor::seat_skills_link_check(rec, settings, &fleet_home, Some(&fab_global), Some(&hub));
        if chk.verdict == crate::doctor::FAULT && chk.name == crate::doctor::SKILLS_MISSING_NAME {
            let (status, detail) = fleetd_seats::home::seat_skills_link(
                rec,
                &vendor_words,
                &user_home,
                Some(&hub),
                true,
            );
            if status == fleetd_seats::home::SkillsLinkStatus::Ok {
                created.push(seat.clone());
            } else {
                failed.push(format!("{seat}: {detail}"));
            }
        }
    }
    if failed.is_empty() {
        RepairResult {
            ok: true,
            detail: format!("created skills links for {} seat(s): {}", created.len(), created.join(", ")),
        }
    } else {
        RepairResult {
            ok: false,
            detail: format!("failed: {}", failed.join("; ")),
        }
    }
}

pub fn is_lock_held(path: &Path) -> bool {
    // fail-open-allow: an absent lock file means no release flip currently holds the lock.
    let Ok(f) = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) else {
        return false;
    };
    fleetd_infra::fs::exclusive_lock_is_held(&f).unwrap_or(false)
}

/// Real front-socket liveness handshake for Tier-3 restart gating (`web-chat-down` / `console-tailnet-down`):
/// connects to `sock_path`, completes a framed v1 `hello` + `ping` round-trip within `timeout`, and requires
/// `ok: true` on both frames. A listening-but-silent or wedged accept loop times out and returns `false`.
#[cfg(unix)]
pub fn probe_front_socket_hello(sock_path: &Path, timeout: Duration) -> bool {
    use std::os::unix::net::UnixStream;
    let Ok(mut stream) = UnixStream::connect(sock_path) else {
        return false;
    };
    if stream.set_read_timeout(Some(timeout)).is_err() || stream.set_write_timeout(Some(timeout)).is_err() {
        return false;
    }
    let write_frame = |s: &mut UnixStream, body: &[u8]| -> bool {
        let Ok(len) = u32::try_from(body.len()) else { return false };
        let mut buf = Vec::with_capacity(4 + body.len());
        buf.extend_from_slice(&len.to_be_bytes());
        buf.extend_from_slice(body);
        s.write_all(&buf).is_ok() && s.flush().is_ok()
    };
    let read_frame = |s: &mut UnixStream| -> Option<Value> {
        let mut head = [0u8; 4];
        s.read_exact(&mut head).ok()?;
        let len = u32::from_be_bytes(head) as usize;
        if len == 0 || len > 64 * 1024 {
            return None;
        }
        let mut body = vec![0u8; len];
        s.read_exact(&mut body).ok()?;
        serde_json::from_slice(&body).ok()
    };
    let hello = br#"{"op":"hello","proto":1,"client":"incident-watch"}"#;
    if !write_frame(&mut stream, hello) {
        return false;
    }
    let Some(ack) = read_frame(&mut stream) else {
        return false;
    };
    if ack.get("ok") != Some(&Value::Bool(true)) {
        return false;
    }
    let ping = br#"{"op":"ping"}"#;
    if !write_frame(&mut stream, ping) {
        return false;
    }
    let Some(pong) = read_frame(&mut stream) else {
        return false;
    };
    pong.get("ok") == Some(&Value::Bool(true))
}

#[cfg(not(unix))]
pub fn probe_front_socket_hello(_sock_path: &Path, _timeout: Duration) -> bool {
    false
}

/// The most processes one scan reads. Past it the scan says so instead of calling the unread rest clean.
const HOG_SCAN_MAX_PIDS: usize = 16_384;

#[cfg(target_os = "linux")]
fn parse_proc_stat(bytes: &[u8]) -> Option<(String, u32, f64, f64, f64)> {
    let stat_text = String::from_utf8_lossy(bytes);
    let open_paren = stat_text.find('(')?;
    let close_paren = stat_text.rfind(')')?;
    if close_paren <= open_paren {
        return None;
    }
    let name = stat_text[open_paren + 1..close_paren].to_string();
    let after = &stat_text[close_paren + 1..];
    let mut fields = after.split_whitespace();
    let _state = fields.next()?; // field 3 (index 0)
    let ppid = fields.next()?.parse::<u32>().ok()?; // field 4 (index 1)
    let utime = fields.nth(9)?.parse::<f64>().unwrap_or(0.0); // field 14 (index 11)
    let stime = fields.next()?.parse::<f64>().unwrap_or(0.0); // field 15 (index 12)
    let starttime = fields.nth(6)?.parse::<f64>().unwrap_or(0.0); // field 22 (index 19)
    Some((name, ppid, utime, stime, starttime))
}

#[cfg(target_os = "linux")]
fn dev_major_minor(dev: u64) -> (u64, u64) {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    (major, minor)
}

#[cfg(target_os = "linux")]
fn path_is_cgroup2_cached(dev: u64) -> bool {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<Option<(u64, bool)>>> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = lock.lock() {
        if let Some((cached_dev, is_cg2)) = *guard {
            if cached_dev == dev {
                return is_cg2;
            }
        }
    }
    let (major, minor) = dev_major_minor(dev);
    let want = format!("{major}:{minor}");
    let is_cg2 = match read_no_follow(Path::new("/proc/self/mountinfo"), 256 * 1024, false) {
        Ok((bytes, _)) => String::from_utf8_lossy(&bytes).lines().any(|line| {
            let Some((left, right)) = line.split_once(" - ") else {
                return false;
            };
            left.split_whitespace().nth(2) == Some(want.as_str())
                && right.split_whitespace().next() == Some("cgroup2")
        }),
        Err(_) => false,
    };
    if let Ok(mut guard) = lock.lock() {
        *guard = Some((dev, is_cg2));
    }
    is_cg2
}

#[cfg(target_os = "linux")]
fn is_slice_dir_name(name: Option<&std::ffi::OsStr>) -> bool {
    name.and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".slice"))
}

#[cfg(target_os = "linux")]
fn live_agents_slice(proc_root: &Path) -> Option<(PathBuf, bool)> {
    use std::os::unix::fs::MetadataExt;
    if proc_root != Path::new("/proc") {
        return None;
    }
    let manager = fleetd_bones::stack_pass::look::user_manager(
        &fleetd_bones::stack_pass::look::Roots::live(),
    )?;
    let slice = manager.join("agents.slice");
    let meta = fs::symlink_metadata(&slice).ok()?;
    if !meta.is_dir() {
        return None;
    }
    Some((slice, path_is_cgroup2_cached(meta.dev())))
}

#[cfg(target_os = "linux")]
fn collect_cgroup_slice_pids(slice: &Path, cgroup2: bool) -> Result<Vec<(u32, bool)>, String> {
    use std::os::unix::fs::MetadataExt;
    let root_has_subdirs = fs::symlink_metadata(slice).is_ok_and(|m| m.nlink() != 2);
    let root_is_slice = cgroup2 && is_slice_dir_name(slice.file_name());
    let mut folders = vec![(slice.to_path_buf(), root_has_subdirs, root_is_slice)];
    let mut seen: BTreeSet<u32> = BTreeSet::new();
    let mut pids: Vec<(u32, bool)> = Vec::new();
    while let Some((folder, may_have_subdirs, is_slice)) = folders.pop() {
        if may_have_subdirs {
            if let Ok(entries) = fs::read_dir(&folder) {
                for entry in entries.flatten() {
                    if entry.file_type().is_ok_and(|t| t.is_dir()) {
                        let sub_has_subdirs = entry.metadata().map(|m| m.nlink() != 2).unwrap_or(true);
                        let sub_is_slice = cgroup2 && is_slice_dir_name(Some(entry.file_name().as_os_str()));
                        if !sub_has_subdirs && sub_is_slice {
                            continue;
                        }
                        folders.push((entry.path(), sub_has_subdirs, sub_is_slice));
                    }
                }
            }
        }
        if !is_slice {
            let is_service = folder
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".service"));
            if let Ok((bytes, _)) = read_no_follow(&folder.join("cgroup.procs"), 256 * 1024, false) {
                for tok in String::from_utf8_lossy(&bytes).split_whitespace() {
                    if let Ok(pid) = tok.parse::<u32>() {
                        if seen.insert(pid) {
                            pids.push((pid, is_service));
                            if pids.len() > HOG_SCAN_MAX_PIDS {
                                return Err(format!(
                                    "not read: more than {HOG_SCAN_MAX_PIDS} processes"
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(pids)
}

#[cfg(target_os = "linux")]
fn scan_hog_tool_children_with_slice(
    proc_root: &Path,
    agents_slice: Option<&Path>,
    cgroup2: bool,
) -> Result<Vec<HogCandidate>, String> {
    let uptime_bytes = read_no_follow(&proc_root.join("uptime"), 256, false)
        .map_err(|e| format!("not read: {}/uptime ({e})", proc_root.display()))?
        .0;
    let uptime_s: f64 = String::from_utf8_lossy(&uptime_bytes)
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|x| x.is_finite() && *x >= 0.0)
        .ok_or_else(|| "not read: malformed /proc/uptime".to_string())?;
    let mut hogs = Vec::new();
    let mut ppid_is_systemd: BTreeMap<u32, bool> = BTreeMap::new();
    let mut in_slice = 0usize;
    let mut inspect_pid = |pid: u32, is_service: bool| {
        if is_service && in_slice > 0 {
            return;
        }
        let pdir = proc_root.join(pid.to_string());
        let Ok((stat_bytes, _)) = read_no_follow(&pdir.join("stat"), 4096, false) else {
            return;
        };
        let Some((name, ppid, utime, stime, starttime)) = parse_proc_stat(&stat_bytes) else {
            return;
        };
        in_slice += 1;
        if is_service {
            return;
        }
        let adopted = ppid == 1
            || *ppid_is_systemd.entry(ppid).or_insert_with(|| {
                read_no_follow(&proc_root.join(ppid.to_string()).join("comm"), 64, false)
                    .is_ok_and(|(b, _)| String::from_utf8_lossy(&b).trim() == "systemd")
            });
        if !adopted {
            return;
        }
        let hz = 100.0;
        let age_s = (uptime_s - (starttime / hz)).max(0.0);
        let cpu_s = (utime + stime) / hz;
        let cpu_pct = if age_s > 1.0 { (cpu_s / age_s) * 100.0 } else { 0.0 };
        hogs.push(HogCandidate {
            pid,
            age_s,
            cpu_pct,
            label: if name.is_empty() { format!("pid-{pid}") } else { name },
        });
    };

    if let Some(slice) = agents_slice {
        for (pid, is_service) in collect_cgroup_slice_pids(slice, cgroup2)? {
            inspect_pid(pid, is_service);
        }
    } else {
        let entries = fs::read_dir(proc_root)
            .map_err(|e| format!("not read: {} ({e})", proc_root.display()))?;
        let mut scanned = 0usize;
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let Some(pid_str) = fname.to_str() else { continue };
            let Ok(pid) = pid_str.parse::<u32>() else { continue };
            scanned += 1;
            if scanned > HOG_SCAN_MAX_PIDS {
                return Err(format!("not read: more than {HOG_SCAN_MAX_PIDS} processes"));
            }
            let pdir = entry.path();
            let Ok((cg_bytes, _)) = read_no_follow(&pdir.join("cgroup"), 4096, false) else {
                continue;
            };
            let cg = String::from_utf8_lossy(&cg_bytes);
            if !cg.contains("agents.slice") {
                continue;
            }
            inspect_pid(pid, cg.trim().ends_with(".service"));
        }
    }
    if in_slice == 0 {
        return Err("not read: no process of agents.slice seen".into());
    }
    Ok(hogs)
}

/// Linux `/proc` scan for orphaned tool children inside `agents.slice` (report-only). An orphan of a user's session is
/// taken in by that user's service manager, not by pid 1, so a parent whose name is `systemd` counts as well; the main
/// process of a `.service` is that manager's own child and no orphan. `Err` when `/proc`, or every process of the slice,
/// could not be read: "no orphan" is said only by a scan that saw the slice.
///
/// On live `/proc` when the user manager's `agents.slice` directory exists, enumerates candidate PIDs directly from
/// `agents.slice/**/cgroup.procs` (skipping empty `*.slice` containers via `nlink == 2` on cgroup2) instead of opening
/// `/proc/<pid>/cgroup` for every process on the host; falls back to the `/proc` walk whenever `proc_root != /proc`
/// or the slice directory is absent.
#[cfg(target_os = "linux")]
pub fn scan_hog_tool_children(proc_root: &Path) -> Result<Vec<HogCandidate>, String> {
    let slice = live_agents_slice(proc_root);
    let (slice_ref, cgroup2) = match &slice {
        Some((p, cg2)) => (Some(p.as_path()), *cg2),
        None => (None, false),
    };
    scan_hog_tool_children_with_slice(proc_root, slice_ref, cgroup2)
}

#[cfg(not(target_os = "linux"))]
pub fn scan_hog_tool_children(_proc_root: &Path) -> Result<Vec<HogCandidate>, String> {
    Err("not read: procfs hog scan unsupported on non-Linux".into())
}

/// Live systemd user unit name for the resident front daemon (external host unit contract).
pub(crate) const FRONT_SYSTEMD_UNIT: &str = "fleet-fleetd-current.service";

/// Bounded Tier-3 resident restart via `systemctl --user restart` on Linux.
#[cfg(target_os = "linux")]
pub fn restart_residents_systemd(timeout: Duration) -> Result<String, String> {
    let mut cmd = std::process::Command::new("systemctl");
    cmd.args(["--user", "restart", FRONT_SYSTEMD_UNIT]);
    match fleetd_infra::child::bounded(&mut cmd, None, timeout) {
        Ok(o) if o.status.is_some_and(|s| s.success()) => {
            Ok(format!("restarted {FRONT_SYSTEMD_UNIT}"))
        }
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.err);
            let msg = err.trim();
            if msg.is_empty() {
                Err(format!("systemctl --user restart {FRONT_SYSTEMD_UNIT} failed"))
            } else {
                Err(format!("systemctl restart failed: {msg}"))
            }
        }
        Err(e) => Err(format!("systemctl restart error: {e}")),
    }
}

#[cfg(not(target_os = "linux"))]
pub fn restart_residents_systemd(_timeout: Duration) -> Result<String, String> {
    Err("no repair connected: systemd user restart unsupported on this OS".into())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardFinding {
    pub id: String,
    pub kind: String,
    pub owner: Option<String>,
    pub owner_rested: bool,
    pub owner_recorded: bool,
    pub summary: String,
}

pub const BOARD_OWNERS_SETTING: &str = "incidents.board_owners";

pub fn board_owner_slug(label: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in label.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

pub fn parse_board_owners(words: &[String]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for word in words {
        let Some((k, v)) = word.split_once('=') else { continue };
        let key = k.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        if let Some(seat) = normalize_board_owner(Some(v)) {
            out.insert(key, seat);
        } else {
            out.remove(&key);
        }
    }
    out
}

fn merge_board_owners(board: &Value, setting_owners: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = board
        .get("board_owners")
        .and_then(|v| v.get("owners"))
        .and_then(Value::as_object)
    {
        for (k, v) in obj {
            let key = k.trim().to_ascii_lowercase();
            if !key.is_empty() {
                if let Some(seat) = normalize_board_owner(v.as_str()) {
                    out.insert(key, seat);
                }
            }
        }
    }
    for (k, v) in setting_owners {
        out.insert(k.clone(), v.clone());
    }
    out
}

fn section_linked_gate(section: &str) -> Option<&'static str> {
    match section {
        "resident" => Some("3"),
        "ledger_check" => Some("4"),
        "console_pass" => Some("8"),
        "export" | "naive_review" => Some("9"),
        "reboot_acceptance" | "node_drain" | "seat_culture" => Some("10"),
        _ => None,
    }
}

fn lookup_owner_candidates(owners: &BTreeMap<String, String>, candidates: &[String]) -> Option<String> {
    for key in candidates {
        if let Some(seat) = owners.get(&key.to_ascii_lowercase()) {
            return Some(seat.clone());
        }
    }
    None
}

fn lookup_gate_setting_owner(owners: &BTreeMap<String, String>, gate_num: &str) -> Option<String> {
    let g = gate_num.trim().to_ascii_lowercase();
    lookup_owner_candidates(owners, &[format!("gate:{g}"), format!("gate {g}"), g])
}

fn lookup_tip_setting_owner(owners: &BTreeMap<String, String>, gate_num: &str, tid: &str) -> Option<String> {
    let g = gate_num.trim().to_ascii_lowercase();
    let tip_lc = tid.trim().to_ascii_lowercase();
    if !tip_lc.is_empty() {
        if let Some(seat) = lookup_owner_candidates(
            owners,
            &[format!("gate:{g}:tip:{tip_lc}:rested-owner"), format!("gate:{g}:tip:{tip_lc}")],
        ) {
            return Some(seat);
        }
        let prefix = format!("gate:{g}:tip:");
        for (k, seat) in owners {
            let Some(rest) = k.strip_prefix(&prefix) else { continue };
            let cand = rest.strip_suffix(":rested-owner").unwrap_or(rest);
            if cand.len() >= 7 && (tip_lc.starts_with(cand) || cand.starts_with(&tip_lc)) {
                return Some(seat.clone());
            }
        }
    }
    lookup_gate_setting_owner(owners, gate_num)
}

fn item_owner_is_recorded(v: &Value) -> bool {
    v.get("owner_source").and_then(Value::as_str) == Some(BOARD_OWNERS_SETTING)
}

fn resolve_finding_owner(
    item: &Value,
    setting_owner: Option<String>,
    inherited: Option<(&str, bool, bool)>,
    is_rested: &dyn Fn(&str) -> Option<bool>,
) -> (Option<String>, bool, bool) {
    let item_owner = opt_board_owner(item);
    if let Some(seat) = setting_owner {
        let same = item_owner.as_deref() == Some(seat.as_str());
        let rested = (same && is_marked_rested(item)) || is_rested(&seat) == Some(true);
        return (Some(seat), rested, true);
    }
    if let Some(seat) = item_owner {
        let recorded = item_owner_is_recorded(item);
        let rested = is_marked_rested(item) || is_rested(&seat) == Some(true);
        return (Some(seat), rested, recorded);
    }
    if let Some((inh_owner, inh_rested, inh_recorded)) = inherited {
        let rested = inh_rested || is_marked_rested(item) || is_rested(inh_owner) == Some(true);
        return (Some(inh_owner.to_string()), rested, inh_recorded);
    }
    (None, false, false)
}

fn normalize_board_owner(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim().trim_start_matches('@');
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("unowned")
        || trimmed.eq_ignore_ascii_case("null")
        || trimmed == "?"
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn opt_board_owner(v: &Value) -> Option<String> {
    normalize_board_owner(v.get("owner").and_then(Value::as_str))
}

fn is_marked_rested(v: &Value) -> bool {
    if v.get("rested").and_then(Value::as_bool) == Some(true)
        || v.get("owner_rested").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    for key in ["state", "status", "verdict"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            if s.eq_ignore_ascii_case("rested") || s.eq_ignore_ascii_case("rested-owner") {
                return true;
            }
        }
    }
    false
}

fn bad_verdict_of(v: &Value) -> Option<&'static str> {
    for key in ["verdict", "status", "state"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            let up = s.trim().to_ascii_uppercase();
            if up == "FAIL" {
                return Some("FAIL");
            }
            if up == "DISAGREE" {
                return Some("DISAGREE");
            }
            if up == "UNKNOWN" {
                return Some("UNKNOWN");
            }
        }
    }
    None
}

fn board_why_snippet(v: &Value) -> String {
    for key in ["why", "detail", "summary", "reason"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            let t = s.trim();
            if !t.is_empty() {
                return t.chars().take(160).collect();
            }
        }
    }
    String::new()
}

fn push_finding(out: &mut Vec<BoardFinding>, seen: &mut BTreeSet<String>, f: BoardFinding) {
    if seen.insert(f.id.clone()) {
        out.push(f);
    }
}

#[allow(clippy::too_many_arguments)]
fn push_generic_lines(
    items: &[Value],
    prefix: &str,
    default_owner: Option<&str>,
    default_owner_rested: bool,
    default_owner_recorded: bool,
    owners: &BTreeMap<String, String>,
    is_rested: &dyn Fn(&str) -> Option<bool>,
    out: &mut Vec<BoardFinding>,
    seen: &mut BTreeSet<String>,
) {
    for (idx, item) in items.iter().enumerate() {
        let Some(obj) = item.as_object() else { continue };
        let label = obj
            .get("id")
            .or_else(|| obj.get("name"))
            .or_else(|| obj.get("label"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("line-{idx}"));
        let slug = board_owner_slug(&label);
        let why = board_why_snippet(item);
        let inherited = default_owner.map(|o| (o, default_owner_rested, default_owner_recorded));
        if let Some(kind) = bad_verdict_of(item) {
            let finding_id = format!("{prefix}:{label}:{kind}");
            let setting_owner = lookup_owner_candidates(
                owners,
                &[
                    finding_id.clone(),
                    format!("{prefix}:{label}"),
                    format!("{prefix}:{slug}"),
                    label.clone(),
                    slug,
                ],
            );
            let (owner, owner_rested, owner_recorded) =
                resolve_finding_owner(item, setting_owner, inherited, is_rested);
            let summary = if why.is_empty() {
                format!("{prefix} {label} {kind}")
            } else {
                format!("{prefix} {label} {kind}: {why}")
            };
            push_finding(
                out,
                seen,
                BoardFinding {
                    id: finding_id,
                    kind: kind.to_string(),
                    owner,
                    owner_rested,
                    owner_recorded,
                    summary,
                },
            );
        } else {
            let finding_id = format!("{prefix}:{label}:rested-owner");
            let setting_owner = lookup_owner_candidates(
                owners,
                &[
                    finding_id.clone(),
                    format!("{prefix}:{label}"),
                    format!("{prefix}:{slug}"),
                    label.clone(),
                    slug,
                ],
            );
            let (owner, owner_rested, owner_recorded) =
                resolve_finding_owner(item, setting_owner, inherited, is_rested);
            if owner_rested {
                if let Some(own) = owner {
                    push_finding(
                        out,
                        seen,
                        BoardFinding {
                            id: finding_id,
                            kind: "RESTED-OWNER".into(),
                            owner: Some(own.clone()),
                            owner_rested: true,
                            owner_recorded,
                            summary: format!("{prefix} {label} owner {own} is rested"),
                        },
                    );
                }
            }
        }
    }
}

/// Extract all `FAIL`, `DISAGREE`, `UNKNOWN`, and rested-owner findings from the board digest
/// (accepts either the `/progress?format=json` `{data: ...}` envelope or the unwrapped board object),
/// applying recorded board-line owners from `incidents.board_owners` (and any `board_owners.owners`
/// table carried by `/progress?format=json`).
pub fn extract_board_findings(
    raw_doc: &Value,
    is_rested: &dyn Fn(&str) -> Option<bool>,
    setting_owners: &BTreeMap<String, String>,
) -> Vec<BoardFinding> {
    let board = raw_doc.get("data").filter(|v| v.is_object()).unwrap_or(raw_doc);
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let Some(root) = board.as_object() else {
        return out;
    };
    let owners = merge_board_owners(board, setting_owners);

    // 1. Instrument section (row-count DISAGREE, per-duty DISAGREE, manifest UNKNOWN, archive_parity, lines).
    if let Some(inst) = root.get("instrument") {
        let inst_setting = lookup_owner_candidates(&owners, &["section:instrument".into(), "instrument".into()]);
        let (inst_owner, inst_rested, inst_recorded) =
            resolve_finding_owner(inst, inst_setting, None, is_rested);
        let inst_inh = inst_owner.as_deref().map(|o| (o, inst_rested, inst_recorded));
        if let Some(kind) = bad_verdict_of(inst) {
            let fid = format!("instrument:{kind}");
            let spec_setting = lookup_owner_candidates(&owners, std::slice::from_ref(&fid));
            let (owner, owner_rested, owner_recorded) = if spec_setting.is_some() {
                resolve_finding_owner(inst, spec_setting, inst_inh, is_rested)
            } else {
                (inst_owner.clone(), inst_rested, inst_recorded)
            };
            let why = board_why_snippet(inst);
            let summary = if why.is_empty() {
                format!("instrument {kind}")
            } else {
                format!("instrument {kind}: {why}")
            };
            push_finding(
                &mut out,
                &mut seen,
                BoardFinding {
                    id: fid,
                    kind: kind.to_string(),
                    owner,
                    owner_rested,
                    owner_recorded,
                    summary,
                },
            );
        } else if let Some(obj) = inst.as_object() {
            if obj.get("agree").and_then(Value::as_bool) == Some(false) {
                let fid = "instrument:row-count-disagree".to_string();
                let spec_setting = lookup_owner_candidates(&owners, std::slice::from_ref(&fid));
                let (owner, owner_rested, owner_recorded) = if spec_setting.is_some() {
                    resolve_finding_owner(inst, spec_setting, inst_inh, is_rested)
                } else {
                    (inst_owner.clone(), inst_rested, inst_recorded)
                };
                let parsed = obj.get("rows_parsed").and_then(Value::as_u64);
                let total = obj.get("manifest_total_rows").and_then(Value::as_u64);
                let summary = match (parsed, total) {
                    (Some(p), Some(t)) => {
                        format!("instrument row count DISAGREE (rows_parsed={p}, manifest_total_rows={t})")
                    }
                    _ => "instrument row count DISAGREE".to_string(),
                };
                push_finding(
                    &mut out,
                    &mut seen,
                    BoardFinding {
                        id: fid,
                        kind: "DISAGREE".into(),
                        owner,
                        owner_rested,
                        owner_recorded,
                        summary,
                    },
                );
            }
            if obj.get("per_duty_agree").and_then(Value::as_bool) == Some(false) {
                let fid = "instrument:per-duty-disagree".to_string();
                let spec_setting = lookup_owner_candidates(&owners, std::slice::from_ref(&fid));
                let (owner, owner_rested, owner_recorded) = if spec_setting.is_some() {
                    resolve_finding_owner(inst, spec_setting, inst_inh, is_rested)
                } else {
                    (inst_owner.clone(), inst_rested, inst_recorded)
                };
                push_finding(
                    &mut out,
                    &mut seen,
                    BoardFinding {
                        id: fid,
                        kind: "DISAGREE".into(),
                        owner,
                        owner_rested,
                        owner_recorded,
                        summary: "instrument per-duty counts DISAGREE".into(),
                    },
                );
            }
            if let Some(why) = obj
                .get("manifest_why")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let fid = "instrument:manifest-unknown".to_string();
                let spec_setting = lookup_owner_candidates(&owners, std::slice::from_ref(&fid));
                let (owner, owner_rested, owner_recorded) = if spec_setting.is_some() {
                    resolve_finding_owner(inst, spec_setting, inst_inh, is_rested)
                } else {
                    (inst_owner.clone(), inst_rested, inst_recorded)
                };
                push_finding(
                    &mut out,
                    &mut seen,
                    BoardFinding {
                        id: fid,
                        kind: "UNKNOWN".into(),
                        owner,
                        owner_rested,
                        owner_recorded,
                        summary: format!("instrument manifest UNKNOWN: {}", why.chars().take(160).collect::<String>()),
                    },
                );
            }
            if let Some(ap) = obj.get("archive_parity").and_then(Value::as_object) {
                for (k, entry) in ap {
                    if let Some(kind) = bad_verdict_of(entry) {
                        let fid = format!("instrument:archive_parity:{k}:{kind}");
                        let spec_setting = lookup_owner_candidates(
                            &owners,
                            &[fid.clone(), format!("instrument:archive_parity:{k}")],
                        );
                        let (e_owner, e_rested, e_recorded) =
                            resolve_finding_owner(entry, spec_setting, inst_inh, is_rested);
                        let why = board_why_snippet(entry);
                        let summary = if why.is_empty() {
                            format!("instrument archive_parity.{k} {kind}")
                        } else {
                            format!("instrument archive_parity.{k} {kind}: {why}")
                        };
                        push_finding(
                            &mut out,
                            &mut seen,
                            BoardFinding {
                                id: fid,
                                kind: kind.to_string(),
                                owner: e_owner,
                                owner_rested: e_rested,
                                owner_recorded: e_recorded,
                                summary,
                            },
                        );
                    }
                }
            }
            for arr_key in ["lines", "checks"] {
                if let Some(arr) = obj.get(arr_key).and_then(Value::as_array) {
                    push_generic_lines(
                        arr,
                        "instrument",
                        inst_owner.as_deref(),
                        inst_rested,
                        inst_recorded,
                        &owners,
                        is_rested,
                        &mut out,
                        &mut seen,
                    );
                }
            }
        }
    }

    // 2. Gates section: gate verdicts, failing/UNKNOWN-verdict readings, and rested tip owners.
    if let Some(gates) = root.get("gates") {
        if let Some(kind) = bad_verdict_of(gates) {
            let why = board_why_snippet(gates);
            let fid = format!("gates:{kind}");
            let setting_owner = lookup_owner_candidates(&owners, &[fid.clone(), "gates".into()]);
            let (owner, owner_rested, owner_recorded) =
                resolve_finding_owner(gates, setting_owner, None, is_rested);
            push_finding(
                &mut out,
                &mut seen,
                BoardFinding {
                    id: fid,
                    kind: kind.to_string(),
                    owner,
                    owner_rested,
                    owner_recorded,
                    summary: if why.is_empty() {
                        format!("gates {kind}")
                    } else {
                        format!("gates {kind}: {why}")
                    },
                },
            );
        } else if let Some(rows) = gates.get("rows").and_then(Value::as_array) {
            for (idx, row) in rows.iter().enumerate() {
                let gate_num = row
                    .get("gate")
                    .and_then(|v| v.as_u64().map(|n| n.to_string()).or_else(|| v.as_str().map(str::to_owned)))
                    .unwrap_or_else(|| format!("{idx}"));
                let gate_name = row.get("name").and_then(Value::as_str).unwrap_or("gate");
                let gate_setting = lookup_gate_setting_owner(&owners, &gate_num);
                let (gate_owner, gate_owner_rested, gate_owner_recorded) =
                    resolve_finding_owner(row, gate_setting, None, is_rested);
                let gate_inh = gate_owner
                    .as_deref()
                    .map(|o| (o, gate_owner_rested, gate_owner_recorded));
                if let Some(kind) = bad_verdict_of(row) {
                    let fid = format!("gate:{gate_num}:{kind}");
                    let spec_setting = lookup_owner_candidates(&owners, std::slice::from_ref(&fid));
                    let (owner, owner_rested, owner_recorded) = if spec_setting.is_some() {
                        resolve_finding_owner(row, spec_setting, gate_inh, is_rested)
                    } else {
                        (gate_owner.clone(), gate_owner_rested, gate_owner_recorded)
                    };
                    let why = board_why_snippet(row);
                    let summary = if why.is_empty() {
                        format!("gate {gate_num} ({gate_name}) {kind}")
                    } else {
                        format!("gate {gate_num} ({gate_name}) {kind}: {why}")
                    };
                    push_finding(
                        &mut out,
                        &mut seen,
                        BoardFinding {
                            id: fid,
                            kind: kind.to_string(),
                            owner,
                            owner_rested,
                            owner_recorded,
                            summary,
                        },
                    );
                }
                if let Some(readings) = row.get("readings").and_then(Value::as_array) {
                    for (ridx, rd) in readings.iter().enumerate() {
                        let rd_kind = if rd.get("ok").and_then(Value::as_bool) == Some(false) {
                            Some("FAIL")
                        } else {
                            bad_verdict_of(rd)
                        };
                        let Some(kind) = rd_kind else { continue };
                        let label = rd
                            .get("label")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("reading-{ridx}"));
                        let slug = board_owner_slug(&label);
                        let fid = format!("gate:{gate_num}:reading:{label}:{kind}");
                        let rd_setting = lookup_owner_candidates(
                            &owners,
                            &[
                                fid.clone(),
                                format!("gate:{gate_num}:reading:{label}"),
                                format!("gate:{gate_num}:reading:{slug}"),
                                format!("gate:{gate_num}:{slug}"),
                            ],
                        );
                        let (owner, owner_rested, owner_recorded) =
                            resolve_finding_owner(rd, rd_setting, gate_inh, is_rested);
                        let why = board_why_snippet(rd);
                        let val = rd
                            .get("value")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|s| s.chars().take(120).collect::<String>());
                        let detail = if !why.is_empty() {
                            why
                        } else {
                            val.unwrap_or_default()
                        };
                        let summary = if detail.is_empty() {
                            format!("gate {gate_num} reading {label} {kind}")
                        } else {
                            format!("gate {gate_num} reading {label} {kind}: {detail}")
                        };
                        push_finding(
                            &mut out,
                            &mut seen,
                            BoardFinding {
                                id: fid,
                                kind: kind.to_string(),
                                owner,
                                owner_rested,
                                owner_recorded,
                                summary,
                            },
                        );
                    }
                }
                if let Some(tips) = row.get("tips").and_then(Value::as_object) {
                    for bucket in ["on_lane", "unread"] {
                        for (tidx, tip) in tips
                            .get(bucket)
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .enumerate()
                        {
                            let tip_ref = tip
                                .get("tip")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim();
                            let tid = if tip_ref.is_empty() {
                                format!("{bucket}-{tidx}")
                            } else {
                                tip_ref.to_string()
                            };
                            let tip_setting = lookup_tip_setting_owner(&owners, &gate_num, &tid);
                            let (owner_opt, rested, owner_recorded) =
                                resolve_finding_owner(tip, tip_setting, gate_inh, is_rested);
                            let Some(owner) = owner_opt else { continue };
                            if rested {
                                push_finding(
                                    &mut out,
                                    &mut seen,
                                    BoardFinding {
                                        id: format!("gate:{gate_num}:tip:{tid}:rested-owner"),
                                        kind: "RESTED-OWNER".into(),
                                        owner: Some(owner.clone()),
                                        owner_rested: true,
                                        owner_recorded,
                                        summary: format!(
                                            "gate {gate_num} tip {tid} owner {owner} is rested"
                                        ),
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. Duties section (either inline `board.duties` or `<board.config.repo>/checks/budgets.json`).
    let budgets_duties: Option<Vec<Value>> = if root.get("duties").and_then(Value::as_array).is_some() {
        None
    } else {
        root.get("config")
            .and_then(|c| c.get("repo"))
            .and_then(Value::as_str)
            .map(Path::new)
            .filter(|p| !p.as_os_str().is_empty())
            .and_then(load_budgets_duties_cached)
    };
    let duties_slice: &[Value] = root
        .get("duties")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .or(budgets_duties.as_deref())
        .unwrap_or(&[]);
    for (idx, duty) in duties_slice.iter().enumerate() {
        let num = duty
            .get("duty")
            .and_then(|v| v.as_u64().map(|n| n.to_string()).or_else(|| v.as_str().map(str::to_owned)))
            .unwrap_or_else(|| format!("{idx}"));
        let duty_setting = lookup_owner_candidates(
            &owners,
            &[format!("duty:{num}:rested-owner"), format!("duty:{num}")],
        );
        let (owner_opt, base_rested, owner_recorded) =
            resolve_finding_owner(duty, duty_setting.clone(), None, is_rested);
        let Some(owner) = owner_opt else { continue };
        let same_as_duty = opt_board_owner(duty).as_deref() == Some(owner.as_str());
        let rested = base_rested || (same_as_duty && duty.get("seat").is_some_and(is_marked_rested));
        if rested {
            let krate = duty.get("crate").and_then(Value::as_str).unwrap_or("duty");
            push_finding(
                &mut out,
                &mut seen,
                BoardFinding {
                    id: format!("duty:{num}:rested-owner"),
                    kind: "RESTED-OWNER".into(),
                    owner: Some(owner.clone()),
                    owner_rested: true,
                    owner_recorded,
                    summary: format!("duty {num} ({krate}) owner {owner} is rested"),
                },
            );
        }
    }

    // 4. Other top-level sections with FAIL / DISAGREE / UNKNOWN verdict/state/status.
    const HANDLED_OR_META: &[&str] = &[
        "at",
        "at_epoch",
        "board_owners",
        "config",
        "duties",
        "findings",
        "gates",
        "git",
        "instrument",
        "lines",
        "main",
        "other_duties",
        "schema",
    ];
    for (key, val) in root {
        if HANDLED_OR_META.contains(&key.as_str()) || !val.is_object() {
            continue;
        }
        let slug = board_owner_slug(key);
        let sec_setting = lookup_owner_candidates(
            &owners,
            &[
                format!("section:{key}"),
                key.clone(),
                format!("section:{slug}"),
                slug,
            ],
        )
        .or_else(|| section_linked_gate(key).and_then(|gn| lookup_gate_setting_owner(&owners, gn)));
        if let Some(kind) = bad_verdict_of(val) {
            let fid = format!("section:{key}:{kind}");
            let full_setting = lookup_owner_candidates(&owners, std::slice::from_ref(&fid)).or(sec_setting);
            let (owner, owner_rested, owner_recorded) =
                resolve_finding_owner(val, full_setting, None, is_rested);
            let why = board_why_snippet(val);
            let summary = if why.is_empty() {
                format!("{key} {kind}")
            } else {
                format!("{key} {kind}: {why}")
            };
            push_finding(
                &mut out,
                &mut seen,
                BoardFinding {
                    id: fid,
                    kind: kind.to_string(),
                    owner,
                    owner_rested,
                    owner_recorded,
                    summary,
                },
            );
        } else {
            let (owner, owner_rested, owner_recorded) =
                resolve_finding_owner(val, sec_setting, None, is_rested);
            if owner_rested {
                if let Some(own) = owner {
                    push_finding(
                        &mut out,
                        &mut seen,
                        BoardFinding {
                            id: format!("section:{key}:rested-owner"),
                            kind: "RESTED-OWNER".into(),
                            owner: Some(own.clone()),
                            owner_rested: true,
                            owner_recorded,
                            summary: format!("{key} owner {own} is rested"),
                        },
                    );
                }
            }
        }
    }

    // 5. Optional generic `lines` / `findings` arrays on the board root.
    for arr_key in ["lines", "findings"] {
        if let Some(arr) = root.get(arr_key).and_then(Value::as_array) {
            push_generic_lines(arr, "board", None, false, false, &owners, is_rested, &mut out, &mut seen);
        }
    }

    out
}

#[cfg(test)]
mod timer_census_limit_tests {
    use super::*;
    use crate::incidents::Status;
    use serde_json::json;

    #[test]
    fn health_timer_settings_control_limits_and_enforce_bounds() {
        let defaults = TimerCensusLimits::from_settings(&crate::settings::Settings::default());
        assert_eq!(defaults.max_units, 4096);
        assert_eq!(defaults.output_max_bytes, 1_048_576);
        assert_eq!(defaults.read_timeout, Duration::from_secs(10));

        let mut ov = serde_json::Map::new();
        ov.insert("health.timer_max_units".into(), json!(2));
        ov.insert("health.timer_output_max_bytes".into(), json!(90));
        ov.insert("health.timer_read_timeout_s".into(), json!(2.5));
        let custom = TimerCensusLimits::from_settings(&crate::settings::Settings::with(ov));
        assert_eq!(custom.max_units, 2);
        assert_eq!(custom.output_max_bytes, 90);
        assert_eq!(custom.read_timeout, Duration::from_millis(2500));

        let two_units = b"Id=a.service\nSubState=running\nNRestarts=0\n\nId=b.service\nSubState=running\nNRestarts=0\n";
        let mut prev = BTreeMap::new();
        let ok = parse_service_restart_loop_output(two_units, &mut prev, 3, custom);
        assert_eq!(ok.status, Status::Green, "{ok:?}");

        // Exceeding health.timer_output_max_bytes reads UNKNOWN, never GREEN.
        let mut small_bytes = custom;
        small_bytes.output_max_bytes = 20;
        let oversize = parse_service_restart_loop_output(two_units, &mut prev, 3, small_bytes);
        assert_eq!(oversize.status, Status::Unknown, "{oversize:?}");
        assert!(oversize.detail.contains("health.timer_output_max_bytes"), "{oversize:?}");

        // Exceeding health.timer_max_units refuses coverage as UNKNOWN.
        let three_units = b"Id=a.service\nSubState=running\nNRestarts=0\n\nId=b.service\nSubState=running\nNRestarts=0\n\nId=c.service\nSubState=running\nNRestarts=0\n";
        let mut wide_bytes = custom;
        wide_bytes.output_max_bytes = 4096;
        let over_units = parse_service_restart_loop_output(three_units, &mut prev, 3, wide_bytes);
        assert_eq!(over_units.status, Status::Unknown, "{over_units:?}");
        assert!(over_units.detail.contains("health.timer_max_units"), "{over_units:?}");

        // probe_timer_failed_live also refuses coverage when live_units exceeds health.timer_max_units.
        let mut units = BTreeMap::new();
        for i in 0..3 {
            units.insert(format!("u{i}.timer"), ("loaded".into(), "active".into(), "waiting".into()));
        }
        let res = probe_timer_failed_live(
            Path::new("/nonexistent"),
            &crate::settings::Settings::default(),
            0.0,
            custom,
            &Ok(units),
        );
        assert_eq!(res.status, Status::Unknown, "{res:?}");
        assert!(res.detail.contains("health.timer_max_units"), "{res:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scan_hog_tool_children_cgroup_slice_matches_proc_fallback_and_skips_empty_slices() {
        let root = std::env::temp_dir().join(format!(
            "fleet-hog-slice-parity-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let proc_root = root.join("proc");
        let slice_root = root.join("cgroup").join("agents.slice");
        fs::create_dir_all(&proc_root).unwrap();
        fs::create_dir_all(&slice_root).unwrap();
        fs::write(proc_root.join("uptime"), "5000.00 1.00\n").unwrap();

        let plant_proc = |pid: u32, ppid: u32, comm: &str, unit: &str| {
            let dir = proc_root.join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
            fs::write(dir.join("cgroup"), format!("0::/user.slice/{unit}\n")).unwrap();
            fs::write(
                dir.join("stat"),
                format!("{pid} ({comm}) R {ppid} 0 0 0 0 0 0 0 0 0 400000 0 0 0 0 0 0 0 0\n"),
            )
            .unwrap();
        };

        // Outside agents.slice (should be ignored by both paths)
        plant_proc(700, 1, "systemd", "init.scope");
        plant_proc(701, 700, "outside", "app.slice/other.scope");

        // Empty interior slice leaf (nlink == 2) + populated seat scope + .service unit + non-adopted child
        let empty_slice = slice_root.join("agents-pid999.slice");
        let seat_scope = slice_root.join("agents-lead.slice").join("seat.scope");
        let svc_dir = slice_root.join("forward.service");
        fs::create_dir_all(&empty_slice).unwrap();
        fs::create_dir_all(&seat_scope).unwrap();
        fs::create_dir_all(&svc_dir).unwrap();

        plant_proc(801, 700, "node (worker)", "agents.slice/agents-lead.slice/seat.scope");
        plant_proc(802, 700, "ssh", "agents.slice/forward.service");
        plant_proc(803, 801, "cargo", "agents.slice/agents-lead.slice/seat.scope");
        fs::write(seat_scope.join("cgroup.procs"), "801\n803\n").unwrap();
        fs::write(svc_dir.join("cgroup.procs"), "802\n").unwrap();

        let via_proc = scan_hog_tool_children_with_slice(&proc_root, None, false).unwrap();
        let via_cg2 =
            scan_hog_tool_children_with_slice(&proc_root, Some(&slice_root), true).unwrap();
        let via_non_cg2 =
            scan_hog_tool_children_with_slice(&proc_root, Some(&slice_root), false).unwrap();

        assert_eq!(via_cg2.len(), 1);
        assert_eq!(via_cg2[0].pid, 801);
        assert_eq!(via_cg2[0].label, "node (worker)");
        assert_eq!(via_cg2[0].cpu_pct.round(), 80.0);
        assert_eq!(via_proc.len(), via_cg2.len());
        assert_eq!(via_proc[0].pid, via_cg2[0].pid);
        assert_eq!(via_proc[0].label, via_cg2[0].label);
        assert_eq!(via_non_cg2[0].pid, via_cg2[0].pid);

        // Slice with only a .service process still counts as seen (clean, not Err).
        fs::write(seat_scope.join("cgroup.procs"), "").unwrap();
        let svc_only =
            scan_hog_tool_children_with_slice(&proc_root, Some(&slice_root), true).unwrap();
        assert!(svc_only.is_empty());

        // Empty slice fails closed as "not read".
        fs::write(svc_dir.join("cgroup.procs"), "").unwrap();
        let err = scan_hog_tool_children_with_slice(&proc_root, Some(&slice_root), true)
            .expect_err("empty slice must fail closed");
        assert!(err.starts_with("not read"), "{err}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pause_registry_load_serves_overdue_and_active_keys_without_reread() {
        let root = std::env::temp_dir().join(format!(
            "fleet-pause-single-read-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let pauses = root.join("pauses.jsonl");
        fs::write(
            &pauses,
            concat!(
                "{\"op\":\"add\",\"item\":\"alpha.timer\",\"due\":1500}\n",
                "{\"op\":\"add\",\"item\":\"beta.timer\",\"due\":2500}\n",
                "{\"op\":\"add\",\"item\":\"gamma.timer\",\"due\":1200}\n",
                "{\"op\":\"resume\",\"item\":\"gamma.timer\"}\n",
            ),
        )
        .unwrap();

        let loaded = load_pause_registry(&pauses);
        let active = active_pause_keys_from_loaded(&loaded, 2000.0);
        assert_eq!(active, BTreeSet::from(["beta".to_string()]));

        let reading = evaluate_paused_past_due(&loaded, 2000.0, None, &BTreeSet::new());
        assert_eq!(reading.status, Status::Red);
        assert!(reading.detail.contains("alpha overdue"), "{reading:?}");

        let absent = load_pause_registry(&root.join("missing.jsonl"));
        assert!(active_pause_keys_from_loaded(&absent, 2000.0).is_empty());
        assert_eq!(
            evaluate_paused_past_due(&absent, 2000.0, None, &BTreeSet::new()).status,
            Status::Unknown
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn warm_read_sees_nested_record_and_keeps_legacy_fallback() {
        let root = std::env::temp_dir().join(format!("fleet-inc-nested-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let nested = root.join("seats/bravo");
        let front = root.join("fleetd-front/seats");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&front).unwrap();
        fs::write(front.join("alpha.json"), "{").unwrap();
        fs::write(root.join("seats/alpha.json"), r#"{"seat":"alpha"}"#).unwrap();
        let read = || discover_active_seat_records(&root, None).unwrap().into_keys().collect::<Vec<_>>();
        let before = read();
        fs::write(nested.join("record.json"), r#"{"seat":"bravo"}"#).unwrap();
        assert_eq!(before, ["alpha"]);
        assert_eq!(read(), ["alpha", "bravo"]);
        // A valid inactive front record, unlike a malformed one, overrides the legacy record.
        fs::write(front.join("alpha.json"), r#"{"seat":"alpha","retired":true}"#).unwrap();
        assert_eq!(read(), ["bravo"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn incidents_caches_hit_invalidate_on_change_and_register_with_heap() {
        let root = std::env::temp_dir().join(format!(
            "fleet-inc-caches-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let front_seats = root.join("fleetd-front/seats");
        fs::create_dir_all(&front_seats).unwrap();
        fs::write(
            front_seats.join("seat-alpha.json"),
            r#"{"seat":"seat-alpha","project":"fleet","state":"active"}"#,
        )
        .unwrap();

        let first = discover_active_seat_records(&root, Some(&root.join("fleetd-front"))).unwrap();
        assert!(first.contains_key("seat-alpha"));
        let second = discover_active_seat_records(&root, Some(&root.join("fleetd-front"))).unwrap();
        assert_eq!(first, second);

        // Adding a new seat file must immediately invalidate and surface it fail-closed.
        fs::write(
            front_seats.join("seat-beta.json"),
            r#"{"seat":"seat-beta","project":"fleet","state":"active"}"#,
        )
        .unwrap();
        let third = discover_active_seat_records(&root, Some(&root.join("fleetd-front"))).unwrap();
        assert!(third.contains_key("seat-beta"), "new seat file must invalidate cache: {third:?}");

        // Exercise release_units_cache & budgets_duties_cache hit + invalidation.
        let rel = root.join("release");
        fs::create_dir_all(rel.join("scripts")).unwrap();
        fs::write(rel.join("routes.json"), r#"{"timers":{"a":{"unit":"fleet-a"}}}"#).unwrap();
        fs::write(
            rel.join("scripts/unit_duties.json"),
            r#"{"units":{"old":{"owner":"DROPPED","kinds":["timer"]}}}"#,
        )
        .unwrap();
        let (t1, d1) = load_release_units_cached(&rel);
        assert_eq!(t1, vec!["fleet-a.timer"]);
        assert!(d1.contains("old.timer"));
        fs::write(rel.join("routes.json"), r#"{"timers":{"b":{"unit":"fleet-b"}}}"#).unwrap();
        let (t2, _) = load_release_units_cached(&rel);
        assert_eq!(t2, vec!["fleet-b.timer"], "updated routes.json must invalidate cache");

        let repo = root.join("repo");
        fs::create_dir_all(repo.join("checks")).unwrap();
        fs::write(repo.join("checks/budgets.json"), r#"{"duties":[{"duty":1}]}"#).unwrap();
        assert_eq!(load_budgets_duties_cached(&repo).unwrap().len(), 1);
        fs::write(repo.join("checks/budgets.json"), r#"{"duties":[{"duty":1},{"duty":2}]}"#).unwrap();
        assert_eq!(load_budgets_duties_cached(&repo).unwrap().len(), 2);

        // Verify all three bounded incident caches are registered with fleetd_infra::heap.
        let names: Vec<String> = fleetd_infra::heap::registered()
            .into_iter()
            .map(|r| r.owner.to_string())
            .collect();
        for want in [
            "housekeeping.incidents.active_seat_records_cache",
            "housekeeping.incidents.release_units_cache",
            "housekeeping.incidents.budgets_duties_cache",
        ] {
            assert!(
                names.iter().any(|n| n == want),
                "{want} must be registered with fleetd_infra::heap; got {names:?}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod land_flow_tests {
    use super::*;
    use crate::incidents::Status;
    use serde_json::json;

    const NOW: f64 = 1_800_000_000.0;

    fn bars() -> LandFlowBars {
        LandFlowBars {
            max_age_s: 300.0,
            oldest_bar_min: 60.0,
            landed_per_h_min: 8.0,
            train_red_max: 0.7,
        }
    }

    fn doc(now: f64, scoreboard: Value, gates: Value) -> Value {
        json!({"schema": 1, "now": now, "scoreboard": scoreboard, "gates": gates})
    }

    #[test]
    fn land_flow_stale_missing_and_barred_readings() {
        // A document older than max_age_s is UNKNOWN, never quiet.
        let stale = doc(NOW - 400.0, json!({"oldest_min": 1, "depth": 0}), json!({}));
        let r = probe_land_flow(&stale, None, &bars(), NOW);
        assert_eq!(r.status, Status::Unknown, "{r:?}");
        assert!(r.detail.contains("stale"), "{r:?}");

        // No `now` and no mtime fallback is UNKNOWN too.
        let no_ts = json!({"scoreboard": {"oldest_min": 1}});
        let r = probe_land_flow(&no_ts, None, &bars(), NOW);
        assert_eq!(r.status, Status::Unknown, "{r:?}");

        // Missing readings are not an empty queue or a train with zero greens.
        for partial in [
            json!({"now": NOW}),
            doc(NOW, json!({"oldest_min": 2, "depth": 3}), json!({})),
            doc(NOW, json!({"oldest_min": 0, "depth": 0}), json!({"h24": {"train": {"n": 5}}})),
            doc(NOW, json!({"oldest_min": 0, "depth": 0}), json!({"h1": {"train": {"n": 1, "green": 2}}})),
        ] {
            let r = probe_land_flow(&partial, None, &bars(), NOW);
            assert_eq!(r.status, Status::Unknown, "{partial}: {r:?}");
        }

        let stall = doc(
            NOW - 30.0,
            json!({"oldest_min": 67, "depth": 9, "h6": {"landed_per_h": 13.3}}),
            json!({"h24": {"train": {"n": 10, "green": 9}}}),
        );
        let r = probe_land_flow(&stall, None, &bars(), NOW);
        assert_eq!(r.status, Status::Red, "{r:?}");
        assert!(r.detail.starts_with("stall "), "{r:?}");
        assert_eq!(r.meta.as_ref().unwrap()["oldest_min"], json!(67.0));

        let p50 = doc(
            NOW - 30.0,
            json!({"oldest_min": 55, "depth": 7, "h6": {"landed_per_h": 5.0}}),
            json!({"h24": {"train": {"n": 10, "green": 9}}}),
        );
        let r = probe_land_flow(&p50, None, &bars(), NOW);
        assert_eq!(r.status, Status::Red, "{r:?}");
        assert!(r.detail.starts_with("p50 "), "{r:?}");

        // Train gates red share over the ceiling -> RED "eject" naming the window it read.
        // scripts/land-flow emits gates.h1 and gates.h24 today; h6 wins when present.
        let eject = doc(
            NOW - 30.0,
            json!({"oldest_min": 55, "depth": 0, "h6": {"landed_per_h": 12.0}}),
            json!({"h24": {"train": {"n": 10, "green": 2}}, "h1": {"train": {"n": 4, "green": 4}}}),
        );
        let r = probe_land_flow(&eject, None, &bars(), NOW);
        assert_eq!(r.status, Status::Red, "{r:?}");
        assert!(r.detail.starts_with("eject h24 "), "{r:?}");
        assert_eq!(r.meta.as_ref().unwrap()["train_gates_window"], json!("h24"));
        assert_eq!(r.meta.as_ref().unwrap()["train_red_share"], json!(0.8));

        let eject_h6 = doc(
            NOW - 30.0,
            json!({"oldest_min": 55, "depth": 0}),
            json!({"h6": {"train": {"n": 5, "green": 1}}, "h24": {"train": {"n": 10, "green": 10}}}),
        );
        let r = probe_land_flow(&eject_h6, None, &bars(), NOW);
        assert_eq!(r.status, Status::Red, "{r:?}");
        assert!(r.detail.starts_with("eject h6 "), "{r:?}");

        // Everything under its bar -> GREEN; depth 0 skips the landed_per_h arm entirely.
        let green = doc(
            NOW - 30.0,
            json!({"oldest_min": 55, "depth": 7, "h6": {"landed_per_h": 12.8}}),
            json!({"h24": {"train": {"n": 10, "green": 8}}}),
        );
        let r = probe_land_flow(&green, None, &bars(), NOW);
        assert_eq!(r.status, Status::Green, "{r:?}");
        assert!(r.detail.starts_with("green "), "{r:?}");

        // mtime fallback freshness: no `now` in the doc, file_age_s inside the bound reads fine.
        let no_now = json!({"scoreboard": {"oldest_min": 1, "depth": 0}});
        let r = probe_land_flow(&no_now, Some(60.0), &bars(), NOW);
        assert_eq!(r.status, Status::Green, "{r:?}");
        let r = probe_land_flow(&no_now, Some(400.0), &bars(), NOW);
        assert_eq!(r.status, Status::Unknown, "{r:?}");
    }
}
