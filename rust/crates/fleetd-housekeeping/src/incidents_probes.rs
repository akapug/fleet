//! Compact native probes and repairs for Duty 13's resident incident watch (`incidents.rs`).
//!
//! All file reads use `fleetd_infra::fs` bounded no-follow helpers; all subprocess calls use
//! `fleetd_infra::child::bounded`. Linux-specific live readers (`/proc`, `/sys`, `systemctl`)
//! compile cleanly on non-Linux hosts via `#[cfg(target_os = "linux")]` stubs.

use crate::settings::FileStamp;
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

fn path_stamp(path: &Path) -> Option<FileStamp> {
    let m = fs::symlink_metadata(path).ok()?;
    Some(FileStamp::from_meta(&m))
}

fn regular_file_stamp(path: &Path) -> Option<FileStamp> {
    let m = fs::symlink_metadata(path).ok()?;
    m.file_type().is_file().then(|| FileStamp::from_meta(&m))
}

struct CachedReleaseUnits {
    root: PathBuf,
    routes_stamp: Option<FileStamp>,
    duties_stamp: Option<FileStamp>,
    rendered_timers: Vec<String>,
    dropped_units: BTreeSet<String>,
}

static RELEASE_UNITS_CACHE: OnceLock<Mutex<Vec<CachedReleaseUnits>>> = OnceLock::new();

fn release_units_cache() -> &'static Mutex<Vec<CachedReleaseUnits>> {
    RELEASE_UNITS_CACHE.get_or_init(Default::default)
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
        fleetd_infra::filecache::hold_newest(&mut held, INCIDENT_CACHE_MAX_ENTRIES, CachedReleaseUnits {
            root: root.to_path_buf(),
            routes_stamp,
            duties_stamp,
            rendered_timers: rendered_timers.clone(),
            dropped_units: dropped_units.clone(),
        }, |a, b| a.root == b.root);
    }
    (rendered_timers, dropped_units)
}

struct CachedSeatRecords {
    key: (PathBuf, Option<PathBuf>),
    dir_stamps: Vec<(PathBuf, Option<FileStamp>)>,
    file_stamps: Vec<(PathBuf, Option<FileStamp>)>,
    records: BTreeMap<String, serde_json::Map<String, Value>>,
}

static ACTIVE_SEAT_RECORDS_CACHE: OnceLock<Mutex<Vec<CachedSeatRecords>>> = OnceLock::new();

fn active_seat_records_cache() -> &'static Mutex<Vec<CachedSeatRecords>> {
    ACTIVE_SEAT_RECORDS_CACHE.get_or_init(Default::default)
}

use fleetd_infra::fs::{read_no_follow, read_regular};
use fleetd_infra::time::UtcTimestamp;
use serde_json::Value;

use crate::incidents::{HogCandidate, LeadSample, PressureReading, ProbeReading, ProjectGrowth, QuotaRoom, RepairResult, Status};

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
fn followed_dev_ino(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let md = fs::metadata(path)?;
    Ok((md.dev(), md.ino()))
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
// writes: ~/.local/bin/agent, when it is Grok's own broken link; shipped incidents.effects_enabled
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
    if let Err(e) = std::os::unix::fs::symlink(grok_bin, &tmp) {
        return RepairResult {
            ok: false,
            detail: format!("symlink {}: {e}", tmp.display()),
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
    stamp: FileStamp,
    drifted: Vec<String>,
}

static HOOK_DRIFT_CACHE: OnceLock<Mutex<Vec<CachedHookDrift>>> = OnceLock::new();

fn hook_drift_cache() -> &'static Mutex<Vec<CachedHookDrift>> {
    HOOK_DRIFT_CACHE.get_or_init(Default::default)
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
                    fleetd_infra::filecache::hold_newest(&mut held, HOOK_DRIFT_CACHE_CAP, CachedHookDrift {
                        path: cfg,
                        stamp,
                        drifted: local_drifted.clone(),
                    }, |a, b| a.path == b.path);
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

/// What an HTTP JSON read answers when it fails: a timeout (subject to Rule 2 PSI pressure gating) apart from the rest.
enum HttpJsonError {
    InvalidAddr(String),
    Timeout(String),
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

/// Minimum byte cap for bounded HTTP JSON reads so response headers always fit.
const MIN_HTTP_JSON_CAP_BYTES: u64 = 4096;

/// Default byte cap for `probe_http_json` (4 MiB: live `/health?format=json` carries `data.ops`
/// and exceeds 1 MiB, so 1 MiB silently truncated valid 200 OK health responses into false RED).
pub(crate) const DEFAULT_HTTP_JSON_MAX_BYTES: u64 = 4 * MIB;

/// Bounded HTTP/1.1 JSON GET probe over TCP with an explicit byte cap.
/// Validates JSON syntax via `serde::de::IgnoredAny` without allocating a full `Value` DOM.
pub fn probe_http_json_bounded(
    addr: &str,
    path: &str,
    timeout: Duration,
    max_bytes: u64,
) -> ProbeReading {
    match fetch_http_json_as::<serde::de::IgnoredAny>(addr, path, timeout, max_bytes) {
        Ok(_) => ProbeReading::green(format!("{addr}{path} 200 OK")),
        Err(HttpJsonError::InvalidAddr(msg)) => ProbeReading::unknown(msg),
        Err(HttpJsonError::Timeout(msg)) => ProbeReading::red_timeout(msg),
        Err(HttpJsonError::Failed(msg)) => ProbeReading::red(msg),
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
    stamp: FileStamp,
    flagged: Option<(&'static str, String)>,
}

static BASELOAD_LOG_CACHE: OnceLock<Mutex<Vec<CachedBaseloadLog>>> = OnceLock::new();

fn baseload_log_cache() -> &'static Mutex<Vec<CachedBaseloadLog>> {
    BASELOAD_LOG_CACHE.get_or_init(Default::default)
}

/// Bounded tail probe for `baseload-switch-log` (`<state>/autoswitch.log`).
pub fn probe_baseload_switch_log(path: &Path, tail_bytes: u64) -> ProbeReading {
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
    let tail_cap = tail_bytes.clamp(256, MIB);
    let pre_stamp = FileStamp::from_meta(&md);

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
        let post_stamp = FileStamp::from_meta(&fmeta);
        if fmeta.file_type().is_file() && regular_file_stamp(path) == Some(post_stamp) {
            if let Ok(mut held) = baseload_log_cache().lock() {
                fleetd_infra::filecache::hold_newest(&mut held, BASELOAD_LOG_CACHE_CAP, CachedBaseloadLog {
                    path: path.to_path_buf(),
                    tail_cap,
                    stamp: post_stamp,
                    flagged: found.clone(),
                }, |a, b| a.path == b.path && a.tail_cap == b.tail_cap);
            }
        }
        found
    };

    if let Some((needle, last_line)) = flagged {
        return ProbeReading::red(format!("autoswitch log flagged {needle:?}: {last_line}"));
    }
    ProbeReading::green("autoswitch log clean")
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
    pub(crate) fn from_settings(_settings: &crate::settings::Settings) -> Self {
        const TIMER_MAX_UNITS: usize = 4_096;
        const TIMER_OUTPUT_MAX_BYTES: usize = 1_048_576;
        const TIMER_READ_TIMEOUT_S: f64 = 10.0;
        Self {
            max_units: TIMER_MAX_UNITS,
            output_max_bytes: TIMER_OUTPUT_MAX_BYTES,
            read_timeout: fleetd_infra::time::safe_duration_secs(TIMER_READ_TIMEOUT_S),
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
    // The shared per-window census (goal/12): one `systemctl --user is-enabled` per (unit set, byte
    // bound) per window serves every probe; every refusal still reads as the unread it always was
    // (`None`), never a different answer.
    fleetd_infra::unit_census::user_unit_is_enabled(units, output_max_bytes, timeout).ok()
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
    stamp: FileStamp,
    open: BTreeMap<String, f64>,
    malformed: usize,
}

static PAUSE_REGISTRY_CACHE: OnceLock<Mutex<Vec<CachedPauseRegistry>>> = OnceLock::new();

fn pause_registry_cache() -> &'static Mutex<Vec<CachedPauseRegistry>> {
    PAUSE_REGISTRY_CACHE.get_or_init(Default::default)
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
                fleetd_infra::filecache::hold_newest(&mut held, INCIDENT_CACHE_MAX_ENTRIES, CachedPauseRegistry {
                    path: path.to_path_buf(),
                    stamp,
                    open: open.clone(),
                    malformed,
                }, |a, b| a.path == b.path);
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

pub fn probe_quota_underburn(rooms: &[QuotaRoom], now: f64, lead_s: f64, underburn_pct: f64) -> ProbeReading {
    if rooms.is_empty() {
        return ProbeReading::unknown("no quota headroom readings available");
    }
    let threshold = 100.0 - underburn_pct;
    let mut red = Vec::new();
    let mut unread = Vec::new();
    for r in rooms {
        let Some((points, at, who)) = r.waste.as_ref() else {
            unread.push(format!("{}: waste unread", r.pool));
            continue;
        };
        let to_refill_s = at - now;
        if !(to_refill_s > 0.0 && to_refill_s <= lead_s) {
            continue;
        }
        if *points > threshold {
            red.push(format!(
                "{}: {:.1} % of {} is lost at its refill in {:.1} h",
                r.pool,
                points,
                who,
                to_refill_s / 3600.0
            ));
        }
    }
    if !red.is_empty() {
        return ProbeReading::red(red.join("; "));
    }
    if !unread.is_empty() {
        return ProbeReading::unknown(unread.join("; "));
    }
    ProbeReading::green(format!(
        "{} pool(s): none strands more than {:.0} % at a refill inside {:.1} h",
        rooms.len(),
        threshold,
        lead_s / 3600.0
    ))
}

#[derive(Clone, Debug)]
enum CachedCredMeta {
    LoginEnded,
    NoRefreshOrExp,
    Active { exp_s: f64, account: String },
}

struct CachedLoginExpiry {
    path: PathBuf,
    stamp: FileStamp,
    meta: CachedCredMeta,
}

static LOGIN_EXPIRY_CACHE: OnceLock<Mutex<Vec<CachedLoginExpiry>>> = OnceLock::new();

fn login_expiry_cache() -> &'static Mutex<Vec<CachedLoginExpiry>> {
    LOGIN_EXPIRY_CACHE.get_or_init(Default::default)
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

/// The top slices fleet's own units (`fleet-*` and `fab-*` services) run in, read from the unit files and drop-ins as they
/// are rendered in `unit_dir`: a service with no `Slice=` runs in the user manager's `app.slice`. A nested slice
/// (`a-b.slice`) reads as its top one, whose counters hold its children's.
pub fn fleet_unit_slices(unit_dir: &Path) -> std::io::Result<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for (path, body) in fleetd_infra::unit_census::blobs(unit_dir)? {
        let file = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let drop_in = path.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).filter(|n| n.ends_with(".service.d"));
        let unit = drop_in.clone().unwrap_or(file);
        if !(unit.starts_with("fleet-") || unit.starts_with("fab-")) || !(drop_in.is_some() || unit.ends_with(".service")) {
            continue;
        }
        let named = body.lines().filter_map(|l| l.trim().strip_prefix("Slice=")).map(str::trim).rfind(|s| !s.is_empty());
        match named {
            Some(slice) => {
                let top = slice.trim_end_matches(".slice").split('-').next().unwrap_or(slice);
                out.insert(format!("{top}.slice"));
            }
            None if drop_in.is_none() => {
                out.insert("app.slice".to_string());
            }
            None => {}
        }
    }
    Ok(out)
}

/// The user unit dir the release door renders into: `$FLEET_USER_UNIT_DIR`, else `~/.config/systemd/user`.
pub fn user_unit_dir() -> Option<PathBuf> {
    let env = |k: &str| fleetd_infra::fabhome::process_env(k).filter(|v| !v.is_empty());
    let home = env("HOME");
    match env("FLEET_USER_UNIT_DIR") {
        Some(dir) => Some(fleetd_infra::fabhome::absolute(&dir, home.as_deref(), None)),
        None => home.map(|h| PathBuf::from(h).join(".config/systemd/user")),
    }
}

/// `kernel-oom` over the slices the setting names and the ones fleet's units are rendered into (`rendered`), each
/// read by `read`. A kill in any slice is RED; with none, a slice whose counters do not read, or units that do not,
/// make it UNKNOWN by name; a slice the user manager has not loaded holds no process and is named as such.
pub fn probe_slice_oom(
    configured: &[String],
    rendered: Result<BTreeSet<String>, String>,
    read: &dyn Fn(&str) -> Result<Option<u64>, String>,
    prev: &mut BTreeMap<String, u64>,
) -> ProbeReading {
    let (mut names, mut unread) = (configured.iter().cloned().collect::<BTreeSet<_>>(), Vec::new());
    match rendered {
        Ok(slices) => names.extend(slices),
        Err(why) => unread.push(format!("the units' own slices ({why})")),
    }
    let (mut counts, mut unloaded) = (Vec::new(), Vec::new());
    for name in &names {
        match read(name) {
            Ok(Some(n)) => counts.push((name.as_str(), n)),
            Ok(None) => unloaded.push(name.as_str()),
            Err(why) => unread.push(format!("{name} ({why})")),
        }
    }
    let mut reading = probe_kernel_oom(&counts, prev);
    if reading.status == Status::Red {
        return reading;
    }
    if !unread.is_empty() {
        return ProbeReading::unknown(format!("not read: {}", unread.join("; ")));
    }
    if !unloaded.is_empty() {
        reading.detail.push_str(&format!("; not loaded here: {}", unloaded.join(", ")));
    }
    reading
}

/// Read Linux cgroup v2 `memory.events` (`oom_kill + oom_group_kill`) for a slice name: None when this host's manager
/// has not loaded the slice, an error when its counters do not read or there is no cgroup v2 tree to ask.
#[cfg(target_os = "linux")]
pub fn read_slice_oom_kills(slice: &str) -> Result<Option<u64>, String> {
    let uid = fleetd_infra::fs::current_uid();
    let user = PathBuf::from(format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"));
    for p in [user.join(slice).join("memory.events"), PathBuf::from(format!("/sys/fs/cgroup/{slice}/memory.events"))] {
        let bytes = match read_no_follow(&p, 4096, false) {
            Ok((bytes, _)) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", p.display())),
        };
        let text = String::from_utf8_lossy(&bytes);
        let counts: Vec<u64> = text
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter(|(k, _)| matches!(*k, "oom_kill" | "oom_group_kill"))
            .filter_map(|(_, v)| v.trim().parse().ok())
            .collect();
        if counts.is_empty() {
            return Err(format!("{} holds no oom_kill count", p.display()));
        }
        return Ok(Some(counts.iter().fold(0u64, |a, n| a.saturating_add(*n))));
    }
    if user.is_dir() { Ok(None) } else { Err(format!("no cgroup v2 tree at {}", user.display())) }
}

#[cfg(not(target_os = "linux"))]
pub fn read_slice_oom_kills(_slice: &str) -> Result<Option<u64>, String> {
    Err("no cgroups on this system".into())
}

/// Probe `dead-lead`: the lead seats that do not answer. It judges none itself; seat-health's last look says each one's why.
/// A lead that look did not read leaves the probe UNKNOWN when no other lead is dead.
pub fn probe_dead_lead(leads: &[LeadSample]) -> ProbeReading {
    if leads.is_empty() {
        return ProbeReading::unknown("not read: no lead seats registered");
    }
    let findings: Vec<String> = leads.iter().filter_map(|lead| {
        let why = lead.why_no_answer.as_ref().filter(|why| !why.is_empty())?;
        let action = match &lead.rewind_path {
            Some(p) => format!("fold relaunch from {}", p.display()),
            None => format!("fleet seat fold {} --switch --dry-run", lead.seat),
        };
        Some(format!("{} ({}) -> {action}", lead.seat, why.join(", ")))
    }).collect();
    if !findings.is_empty() {
        return ProbeReading::red(findings.join("; "));
    }
    let unread: Vec<&str> = leads.iter().filter(|l| l.why_no_answer.is_none()).map(|l| l.seat.as_str()).collect();
    if unread.is_empty() {
        ProbeReading::green(format!("{} lead seat(s) healthy", leads.len()))
    } else {
        ProbeReading::unknown(format!("not read by seat-health yet: {}", unread.join(", ")))
    }
}

/// It goes quiet by itself: the reading is recomputed every pass from the live count, so a project that ends what it
/// opened reads GREEN and its episode closes after 1800 s continuous GREEN with no hand on it.
pub fn probe_tasks_growing(growth: &[ProjectGrowth], window_s: f64, bar: usize) -> ProbeReading {
    if growth.is_empty() {
        return ProbeReading::unknown("not read: no project's task-list count was read");
    }
    let hours = window_s / 3600.0;
    let findings: Vec<String> = growth
        .iter()
        .filter(|g| g.opened > g.ended && (g.opened - g.ended) as usize > bar)
        .map(|g| {
            let lead = g.lead.as_deref().unwrap_or("no lead named");
            format!(
                "{}: opened {} and ended {} over {:.0} h (list grew by {}, {} open now), lead {}",
                g.project, g.opened, g.ended, hours, g.opened - g.ended, g.open, lead
            )
        })
        .collect();
    if !findings.is_empty() {
        return ProbeReading::red(format!("{} project task list(s) growing: {}", findings.len(), findings.join("; ")));
    }
    ProbeReading::green(format!(
        "every project's task list ended what it opened over {:.0} h ({} project(s) read)",
        hours,
        growth.len()
    ))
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

/// What makes a restart loop: `max` automatic restarts inside `window_s`, on a unit that then does not stay up for `down_s`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RestartRule {
    pub max: u64,
    pub window_s: f64,
    pub down_s: f64,
}

/// Automatic restarts inside the window before a unit is flagged as a restart loop.
const RESTART_LOOP_MAX: u64 = 5;
const RESTART_WINDOW_S: f64 = 300.0;
const RESTART_DOWN_S: f64 = 120.0;

impl RestartRule {
    pub(crate) fn from_settings(_settings: &crate::settings::Settings) -> Self {
        Self {
            max: RESTART_LOOP_MAX,
            window_s: RESTART_WINDOW_S,
            down_s: RESTART_DOWN_S,
        }
    }
}

/// One unit's earlier NRestarts readings as (epoch seconds, count), back to the newest one a window old, and since when it
/// has been restarting without staying up.
#[derive(Debug, Default)]
pub(crate) struct UnitRestarts {
    seen: Vec<(f64, u64)>,
    down_since: Option<f64>,
}

pub(crate) type RestartHistory = BTreeMap<String, UnitRestarts>;

/// Pure parser for `systemctl show --timestamp=unix` restart-loop output enforcing `health.timer_output_max_bytes`
/// and `health.timer_max_units`. NRestarts counts for the unit's whole life, so only its rise inside the window is
/// judged. A unit is up again once it has been active for a window's share per restart (window / max); a burst it comes out
/// of within `down_s` is a server's switch, not an incident.
pub(crate) fn parse_service_restart_loop_output(
    out: &[u8],
    history: &mut RestartHistory,
    rule: RestartRule,
    now: f64,
    limits: TimerCensusLimits,
) -> ProbeReading {
    if out.len() > limits.output_max_bytes {
        return ProbeReading::unknown(format!(
            "service restart census unread: output {} bytes exceeds health.timer_output_max_bytes ({})",
            out.len(),
            limits.output_max_bytes
        ));
    }
    let text = String::from_utf8_lossy(out);
    let blocks: Vec<BTreeMap<&str, &str>> = text
        .split("\n\n")
        .map(|b| b.lines().filter_map(|l| l.split_once('=')).collect::<BTreeMap<_, _>>())
        .filter(|b| b.get("Id").is_some_and(|id| !id.is_empty()))
        .collect();
    let seen_units = blocks.len();
    if seen_units > limits.max_units {
        return ProbeReading::unknown(format!(
            "service restart census refused coverage: {seen_units} units exceed health.timer_max_units ({})",
            limits.max_units
        ));
    }
    let settled_s = rule.window_s / rule.max as f64;
    // A unit that is no longer listed was stopped by somebody: nothing of it is carried to its next start.
    history.retain(|id, _| blocks.iter().any(|b| b.get("Id") == Some(&id.as_str())));
    let mut looping = Vec::new();
    for block in blocks {
        let field = |key: &str| block.get(key).copied().unwrap_or_default();
        let (id, n) = (field("Id"), field("NRestarts").parse::<u64>().unwrap_or(0));
        let UnitRestarts { seen, down_since } = history.entry(id.to_string()).or_default();
        // A count that fell was reset by a start from outside systemd's own restart: begin again.
        if seen.last().is_some_and(|&(_, last)| n < last) {
            seen.clear();
        }
        seen.push((now, n));
        let base = seen.iter().rposition(|&(at, _)| at <= now - rule.window_s).unwrap_or(0);
        seen.drain(..base);
        let risen = n.saturating_sub(seen[0].1);
        let up_since = field("ActiveEnterTimestamp").strip_prefix('@').and_then(|t| t.parse::<f64>().ok());
        let settled = field("ActiveState") == "active" && up_since.is_some_and(|at| now - at >= settled_s);
        if settled {
            *down_since = None;
        } else if risen >= rule.max {
            down_since.get_or_insert(now);
        }
        if let Some(down_s) = down_since.map(|at| now - at).filter(|s| *s >= rule.down_s) {
            looping.push(format!("{id} keeps restarting and has not stayed up for {down_s:.0}s, {} (NRestarts={n})", field("SubState")));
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
    history: &mut RestartHistory,
    rule: RestartRule,
    now: f64,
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
    let target_services: Option<Vec<String>> = live_units.map(|units| {
        units
            .iter()
            .filter(|(name, (_, active, sub))| {
                name.ends_with(".service")
                    && (matches!(
                        active.as_str(),
                        "active" | "activating" | "failed" | "reloading" | "deactivating"
                    ) || sub == "auto-restart")
            })
            .map(|(name, _)| name.clone())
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
    }
    // The shared per-window census (goal/12): one `systemctl --user show` per probe per window — narrowed
    // to the live-ish services when the unit census answered, else every service.
    const SHOW_PROPS: &str = "Id,ActiveState,SubState,NRestarts,ActiveEnterTimestamp";
    let answer = match target_services {
        Some(svcs) => {
            fleetd_infra::unit_census::user_unit_show_named(&svcs, SHOW_PROPS, limits.read_timeout)
        }
        None => fleetd_infra::unit_census::user_unit_show_all("service", SHOW_PROPS, limits.read_timeout),
    };
    let blocks = match answer {
        Ok(blocks) => blocks,
        Err(e) => return ProbeReading::unknown(format!("systemctl show failed: {e}")),
    };
    // `Id=` and `Names=` alias keys share one block: feed the parser each unit's block once.
    let mut seen = BTreeSet::new();
    let mut text = String::new();
    for block in blocks.values() {
        if seen.insert(block.as_str()) {
            text.push_str(block.trim_end());
            text.push_str("\n\n");
        }
    }
    parse_service_restart_loop_output(text.as_bytes(), history, rule, now, limits)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn probe_service_restart_loop(
    _history: &mut RestartHistory,
    _rule: RestartRule,
    _now: f64,
    _limits: TimerCensusLimits,
    _live_units: Option<&BTreeMap<String, (String, String, String)>>,
) -> ProbeReading {
    ProbeReading::unknown("not read: systemd restart-loop probe unsupported on non-Linux")
}

/// Pure evaluator for `timer-failed`: checks enabled/loaded rendered timers (skipping masked,
/// disabled, absent/retired, dropped, fenced, or actively paused timers) plus any loaded failed
/// user timer or backing `.service`, with the last thing `said` knows it printed: why it ended so.
pub fn evaluate_timer_failed(
    rendered_timers: &[String],
    dropped_units: &BTreeSet<String>,
    fenced_units: &BTreeSet<String>,
    live_units: &BTreeMap<String, (String, String, String)>,
    unit_file_states: Option<&BTreeMap<String, String>>,
    paused_keys: &BTreeSet<String>,
    said: &dyn Fn(&str) -> Option<String>,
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
    let rendered_keys: BTreeSet<String> = rendered_timers
        .iter()
        .map(|t| t.strip_suffix(".timer").unwrap_or(t).to_string())
        .collect();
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
        // A unit Fleet did not render is another team's own, and when the last thing it printed is
        // its own `fleet chat: id <id>` row it already told its own people: that is not Fleet's
        // incident. Silence is not a telling — `said` knowing nothing, or printing some other line,
        // still rings — and a unit of a rendered timer rings whatever its last line says.
        if !rendered_keys.contains(key) {
            if let Some(why) = said(unit) {
                if is_own_chat_post(&why) {
                    continue;
                }
            }
        }
        let entry = format!("{unit} failed");
        if !off.contains(&entry) {
            off.push(said(unit).map_or(entry.clone(), |why| format!("{entry}: {why}")));
        }
    }
    if !off.is_empty() {
        ProbeReading::red(format!(
            "{} timer issue(s): {}",
            off.len(),
            off.into_iter().take(8).collect::<Vec<_>>().join("; ")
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
            let pause_path = global.join(".state").join("pauses.jsonl");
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
        &|unit| last_words(unit, limits.read_timeout, limits.output_max_bytes),
    )
}

/// The last thing a unit printed is its own `fleet chat: id <id>` row — the post it made for its own
/// people — and not some other line that merely mentions one.
fn is_own_chat_post(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("fleet chat: id ") else {
        return false;
    };
    let id = rest.trim();
    id.len() >= 8 && id.chars().all(|c| c.is_ascii_hexdigit())
}

fn last_words(unit: &str, timeout: Duration, output_max_bytes: usize) -> Option<String> {
    last_words_resolved(unit, timeout, output_max_bytes, None)
}

/// [`last_words`], with `systemctl` and `journalctl` resolved from `bin` when it is `Some` (a test
/// seam: a stub stands in for the real systemd, and no process-wide `PATH` is touched); `None`
/// resolves them from `PATH` as production does. Same contract.
fn last_words_resolved(unit: &str, timeout: Duration, output_max_bytes: usize, bin: Option<&Path>) -> Option<String> {
    const LONGEST: usize = 400;
    let invocation = invocation_id_resolved(unit, timeout, output_max_bytes, bin)?;
    let mut cmd = match bin {
        Some(dir) => std::process::Command::new(dir.join("journalctl")),
        None => std::process::Command::new("journalctl"),
    };
    cmd.args(["--user", "--quiet", "--no-pager", "--output=cat", "--lines=1", &format!("_SYSTEMD_INVOCATION_ID={invocation}")]);
    let out = fleetd_infra::child::bounded(&mut cmd, None, timeout).ok()?;
    let line = String::from_utf8_lossy(out.out.get(..out.out.len().min(output_max_bytes))?).split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = line.chars().take(LONGEST).collect();
    (!cut.is_empty()).then(|| if cut.len() < line.len() { cut + "..." } else { cut })
}

/// The id of the unit's last run, from `systemctl --user show -p InvocationID UNIT`, with `systemctl`
/// resolved from `bin` when it is `Some` (a test seam).
fn invocation_id_resolved(unit: &str, timeout: Duration, output_max_bytes: usize, bin: Option<&Path>) -> Option<String> {
    let mut cmd = match bin {
        Some(dir) => std::process::Command::new(dir.join("systemctl")),
        None => std::process::Command::new("systemctl"),
    };
    cmd.args(["--user", "--quiet", "--no-pager", "show", "-p", "InvocationID", "--value", unit]);
    let out = fleetd_infra::child::bounded(&mut cmd, None, timeout).ok()?;
    let id = String::from_utf8_lossy(out.out.get(..out.out.len().min(output_max_bytes))?).trim().to_string();
    (!id.is_empty()).then_some(id)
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

pub(crate) fn fenced_legacy_units(_settings: &crate::settings::Settings) -> BTreeSet<String> {
    BTreeSet::from([
        "fab-release-follow.timer".into(),
        "fab-release-follow.service".into(),
    ])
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

/// Discover active seat records in the live register (`<state_root>/seats/*.json`,
/// `<global>/fleetd-front/seats/*.json`), validated through a bounded stat-keyed cache (zero JSON file reads when unchanged).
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
    let archive_dir = fleet_global.join(".state").join("seat-archive");

    let mut dir_stamps: Vec<(PathBuf, Option<FileStamp>)> =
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
    let mut file_stamps: Vec<(PathBuf, Option<FileStamp>)> = Vec::new();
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
            }
        }
        for (seat, rec_path) in items {
            if seen_seats.contains(&seat) {
                continue;
            }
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
        fleetd_infra::filecache::hold_newest(&mut held, INCIDENT_CACHE_MAX_ENTRIES, CachedSeatRecords {
            key: cache_key,
            dir_stamps,
            file_stamps,
            records: records.clone(),
        }, |a, b| a.key == b.key);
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

/// Real front-socket liveness handshake for Tier-3 restart gating (`web-chat-down` / `console-tailnet-down`):
/// connects to `sock_path`, completes a framed v1 `hello` + `ping` round-trip within `timeout`, and requires
/// `ok: true` on both frames. A listening-but-silent or wedged accept loop times out and returns `false`.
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
    let (major, minor) = fleetd_bones::pressure::dev_major_minor(dev);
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
    let root_is_slice = cgroup2 && fleetd_bones::pressure::is_slice_dir_name(slice.file_name());
    let mut folders = vec![(slice.to_path_buf(), root_has_subdirs, root_is_slice)];
    let mut seen: BTreeSet<u32> = BTreeSet::new();
    let mut pids: Vec<(u32, bool)> = Vec::new();
    while let Some((folder, may_have_subdirs, is_slice)) = folders.pop() {
        if may_have_subdirs {
            if let Ok(entries) = fs::read_dir(&folder) {
                for entry in entries.flatten() {
                    if entry.file_type().is_ok_and(|t| t.is_dir()) {
                        let sub_has_subdirs = entry.metadata().map(|m| m.nlink() != 2).unwrap_or(true);
                        let sub_is_slice = cgroup2 && fleetd_bones::pressure::is_slice_dir_name(Some(entry.file_name().as_os_str()));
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

pub fn front_unit(settings: &crate::settings::Settings) -> String {
    let named = settings.text("release.follow.front_unit");
    if named.trim().is_empty() {
        fleetd_infra::settings_read::fleet_default_text("release.follow.front_unit")
    } else {
        named.trim().to_owned()
    }
}

/// Bounded Tier-3 resident restart via `systemctl --user restart` on `unit`, the front unit [`front_unit`] reads.
#[cfg(target_os = "linux")]
pub fn restart_residents_systemd(unit: &str, timeout: Duration) -> Result<String, String> {
    let mut cmd = std::process::Command::new("systemctl");
    cmd.args(["--user", "restart", unit]);
    match fleetd_infra::child::bounded(&mut cmd, None, timeout) {
        Ok(o) if o.status.is_some_and(|s| s.success()) => {
            Ok(format!("restarted {unit}"))
        }
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.err);
            let msg = err.trim();
            if msg.is_empty() {
                Err(format!("systemctl --user restart {unit} failed"))
            } else {
                Err(format!("systemctl restart failed: {msg}"))
            }
        }
        Err(e) => Err(format!("systemctl restart error: {e}")),
    }
}

#[cfg(not(target_os = "linux"))]
pub fn restart_residents_systemd(_unit: &str, _timeout: Duration) -> Result<String, String> {
    Err("no repair connected: systemd user restart unsupported on this OS".into())
}

#[cfg(test)]
mod timer_census_limit_tests {
    use super::*;
    use crate::incidents::Status;
    use std::os::unix::fs::PermissionsExt;

    /// The bug that paged: services that restarted in a burst while their server was down, and were up again.
    #[test]
    fn restarts_page_only_while_the_unit_has_not_stayed_up() {
        let settings = crate::settings::Settings::default();
        let (rule, limits) = (RestartRule::from_settings(&settings), TimerCensusLimits::from_settings(&settings));
        let read = |history: &mut RestartHistory, now: f64, n: u64, up_since: f64| {
            let out = format!("Id=a.service\nActiveState=active\nSubState=running\nNRestarts={n}\nActiveEnterTimestamp=@{up_since}\n");
            parse_service_restart_loop_output(out.as_bytes(), history, rule, now, limits).status
        };
        // 306 restarts in all and a burst since the last reading, then up for 10 minutes.
        let mut recovered = RestartHistory::new();
        read(&mut recovered, 1_000.0, 51, 100.0);
        assert_eq!(read(&mut recovered, 1_300.0, 306, 700.0), Status::Green);
        // Read in the middle of its server's switch, and up again before two minutes are over.
        let mut switched = RestartHistory::new();
        read(&mut switched, 1_000.0, 0, 100.0);
        assert_eq!(read(&mut switched, 1_300.0, 19, 1_299.0), Status::Green);
        assert_eq!(read(&mut switched, 1_420.0, 19, 1_300.0), Status::Green);
        // Still starting again and again two minutes later, however far apart the readings are.
        let mut looping = RestartHistory::new();
        read(&mut looping, 1_000.0, 0, 100.0);
        read(&mut looping, 1_300.0, 5, 1_290.0);
        assert_eq!(read(&mut looping, 1_420.0, 7, 1_419.0), Status::Red);
        assert_eq!(read(&mut looping, 1_900.0, 8, 1_899.0), Status::Red);
    }

    #[test]
    fn health_timer_settings_control_limits_and_enforce_bounds() {
        let defaults = TimerCensusLimits::from_settings(&crate::settings::Settings::default());
        assert_eq!(defaults.max_units, 4096);
        assert_eq!(defaults.output_max_bytes, 1_048_576);
        assert_eq!(defaults.read_timeout, Duration::from_secs(10));

        let custom = TimerCensusLimits {
            max_units: 2,
            output_max_bytes: 90,
            read_timeout: Duration::from_millis(2500),
        };

        let two_units = b"Id=a.service\nSubState=running\nNRestarts=0\n\nId=b.service\nSubState=running\nNRestarts=0\n";
        let mut prev = BTreeMap::new();
        let rule = RestartRule::from_settings(&crate::settings::Settings::default());
        let ok = parse_service_restart_loop_output(two_units, &mut prev, rule, 0.0, custom);
        assert_eq!(ok.status, Status::Green, "{ok:?}");

        // Exceeding health.timer_output_max_bytes reads UNKNOWN, never GREEN.
        let mut small_bytes = custom;
        small_bytes.output_max_bytes = 20;
        let oversize = parse_service_restart_loop_output(two_units, &mut prev, rule, 0.0, small_bytes);
        assert_eq!(oversize.status, Status::Unknown, "{oversize:?}");
        assert!(oversize.detail.contains("health.timer_output_max_bytes"), "{oversize:?}");

        // Exceeding health.timer_max_units refuses coverage as UNKNOWN.
        let three_units = b"Id=a.service\nSubState=running\nNRestarts=0\n\nId=b.service\nSubState=running\nNRestarts=0\n\nId=c.service\nSubState=running\nNRestarts=0\n";
        let mut wide_bytes = custom;
        wide_bytes.output_max_bytes = 4096;
        let over_units = parse_service_restart_loop_output(three_units, &mut prev, rule, 0.0, wide_bytes);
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

    #[test]
    fn a_foreign_failed_timer_that_told_its_own_people_is_not_an_incident() {
        let (dropped, fenced, paused) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        // One rendered timer of Fleet's own, kept healthy, so GREEN stands for "nothing to ring".
        let rendered = vec!["fleet-keep.timer".to_string()];
        let mut unit_files = BTreeMap::new();
        unit_files.insert("fleet-keep.timer".to_string(), "enabled".to_string());
        unit_files.insert("teammate-nightly-gate.service".to_string(), "static".to_string());
        unit_files.insert("fab-release-follow.service".to_string(), "static".to_string());
        let mut live = BTreeMap::new();
        live.insert("fleet-keep.timer".to_string(), ("loaded".into(), "active".into(), "waiting".into()));
        live.insert("teammate-nightly-gate.timer".to_string(), ("loaded".into(), "waiting".into(), "elapsed".into()));
        live.insert("teammate-nightly-gate.service".to_string(), ("loaded".into(), "failed".into(), "failed".into()));
        let run = |said: &dyn Fn(&str) -> Option<String>| {
            evaluate_timer_failed(&rendered, &dropped, &fenced, &live, Some(&unit_files), &paused, said)
        };
        // Told its own people: the last line is its own `fleet chat: id` post.
        let told = run(&|u| (u == "teammate-nightly-gate.service").then(|| "fleet chat: id 762d529c791a".to_string()));
        assert_eq!(told.status, Status::Green, "a foreign unit that posted its own chat row is not an incident: {told:?}");
        // Silent: a failed line that is not its post still rings.
        let silent = run(&|u| (u == "teammate-nightly-gate.service").then(|| "red legs: follower".to_string()));
        assert_eq!(silent.status, Status::Red, "a foreign unit that failed without a post must ring: {silent:?}");
        assert!(silent.detail.contains("red legs: follower"), "{silent:?}");
        // `said` knows nothing: that is silence, not a post, so it still rings.
        let none = run(&|_| None);
        assert_eq!(none.status, Status::Red, "silence is not 'told': a foreign unit with no last line must ring: {none:?}");
        // A rendered timer's own backing service rings whatever its last line says: the cure is
        // for foreign units only.
        let rendered_own = vec!["fleet-keep.timer".to_string(), "fab-release-follow.timer".to_string()];
        live.insert("fab-release-follow.timer".to_string(), ("loaded".into(), "waiting".into(), "elapsed".into()));
        live.insert("fab-release-follow.service".to_string(), ("loaded".into(), "failed".into(), "failed".into()));
        let rendered_backing = evaluate_timer_failed(
            &rendered_own, &dropped, &fenced, &live, Some(&unit_files), &paused,
            &|_| Some("fleet chat: id 762d529c791a".to_string()),
        );
        assert!(rendered_backing.detail.contains("fab-release-follow.service"), "a rendered timer's unit always rings: {rendered_backing:?}");
    }

    #[test]
    fn a_timer_whose_last_run_silent_rings_even_when_an_earlier_run_posted() {
        let home = crate::home::Home::new("timer-last-run-silent");
        let bin = home.join("bin");
        fs::create_dir_all(&bin).unwrap();
        // `systemctl --user show -p InvocationID --value <unit>`: the id of the unit's LAST run.
        let systemctl = bin.join("systemctl");
        fs::write(&systemctl, "#!/bin/sh\necho 11111111111111111111111111111111\n").unwrap();
        fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o755)).unwrap();
        let journalctl = bin.join("journalctl");
        fs::write(&journalctl, "#!/bin/sh\ncase \"$*\" in\n*_SYSTEMD_USER_UNIT=*) echo 'fleet chat: id 762d529c791a' ;;\nesac\nexit 0\n").unwrap();
        fs::set_permissions(&journalctl, fs::Permissions::from_mode(0o755)).unwrap();

        let read = last_words_resolved("teammate-nightly-gate.service", Duration::from_secs(5), 4096, Some(&bin));
        // The last run printed nothing: `None`, and `None` already rings (evaluate_timer_failed).
        assert!(read.is_none(), "the last run printed nothing, so last_words_resolved must be None, got {read:?}");

        // The ring, end to end: a foreign timer whose last run is silent rings even though an
        // earlier run posted. evaluate_timer_failed sees `said` = None here and rings.
        let (dropped, fenced, paused) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        let rendered = vec!["fleet-keep.timer".to_string()];
        let mut unit_files = BTreeMap::new();
        unit_files.insert("fleet-keep.timer".to_string(), "enabled".to_string());
        unit_files.insert("teammate-nightly-gate.service".to_string(), "static".to_string());
        let mut live = BTreeMap::new();
        live.insert("fleet-keep.timer".to_string(), ("loaded".into(), "active".into(), "waiting".into()));
        live.insert("teammate-nightly-gate.timer".to_string(), ("loaded".into(), "waiting".into(), "elapsed".into()));
        live.insert("teammate-nightly-gate.service".to_string(), ("loaded".into(), "failed".into(), "failed".into()));
        // `said` returns None for the failed unit: its last run was silent. It must ring.
        let reading = evaluate_timer_failed(&rendered, &dropped, &fenced, &live, Some(&unit_files), &paused, &|_| None);
        assert_eq!(reading.status, Status::Red, "a silent last run must ring: {reading:?}");
        assert!(reading.detail.contains("teammate-nightly-gate.service"), "the failed unit must be named: {reading:?}");
    }

    #[test]
    fn incidents_caches_hit_and_invalidate_on_change() {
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

        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod live_register_tests {
    use super::*;

    #[test]
    fn active_seat_records_are_the_live_register_and_no_frozen_record() {
        let global = std::env::temp_dir().join(format!("frozen-records-incidents-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        let (live, old) = (global.join("fleetd-front/seats"), global.join("seats"));
        std::fs::create_dir_all(&live).unwrap();
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(live.join("livealone.json"), r#"{"seat":"livealone"}"#).unwrap();
        std::fs::write(old.join("frozenalone.json"), r#"{"seat":"frozenalone","session":"other"}"#).unwrap();
        let records = discover_active_seat_records(&global, None).unwrap();
        assert_eq!(records.keys().collect::<Vec<_>>(), ["livealone"]);
        assert!(load_seat_record_map(&global, None, "frozenalone").is_none());
        let _ = std::fs::remove_dir_all(&global);
    }
}
