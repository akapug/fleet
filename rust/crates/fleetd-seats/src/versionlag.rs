//! THE CLASS. Nothing read it. This module reads it, and only reads: it never updates, relaunches, signals or talks
//! to an Orca process (an agent never relaunches the Orca GUI; store orca-update-leaves-the-app-down-relaunch-it).
//!
//! WHAT IS READ, each from the process's own files, never from a path's name (the hub's `orca-1.4.308/` AppImage was
//! updated in place and runs 1.4.309):
//!
//! - the GUI: the pid Orca's own runtime file names (`bones.desktop_wake.orca_runtime_file`, rewritten on every start),
//!   its `/proc/<pid>/exe`, and the `version` of the `package.json` inside `resources/app.asar` beside that exe (the
//!   AppImage's mount, or the unpacked copy);
//! - each daemon: every process of this user whose argv runs Orca's `daemon-entry.js`, by the `--app-version` its
//!   spawner declared (Orca's own daemon refuses to start on a mismatch), one per `--socket`;
//! - the bar: the newest of every version read above and the release tag the orca-release-check job records
//!   (`~/.local/state/orca-release-watch/last-tag`, setting `seats.orca_release_tag_file`; empty: the newest running is
//!   the bar). How long a part has been behind counts from when the bar was first known: the feed file's mtime
//!   (written when the release was first posted), else the start of the newest process.
//!
//! An unread version is UNKNOWN and never behind.
//!
//! Each remote Orca client's window is read too, from the records the orca-client-check job (beside
//! orca-release-check) writes over ssh ([`read_clients`]), and judged against the hub's window, not the bar.

use crate::harnessver::{self, semver};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// The board's lag bound: how many releases behind the newest a seat's harness or an Orca process may run before /seats
/// reads it red.
pub const LAG_RELEASES_KEY: &str = "seats.version_lag_releases";
/// The board's lag bound in days: behind the newest for longer than this reads red.
pub const LAG_DAYS_KEY: &str = "seats.version_lag_days";

/// How far behind the newest a binary may run before the board reads it red: more releases than `releases`, or behind
/// for longer than `days` ([`LAG_RELEASES_KEY`], [`LAG_DAYS_KEY`]). One bound for every binary the board reads, a seat's
/// harness and Orca's GUI and daemons alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LagBound {
    pub releases: u64,
    pub days: u64,
}

impl LagBound {
    /// Whether a binary `behind_by` releases behind, for `behind_s` seconds, is past the bound. Either side unread is not
    /// past it on that side: an unread lag is not evidence of a long one.
    pub fn past(&self, behind_by: Option<u64>, behind_s: Option<f64>) -> bool {
        behind_by.is_some_and(|n| n > self.releases) || behind_s.is_some_and(|s| s > self.days as f64 * 86_400.0)
    }
}

/// How a lag reads in words: `3 releases, 1.4 d` (either part left out when unread).
pub fn lag_words(behind_by: Option<u64>, behind_s: Option<f64>) -> String {
    let releases = behind_by.map(|n| match n {
        u64::MAX => "a minor release or more".to_owned(),
        1 => "1 release".to_owned(),
        n => format!("{n} releases"),
    });
    let days = behind_s.map(|s| format!("{:.1} d", s.max(0.0) / 86_400.0));
    match (releases, days) {
        (Some(r), Some(d)) => format!("{r}, {d}"),
        (Some(one), None) | (None, Some(one)) => one,
        (None, None) => "by an unread lag".to_owned(),
    }
}

/// THE BOARD'S HARNESS BADGE: one seat's last reading (`readings`) as a green/yellow/red badge and the words that
/// say what to do. Green: it runs the newest installed release. Yellow: no reading yet, an UNKNOWN reading, or
/// behind within `bound` (the stale-binary bound asks it to relaunch at its idle). Behind with its relaunch queued
/// is yellow however far behind: it was asked and waits, for the reason the words give. Red: behind past `bound`
/// with nothing queued, so the ask did not move it and a person should.
pub fn harness_badge(seat: &str, reading: Option<&Value>, now: f64, bound: LagBound) -> (&'static str, String) {
    let Some(reading) = reading.filter(|r| r.is_object()) else {
        return ("yellow", format!("no harness reading: the seat-harness pass ({}) has not read it, or {} leaves its family out", harnessver::LOOK_KEY, harnessver::FAMILIES_KEY));
    };
    let word = |k: &str| reading.get(k).and_then(Value::as_str).unwrap_or("UNKNOWN").to_owned();
    match reading.get("behind").and_then(Value::as_bool) {
        Some(false) => ("green", format!("runs {}, the newest installed", word("running"))),
        Some(true) => {
            let behind_by = reading.get("behind_by").and_then(Value::as_u64);
            let behind_s = reading.get("installed_at").and_then(Value::as_f64).map(|at| (now - at).max(0.0));
            let lag = lag_words(behind_by, behind_s);
            let (running, installed) = (word("running"), word("installed"));
            if let Some(queued) = reading.get(harnessver::QUEUED).and_then(Value::as_str) {
                ("yellow", format!("behind {lag}: runs {running}, {installed} installed; {queued}"))
            } else if bound.past(behind_by, behind_s) {
                // A reading that says nobody asked is not an ask that failed.
                let why = word("why");
                let asked = why.find("not asked:").map_or("so the idle ask did not move it", |at| &why[at..]);
                ("red", format!("behind {lag}: runs {running}, {installed} installed; past {LAG_RELEASES_KEY} {} / {LAG_DAYS_KEY} {}, {asked}: \
                                 relaunch it at its idle (`fleet seat relaunch {seat}`)", bound.releases, bound.days))
            } else {
                ("yellow", format!("behind {lag}: runs {running}, {installed} installed; {} asks it to relaunch at its idle", harnessver::ENABLED_KEY))
            }
        }
        None => ("yellow", format!("UNKNOWN: {}", word("why"))),
    }
}

/// Where the Orca release feed's last tag is read (the orca-release-check job writes it); empty: not read.
pub const RELEASE_TAG_KEY: &str = "seats.orca_release_tag_file";
/// Orca's own runtime file, the one desktop-wake reads: it names the GUI's pid.
pub const RUNTIME_KEY: &str = "bones.desktop_wake.orca_runtime_file";

/// The script every Orca daemon runs (`resources/app.asar.unpacked/out/main/daemon-entry.js`).
pub const DAEMON_ENTRY: &str = "daemon-entry.js";
/// Maximum drift (ms) between a daemon's recorded `startedAtMs` (`daemon-vNN.pid`) and the kernel's
/// `btime + start_ticks / CLK_TCK` before Orca refuses to hand that daemon over on an upgrade.
pub const START_DRIFT_LIMIT_MS: u64 = 1500;
/// The GUI's packed app, beside its exe.
pub const ASAR: &str = "resources/app.asar";
/// The most bytes of an asar header read to find `package.json` (the hub's 1.4.309 header is 2.0 MB).
const ASAR_HEADER_MAX: u64 = 64 << 20;
/// The most bytes of one process's argv read.
const ARGV_MAX: u64 = 256 << 10;
/// The most bytes of a `/proc/<pid>/stat` or `comm` read.
const STAT_MAX: u64 = 4 << 10;
/// The most bytes of Orca's runtime file or the feed's tag file read.
const RECORD_MAX: u64 = 64 << 10;

/// Where one look reads: the process table, this user's uid (None: every process), Orca's runtime file and the release
/// feed's tag file (None: not read).
pub struct OrcaLook<'a> {
    pub proc_root: &'a Path,
    pub uid: Option<u32>,
    pub runtime_file: Option<&'a Path>,
    pub release_tag_file: Option<&'a Path>,
}

/// Each asar read, by (path, size, mtime): its version, or None when it did not read.
type AsarCache = Mutex<BTreeMap<(PathBuf, u64, i64), Option<String>>>;

/// The `version` of the `package.json` at the root of an Electron asar archive, or None when it does not read. Cached by
/// (path, size, mtime): the header of a 280 MB AppImage's archive is 2 MB of JSON, read once per install, not per look.
pub fn asar_version(asar: &Path) -> Option<String> {
    static CACHE: OnceLock<AsarCache> = OnceLock::new();
    let meta = std::fs::metadata(asar).ok()?;
    let key = (asar.to_path_buf(), meta.len(), meta.mtime());
    let cache = CACHE.get_or_init(Mutex::default);
    if let Some(hit) = cache.lock().ok().and_then(|c| c.get(&key).cloned()) {
        return hit;
    }
    let got = read_asar_version(asar);
    if let Ok(mut c) = cache.lock() {
        c.insert(key, got.clone());
    }
    got
}

/// The asar layout: a 16-byte head (pickle size 4, header pickle size, payload size, JSON length; little-endian u32s),
/// the JSON index, then the files, each at `8 + header pickle size + offset`.
fn read_asar_version(asar: &Path) -> Option<String> {
    // The archive is read in place by offset (a 280 MB AppImage's asar is never read whole).
    // fail-open-allow: an archive that will not open or parse is an UNKNOWN version, never behind, and the board names it.
    let mut f = std::fs::File::open(asar).ok()?;
    let mut head = [0u8; 16];
    f.read_exact(&mut head).ok()?;
    let word = |i: usize| u64::from(u32::from_le_bytes([head[i], head[i + 1], head[i + 2], head[i + 3]]));
    let (pickle, json_len) = (word(4), word(12));
    if word(0) != 4 || json_len > ASAR_HEADER_MAX || json_len + 8 > pickle {
        return None;
    }
    let mut index = vec![0u8; usize::try_from(json_len).ok()?];
    f.read_exact(&mut index).ok()?;
    let index: Value = serde_json::from_slice(&index).ok()?;
    let entry = index.get("files")?.get("package.json")?;
    let size = entry.get("size")?.as_u64().filter(|n| *n <= ARGV_MAX)?;
    let offset: u64 = entry.get("offset")?.as_str()?.parse().ok()?;
    f.seek(SeekFrom::Start(8 + pickle + offset)).ok()?;
    let mut body = vec![0u8; usize::try_from(size).ok()?];
    f.read_exact(&mut body).ok()?;
    let doc: Value = serde_json::from_slice(&body).ok()?;
    doc.get("version")?.as_str().map(str::to_owned).filter(|v| semver(v).is_some())
}

/// A process's start, seconds since the epoch: `/proc/stat` btime plus `/proc/<pid>/stat` field 22 over the clock ticks
/// (or `PROC_PIDTBSDINFO` on macOS).
fn started_with_btime(proc_root: &Path, pid: u32, btime: Option<f64>) -> Option<f64> {
    #[cfg(target_os = "macos")]
    if proc_root == Path::new("/proc") {
        return fleetd_infra::proc::macos_bsdinfo(pid)
            .ok()
            .flatten()
            .map(|info| info.start_epoch_secs());
    }
    let btime = btime.or_else(|| crate::gather::Boot::read(proc_root).epoch.ok().filter(|b| *b > 0.0))?;
    let stat = small(&proc_root.join(pid.to_string()).join("stat"), STAT_MAX).ok()?;
    let after = stat.rsplit_once(')')?.1;
    let ticks: u64 = after.split_whitespace().nth(19)?.parse().ok()?;
    let hz = fleetd_infra::proc::clock_ticks().filter(|hz| *hz > 0)?;
    Some(btime + ticks as f64 / hz as f64)
}

/// A small text file read through fleetd-infra's no-follow reader, at most `max` bytes.
fn small(path: &Path, max: u64) -> std::io::Result<String> {
    fleetd_infra::fs::read_no_follow(path, max, false).map(|(raw, _)| String::from_utf8_lossy(&raw).into_owned())
}

/// Stat-cached regular-file text read for disk records (runtime file, release tag, pid record); never `/proc`.
fn small_cached(path: &Path, max: u64) -> std::io::Result<String> {
    fleetd_infra::filecache::read_bounded(path, max).map(|raw| String::from_utf8_lossy(&raw).into_owned())
}

fn owned_by(proc_root: &Path, pid: u32, uid: Option<u32>) -> bool {
    match uid {
        None => true,
        Some(uid) => std::fs::metadata(proc_root.join(pid.to_string())).is_ok_and(|m| m.uid() == uid),
    }
}

fn argv(proc_root: &Path, pid: u32) -> Option<Vec<String>> {
    let (raw, _) = fleetd_infra::fs::read_no_follow(&proc_root.join(pid.to_string()).join("cmdline"), ARGV_MAX, false).ok()?;
    Some(raw.split(|b| *b == 0).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect())
}

/// Whether `words`, a daemon's or terminal host's argv, belong to an Orca of ANOTHER home than the one whose runtime file
/// this look reads: a trial or rehearsal Orca of the same user. Its token file says so: Orca keeps that under its own
/// profile also when the socket had to move to /tmp. A process that names no token file, and a look with no runtime file, tell
/// nothing: it counts, as before.
fn other_home(look: &OrcaLook, words: &[String]) -> bool {
    let Some(home) = look.runtime_file.and_then(Path::parent) else { return false };
    let Some(token) = flag(words, "--token").or_else(|| flag(words, "--token-file")).map(PathBuf::from) else { return false };
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    !token.starts_with(home) && !token.parent().is_some_and(|dir| real(dir).starts_with(real(home)))
}

fn flag(words: &[String], name: &str) -> Option<String> {
    let at = words.iter().position(|w| w == name)?;
    words.get(at + 1).cloned()
}

fn part(role: &str, pid: u32, version: Option<String>, exe: Option<String>, why: Option<String>, start: Option<f64>) -> Value {
    json!({"role": role, "pid": pid, "version": version, "exe": exe, "why": why, "started": start})
}

/// Whether no Orca was ever set up here: the folder Orca keeps its runtime file in was never made, and no agent has been
/// added. A folder that is there without its file, or an agent's record beside a folder that is gone, is something lost.
#[must_use]
pub fn never_set_up(runtime: Option<&Path>, agents: bool) -> bool {
    !agents && runtime.and_then(Path::parent).is_some_and(|folder| matches!(folder.try_exists(), Ok(false)))
}

/// The GUI the runtime file names, when that pid is alive and this user's.
fn gui(look: &OrcaLook, btime: Option<f64>) -> Result<Value, String> {
    let file = look.runtime_file.ok_or("no Orca runtime file is set (bones.desktop_wake.orca_runtime_file)")?;
    let raw = small_cached(file, RECORD_MAX).map_err(|e| format!("{} did not read ({e})", file.display()))?;
    let doc: Value = serde_json::from_str(&raw).map_err(|e| format!("{} is not JSON ({e})", file.display()))?;
    let pid = doc.get("pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok())
        .ok_or_else(|| format!("{} names no pid", file.display()))?;
    if !look.proc_root.join(pid.to_string()).is_dir() || !owned_by(look.proc_root, pid, look.uid) {
        return Err(format!("the GUI pid {pid} {} names is not running", file.display()));
    }
    let start = started_with_btime(look.proc_root, pid, btime);
    let Ok(exe) = std::fs::read_link(look.proc_root.join(pid.to_string()).join("exe")) else {
        return Ok(part("gui", pid, None, None, Some(format!("pid {pid}'s exe did not read: UNKNOWN, never behind")), start));
    };
    let asar = exe.parent().map(|dir| dir.join(ASAR));
    let version = asar.as_deref().and_then(asar_version);
    let why = version.is_none().then(|| format!("no version read from {}: UNKNOWN, never behind",
                                                 asar.as_deref().map_or("its asar".into(), |a| a.display().to_string())));
    Ok(part("gui", pid, version, Some(exe.to_string_lossy().into_owned()), why, start))
}

/// The running Orca GUI's release — the `gui` part of [`read_orca`] alone: the pid Orca's own runtime file names,
/// its exe, the `app.asar` beside it. Err says why no release reads: "Orca does not run: …" when no GUI of this
/// user answers the runtime file, else the part's own reason (its exe or asar did not read).
pub fn gui_version(look: &OrcaLook) -> Result<String, String> {
    let btime = crate::gather::Boot::read(look.proc_root).epoch.ok().filter(|b| *b > 0.0);
    let part = gui(look, btime).map_err(|why| format!("Orca does not run: {why}"))?;
    part.get("version")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| part.get("why").and_then(Value::as_str).unwrap_or("its version did not read").to_owned())
}

/// Every daemon of this user, one per socket (an AppImage daemon is two processes, its runtime and the Electron it runs).
fn daemons(look: &OrcaLook, btime: Option<f64>) -> Result<Vec<Value>, String> {
    let entries = std::fs::read_dir(look.proc_root).map_err(|e| format!("{} did not list ({e})", look.proc_root.display()))?;
    let mut pids: Vec<u32> = entries.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect();
    pids.sort_unstable();
    let mut by_socket: BTreeMap<String, Value> = BTreeMap::new();
    for pid in pids {
        if !owned_by(look.proc_root, pid, look.uid) {
            continue;
        }
        let comm = small(&look.proc_root.join(pid.to_string()).join("comm"), STAT_MAX).unwrap_or_default();
        if !comm.trim().to_ascii_lowercase().starts_with("orca") {
            continue;
        }
        let Some(words) = argv(look.proc_root, pid) else { continue };
        if !words.iter().any(|w| w.contains(DAEMON_ENTRY)) || other_home(look, &words) {
            continue;
        }
        let socket = flag(&words, "--socket").unwrap_or_else(|| format!("pid {pid}"));
        if by_socket.contains_key(&socket) {
            continue;
        }
        let version = flag(&words, "--app-version").filter(|v| semver(v).is_some());
        let why = version.is_none().then(|| format!("pid {pid} declares no --app-version: UNKNOWN, never behind"));
        let exe = std::fs::read_link(look.proc_root.join(pid.to_string()).join("exe")).ok().map(|p| p.to_string_lossy().into_owned());
        let nonce = flag(&words, "--launch-nonce").or_else(|| {
            let cg = small(&look.proc_root.join(pid.to_string()).join("cgroup"), STAT_MAX).ok()?;
            extract_scope_nonce(&cg, "orca-daemon-")
        });
        let pid_record = flag(&words, "--pid-record");
        let proc_start = started_with_btime(look.proc_root, pid, btime);
        let mut got = part("daemon", pid, version, exe, why, proc_start);
        got["socket"] = json!(&socket);
        if let Some(n) = nonce {
            got["nonce"] = json!(n);
        }
        if let Some(rec_path) = pid_record {
            got["pid_record"] = json!(&rec_path);
            let record = read_pid_record(Path::new(&rec_path));
            let recorded_ms = record.as_ref().and_then(|d| d.get("startedAtMs")).and_then(Value::as_f64).filter(|v| v.is_finite());
            // Both incarnation fields decide alone; the drift judges only a record that lacks one.
            let matched = record.as_ref().and_then(|d| same_incarnation(look.proc_root, pid, d));
            if matched == Some(false) {
                got["start_mismatch"] = json!(true);
                got["start_drift_stuck"] = json!(true);
            }
            if let (Some(k_start_s), Some(recorded_ms)) = (proc_start, recorded_ms) {
                let kernel_ms = k_start_s * 1000.0;
                let drift_ms = (recorded_ms - kernel_ms).abs().round() as u64;
                got["started_at_ms"] = json!(recorded_ms);
                got["kernel_start_ms"] = json!(kernel_ms);
                got["start_drift_ms"] = json!(drift_ms);
                got["start_drift_stuck"] = json!(matched.map_or(drift_ms > START_DRIFT_LIMIT_MS, |same| !same));
            }
        }
        by_socket.insert(socket, got);
    }
    Ok(by_socket.into_values().collect())
}

fn read_pid_record(path: &Path) -> Option<Value> {
    serde_json::from_str(&small_cached(path, RECORD_MAX).ok()?).ok()
}

/// Orca's `matchRecordedLinuxIncarnation`: verifies `pid` if present, then when both `linuxStartTicks` and `bootId`
/// are JS-truthy matches them strictly as strings. None when either is missing/falsy, or `/proc` does not read.
fn same_incarnation(proc_root: &Path, pid: u32, record: &Value) -> Option<bool> {
    if record.get("pid").is_some_and(|v| v.as_u64() != Some(u64::from(pid))) {
        return Some(false);
    }
    let js_present = |v: &&Value| matches!(v, Value::Array(_) | Value::Object(_)) || fleetd_infra::json::truthy(v);
    let ticks_val = record.get("linuxStartTicks").filter(js_present)?;
    let boot_val = record.get("bootId").filter(js_present)?;
    let actual_boot = small(&proc_root.join("sys/kernel/random/boot_id"), STAT_MAX).ok()?;
    let actual_ticks = proc_start_ticks(proc_root, pid)?;
    Some(ticks_val.as_str() == Some(actual_ticks.as_str()) && boot_val.as_str() == Some(actual_boot.trim()))
}

fn extract_scope_nonce(cgroup: &str, prefix: &str) -> Option<String> {
    let idx = cgroup.find(prefix)?;
    let rest = &cgroup[idx + prefix.len()..];
    let raw = rest.split(['.', '/', '\n']).next()?.trim();
    (!raw.is_empty()).then(|| raw.replace('_', "-"))
}

fn extract_seat_daemon_nonce(cgroup: &str) -> Option<String> {
    for prefix in ["orca_pty_orca_daemon_", "orca_provider_orca_daemon_", "orca_ptys_orca_daemon_"] {
        if let Some(idx) = cgroup.find(prefix) {
            let rest = &cgroup[idx + prefix.len()..];
            let seg = rest.split(['.', '/', '\n']).next().unwrap_or("");
            // Strip trailing `_<pane_index>` (or `_<pid>_<idx>`) while keeping 5-part UUID (`8_4_4_4_12`) or short hex.
            let parts: Vec<&str> = seg.split('_').filter(|p| !p.is_empty()).collect();
            if parts.len() >= 5 && parts[0].len() == 8 && parts[1].len() == 4 && parts[2].len() == 4 && parts[3].len() == 4 && parts[4].len() == 12 {
                return Some(parts[..5].join("-"));
            }
            if let Some(first) = parts.first() {
                return Some((*first).to_owned());
            }
        }
    }
    None
}

fn extract_seat_host_nonce(cgroup: &str) -> Option<String> {
    let prefix = "orca_ptys_orca_terminal_host_";
    let idx = cgroup.find(prefix)?;
    let rest = &cgroup[idx + prefix.len()..];
    let seg = rest.split(['.', '/', '\n']).next()?.trim();
    (!seg.is_empty()).then(|| seg.replace('_', "-"))
}

fn ppid_of(proc_root: &Path, pid: u32) -> Option<u32> {
    let stat = small(&proc_root.join(pid.to_string()).join("stat"), STAT_MAX).ok()?;
    let after = stat.rsplit_once(')')?.1;
    after.split_whitespace().nth(1)?.parse().ok()
}

#[derive(Clone, Debug)]
struct TerminalHostProc {
    pid: u32,
    exe: Option<String>,
    nonce: Option<String>,
    started: Option<f64>,
}

fn terminal_hosts(look: &OrcaLook) -> Vec<TerminalHostProc> {
    let Ok(entries) = std::fs::read_dir(look.proc_root) else { return Vec::new() };
    let btime = crate::gather::Boot::read(look.proc_root).epoch.ok().filter(|b| *b > 0.0);
    let mut pids: Vec<u32> = entries.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect();
    pids.sort_unstable();
    let mut out = Vec::new();
    for pid in pids {
        if !owned_by(look.proc_root, pid, look.uid) {
            continue;
        }
        let comm = small(&look.proc_root.join(pid.to_string()).join("comm"), STAT_MAX).unwrap_or_default();
        if !comm.trim().to_ascii_lowercase().starts_with("orca-terminal-h") || argv(look.proc_root, pid).is_some_and(|words| other_home(look, &words)) {
            continue;
        }
        let exe = std::fs::read_link(look.proc_root.join(pid.to_string()).join("exe")).ok().map(|p| p.to_string_lossy().into_owned());
        let nonce = small(&look.proc_root.join(pid.to_string()).join("cgroup"), STAT_MAX)
            .ok()
            .and_then(|cg| extract_scope_nonce(&cg, "orca-terminal-host-"));
        out.push(TerminalHostProc { pid, exe, nonce, started: started_with_btime(look.proc_root, pid, btime) });
    }
    out
}

fn cmp_daemon_newest(a: &Value, b: &Value) -> std::cmp::Ordering {
    let va = a.get("version").and_then(Value::as_str).and_then(semver);
    let vb = b.get("version").and_then(Value::as_str).and_then(semver);
    va.cmp(&vb).then_with(|| {
        let sa = a.get("started").and_then(Value::as_f64).unwrap_or(0.0);
        let sb = b.get("started").and_then(Value::as_f64).unwrap_or(0.0);
        sa.total_cmp(&sb)
    })
}

/// Detect seats still running on an older Orca daemon or older `orca-terminal-host` binary path,
/// naming each seat, its old daemon/host, `since` timestamp, age, and whether it is overdue past `overdue_days`.
pub fn read_old_daemon_seats(look: &OrcaLook, seats: &[(String, u32)], now: f64, overdue_days: u64) -> Value {
    if let Some(file) = look.runtime_file.filter(|p| !p.exists()) {
        let line = format!("Orca's runtime file {} is missing: no agent is judged", file.display());
        let unproven: Vec<Value> = seats.iter()
            .filter(|(_, pid)| *pid != 0)
            .map(|(seat, pid)| json!({"seat": seat, "pid": pid, "why": &line}))
            .collect();
        return json!({
            "status": "unread",
            "count": 0,
            "overdue_count": 0,
            "overdue_days": overdue_days,
            "drifted_count": 0,
            "current_version": Value::Null,
            "current_exe": Value::Null,
            "line": line,
            "seats": [],
            "current_seats": [],
            "unproven": unproven,
            "drifted_daemons": [],
        });
    }
    let orca = read_orca(look);
    let parts = orca.get("parts").and_then(Value::as_array).cloned().unwrap_or_default();
    let daemon_list: Vec<Value> = parts.iter().filter(|p| p.get("role").and_then(Value::as_str) == Some("daemon")).cloned().collect();
    let gui_part = parts.iter().find(|p| p.get("role").and_then(Value::as_str) == Some("gui")).cloned();
    let hosts = terminal_hosts(look);

    let newest_daemon = daemon_list.iter().max_by(|a, b| cmp_daemon_newest(a, b)).cloned();
    let newest_host = hosts.iter().max_by(|a, b| {
        a.started.unwrap_or(0.0).total_cmp(&b.started.unwrap_or(0.0)).then_with(|| a.pid.cmp(&b.pid))
    }).cloned();

    // Current version/start bar across running daemons and GUI.
    let (current_version, current_started) = {
        let mut best_v = newest_daemon.as_ref().and_then(|d| d.get("version").and_then(Value::as_str)).map(str::to_owned);
        let mut best_s = newest_daemon.as_ref().and_then(|d| d.get("started").and_then(Value::as_f64));
        if let Some(g) = &gui_part {
            if let Some(gv) = g.get("version").and_then(Value::as_str) {
                let gv_key = semver(gv);
                let bv_key = best_v.as_deref().and_then(semver);
                if gv_key > bv_key {
                    best_v = Some(gv.to_owned());
                    best_s = g.get("started").and_then(Value::as_f64).or(best_s);
                }
            }
        }
        (best_v, best_s)
    };
    let current_exe = newest_daemon
        .as_ref()
        .and_then(|d| d.get("exe").and_then(Value::as_str))
        .or_else(|| newest_host.as_ref().and_then(|h| h.exe.as_deref()))
        .map(str::to_owned);

    let mut rows = Vec::new();
    let mut current_seats = Vec::new();
    let mut unproven = Vec::new();
    // Agents per terminal host, old or not: a host is never handed over, so /health says which one they run in.
    let mut seats_on_host: BTreeMap<u32, usize> = BTreeMap::new();
    let overdue_s = overdue_days as f64 * 86_400.0;
    for (seat, seat_pid) in seats {
        if *seat_pid == 0 {
            continue;
        }
        let cg = small(&look.proc_root.join(seat_pid.to_string()).join("cgroup"), STAT_MAX).unwrap_or_default();
        let cg_dnonce = extract_seat_daemon_nonce(&cg);
        let cg_hnonce = extract_seat_host_nonce(&cg);

        // Collect ancestor PIDs (bounded) for PPID fallback when cgroups lack Orca nonce names.
        let mut ancestors = Vec::new();
        let mut cur = *seat_pid;
        for _ in 0..16 {
            let Some(p) = ppid_of(look.proc_root, cur) else { break };
            if p <= 1 || p == cur || ancestors.contains(&p) {
                break;
            }
            ancestors.push(p);
            cur = p;
        }

        let matched_daemon = daemon_list.iter().find(|d| {
            let dpid = d.get("pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok());
            let dnonce = d.get("nonce").and_then(Value::as_str);
            cg_dnonce.as_deref().is_some_and(|n| dnonce == Some(n))
                || dpid.is_some_and(|p| ancestors.contains(&p))
        });
        let matched_host = hosts.iter().find(|h| {
            cg_hnonce.as_deref().is_some_and(|n| h.nonce.as_deref() == Some(n))
                || ancestors.contains(&h.pid)
        });
        if let Some(h) = matched_host {
            *seats_on_host.entry(h.pid).or_default() += 1;
        }

        let daemon_old = match (matched_daemon, &current_version, &newest_daemon) {
            (Some(d), Some(cv), _) if d.get("version").and_then(Value::as_str).is_some_and(|dv| semver(dv) < semver(cv)) => true,
            (Some(d), _, Some(nd)) if d.get("pid") != nd.get("pid") && d.get("exe").and_then(Value::as_str) != nd.get("exe").and_then(Value::as_str) => true,
            _ => false,
        };
        let host_old = matches!((matched_host, &newest_host), (Some(h), Some(nh)) if h.pid != nh.pid && h.exe != nh.exe);
        if !daemon_old && !host_old {
            if matched_daemon.is_some() || matched_host.is_some() {
                current_seats.push(json!({"seat": seat, "pid": seat_pid,
                                          "daemon_pid": matched_daemon.and_then(|d| d.get("pid").and_then(Value::as_u64)),
                                          "host_pid": matched_host.map(|h| h.pid)}));
            } else {
                let why = if cg.is_empty() && ancestors.is_empty() {
                    "its cgroup and ancestry do not read"
                } else {
                    "its cgroup and ancestry name no Orca daemon or terminal host"
                };
                unproven.push(json!({"seat": seat, "pid": seat_pid, "why": why}));
            }
            continue;
        }

        let since = current_started
            .or_else(|| newest_host.as_ref().and_then(|h| h.started))
            .or_else(|| matched_daemon.and_then(|d| d.get("started").and_then(Value::as_f64)))
            .or_else(|| matched_host.and_then(|h| h.started))
            .or_else(|| started_with_btime(look.proc_root, *seat_pid, None))
            .unwrap_or(now);
        let age_s = (now - since).max(0.0);
        let overdue = age_s >= overdue_s;
        let since_iso = fleetd_infra::time::epoch_ts(since.round() as i64);

        rows.push(json!({
            "seat": seat,
            "pid": seat_pid,
            "daemon_pid": matched_daemon.and_then(|d| d.get("pid").and_then(Value::as_u64)),
            "daemon_version": matched_daemon.and_then(|d| d.get("version").and_then(Value::as_str)),
            "daemon_exe": matched_daemon.and_then(|d| d.get("exe").and_then(Value::as_str)),
            "host_only": host_old && !daemon_old,
            "host_pid": matched_host.map(|h| h.pid),
            "host_exe": matched_host.and_then(|h| h.exe.as_deref()),
            "current_version": current_version,
            "current_exe": current_exe,
            "since": since,
            "since_iso": since_iso,
            "age_s": age_s,
            "overdue": overdue,
        }));
    }

    // A host's release is in the app beside it (`<app>/resources/bin/orca-terminal-host`); unread is null, never assumed.
    let mut used: Vec<&TerminalHostProc> = hosts.iter().filter(|h| seats_on_host.contains_key(&h.pid)).collect();
    used.sort_by(|a, b| a.started.unwrap_or(0.0).total_cmp(&b.started.unwrap_or(0.0)));
    let terminal_hosts: Vec<Value> = used.iter().map(|h| {
        let app = h.exe.as_deref().and_then(|exe| Path::new(exe).ancestors().nth(3));
        json!({"pid": h.pid, "version": app.and_then(|dir| asar_version(&dir.join(ASAR))), "started": h.started,
               "seats": seats_on_host.get(&h.pid)})
    }).collect();

    rows.sort_by(|a, b| {
        a.get("seat").and_then(Value::as_str).cmp(&b.get("seat").and_then(Value::as_str))
    });

    // Daemons whose record (`daemon-vNN.pid`) does not match the process: its incarnation, or else its `startedAtMs`,
    // cannot be handed over by a newer Orca and stay stuck from their first minute.
    let mut drifted_daemons: Vec<Value> = daemon_list
        .iter()
        .filter(|d| d.get("start_drift_stuck").and_then(Value::as_bool) == Some(true))
        .map(|d| {
            json!({
                "pid": d.get("pid").and_then(Value::as_u64),
                "version": d.get("version").and_then(Value::as_str),
                "exe": d.get("exe").and_then(Value::as_str),
                "pid_record": d.get("pid_record").and_then(Value::as_str),
                "started_at_ms": d.get("started_at_ms").and_then(Value::as_f64),
                "kernel_start_ms": d.get("kernel_start_ms").and_then(Value::as_f64),
                "mismatch": d.get("start_mismatch").and_then(Value::as_bool).unwrap_or(false),
                "drift_ms": d.get("start_drift_ms").and_then(Value::as_u64),
                "limit_ms": START_DRIFT_LIMIT_MS,
            })
        })
        .collect();
    drifted_daemons.sort_by_key(|d| d.get("pid").and_then(Value::as_u64).unwrap_or(0));

    let count = rows.len();
    let overdue_count = rows.iter().filter(|r| r.get("overdue").and_then(Value::as_bool) == Some(true)).count();
    let drifted_count = drifted_daemons.len();
    let status = if overdue_count > 0 {
        "overdue"
    } else if drifted_count > 0 {
        "drifted"
    } else if count > 0 {
        "stale"
    } else {
        "ok"
    };
    let seat_line = if count == 0 {
        "0 seats on an old Orca daemon".to_owned()
    } else {
        let summary: Vec<String> = rows.iter().map(|r| {
            let seat = r.get("seat").and_then(Value::as_str).unwrap_or("?");
            let dver = r.get("daemon_version").and_then(Value::as_str).unwrap_or("unknown");
            let dpid = r.get("daemon_pid").and_then(Value::as_u64).or_else(|| r.get("host_pid").and_then(Value::as_u64)).unwrap_or(0);
            let dexe = r.get("daemon_exe").and_then(Value::as_str).or_else(|| r.get("host_exe").and_then(Value::as_str)).unwrap_or("unknown");
            let since_iso = r.get("since_iso").and_then(Value::as_str).unwrap_or("unknown");
            let hours = r.get("age_s").and_then(Value::as_f64).unwrap_or(0.0) / 3600.0;
            let tag = if r.get("overdue").and_then(Value::as_bool) == Some(true) { ", OVERDUE" } else { "" };
            format!("{seat} (daemon {dver} pid {dpid} {dexe}, since {since_iso}, {hours:.1}h{tag})")
        }).collect();
        let noun = if count == 1 { "seat" } else { "seats" };
        format!("{count} {noun} on an old Orca daemon: {}", summary.join("; "))
    };
    let line = if drifted_count == 0 {
        seat_line
    } else {
        let ds: Vec<String> = drifted_daemons.iter().map(|d| {
            let ver = d.get("version").and_then(Value::as_str).unwrap_or("unknown");
            let pid = d.get("pid").and_then(Value::as_u64).unwrap_or(0);
            let drift = d.get("drift_ms").and_then(Value::as_u64).unwrap_or(0);
            if d.get("mismatch").and_then(Value::as_bool) == Some(true) {
                format!("daemon {ver} pid {pid}: its start ticks or boot id do not match")
            } else {
                format!("daemon {ver} pid {pid} drifted {drift} ms (limit {START_DRIFT_LIMIT_MS} ms)")
            }
        }).collect();
        let noun = if drifted_count == 1 { "daemon" } else { "daemons" };
        format!("{seat_line}; {drifted_count} {noun} cannot hand over: {}", ds.join("; "))
    };

    json!({
        "status": status,
        "count": count,
        "overdue_count": overdue_count,
        "overdue_days": overdue_days,
        "drifted_count": drifted_count,
        "current_version": current_version,
        "current_exe": current_exe,
        "installed_version": gui_part.as_ref().and_then(|g| g.get("version")),
        "terminal_hosts": terminal_hosts,
        "line": line,
        "seats": rows,
        "current_seats": current_seats,
        "unproven": unproven,
        "drifted_daemons": drifted_daemons,
    })
}

/// A process's start in clock ticks (`/proc/<pid>/stat` field 22), or None when it does not read: the identity a pid
/// keeps until it is reused.
pub fn proc_start_ticks(proc_root: &Path, pid: u32) -> Option<String> {
    let stat_path = proc_root.join(pid.to_string()).join("stat");
    let (bytes, _) = fleetd_infra::fs::read_no_follow(&stat_path, STAT_MAX, false).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let after = text.rsplit_once(')')?.1;
    let ticks = after.split_whitespace().nth(19)?.trim();
    (!ticks.is_empty()).then(|| ticks.to_owned())
}

fn json_start_ticks(map: &Map<String, Value>) -> Option<String> {
    match map.get("start") {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(Value::Number(n)) => n.as_u64().map(|v| v.to_string()),
        _ => None,
    }
}

fn harness_session_pid_alive(proc_root: &Path, pid: u32, expected_start: Option<&str>) -> bool {
    if !proc_root.join(pid.to_string()).is_dir() {
        return false;
    }
    if let Some(expected) = expected_start.map(str::trim).filter(|s| !s.is_empty()) {
        if proc_start_ticks(proc_root, pid).is_some_and(|actual| actual != expected) {
            return false;
        }
    }
    true
}

/// Each seat's live process, as the old-daemon report reads it: the record's `session_pid` (else `pid`) when that pid
/// lives, else the newest live `<state root>/harness-sessions/<pid>.json` the hook host filed for the seat (its `start`
/// ticks must match, so a reused pid is no seat's).
pub fn seat_pids(proc_root: &Path, records: &[(String, Map<String, Value>)], harness_sessions_dir: Option<&Path>) -> Vec<(String, u32)> {
    let mut by_seat: BTreeMap<String, u32> = BTreeMap::new();
    for (seat, rec) in records {
        let pid = rec
            .get("session_pid")
            .and_then(Value::as_u64)
            .or_else(|| rec.get("pid").and_then(Value::as_u64))
            .and_then(|p| u32::try_from(p).ok())
            .filter(|p| *p > 0 && proc_root.join(p.to_string()).is_dir());
        if let Some(pid) = pid {
            by_seat.entry(seat.clone()).or_insert(pid);
        }
    }
    for (seat, pid) in harness_sessions_dir.map(|d| harness_session_pids(proc_root, d)).unwrap_or_default() {
        by_seat.entry(seat).or_insert(pid);
    }
    by_seat.into_iter().collect()
}

/// Each seat's newest live `<dir>/<pid>.json` the hook host filed. Its `start` ticks must match, so a reused pid is no seat's.
pub fn harness_session_pids(proc_root: &Path, dir: &Path) -> BTreeMap<String, u32> {
    let mut hs_best: BTreeMap<String, (f64, u32)> = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(dir) else { return BTreeMap::new() };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = fleetd_infra::filecache::read_bounded(&p, 64 * 1024) else { continue };
        let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) else { continue };
        let Some(seat) = map.get("seat").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(pid) = map
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .or_else(|| p.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u32>().ok()))
            .filter(|v| *v > 0)
        else {
            continue;
        };
        let start = json_start_ticks(&map);
        if !harness_session_pid_alive(proc_root, pid, start.as_deref()) {
            continue;
        }
        let at = map.get("at").and_then(Value::as_f64).filter(|v| v.is_finite()).unwrap_or(f64::NEG_INFINITY);
        let replace = match hs_best.get(seat) {
            None => true,
            Some(&(best_at, best_pid)) => match at.total_cmp(&best_at) {
                std::cmp::Ordering::Greater => true,
                std::cmp::Ordering::Equal => pid > best_pid,
                std::cmp::Ordering::Less => false,
            },
        };
        if replace {
            hs_best.insert(seat.to_owned(), (at, pid));
        }
    }
    hs_best.into_iter().map(|(seat, (_, pid))| (seat, pid)).collect()
}

/// THE ONE OLD-DAEMON REPORT (/health's `old-orca-daemons` sensor and crate::orcaroll's roll read this same answer):
/// which seats still run on an older Orca daemon or `orca-terminal-host`, and since when, over the settings `setting`
/// resolves. None on a pane host that is not Orca (`seats.pane_host`, e.g. tmux or headless).
pub fn old_daemon_report(
    setting: &dyn Fn(&str) -> Option<Value>,
    proc_root: &Path,
    records: &[(String, Map<String, Value>)],
    harness_sessions_dir: Option<&Path>,
    now: f64,
) -> Option<Value> {
    let pane_host = setting("seats.pane_host").and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
    if !pane_host.is_empty() && pane_host.split('@').next() != Some("orca") {
        return None;
    }
    let overdue_days = setting(LAG_DAYS_KEY).and_then(|v| v.as_u64()).unwrap_or(1);
    let path = |key: &str| {
        setting(key)
            .and_then(|v| v.as_str().map(str::to_owned))
            .filter(|s| !s.trim().is_empty())
            .map(|s| fleetd_infra::fs::configwrite::expand_path(s.trim(), None))
    };
    let (runtime, tag) = (path(RUNTIME_KEY), path(RELEASE_TAG_KEY));
    // Nothing to judge and nothing to say: no sensor, as on a pane host that is not Orca.
    if never_set_up(runtime.as_deref(), !records.is_empty()) {
        return None;
    }
    let seat_pids = seat_pids(proc_root, records, harness_sessions_dir);
    let look = OrcaLook {
        proc_root,
        uid: std::fs::metadata(proc_root.join("self")).ok().map(|m| m.uid()),
        runtime_file: runtime.as_deref(),
        release_tag_file: tag.as_deref(),
    };
    Some(read_old_daemon_seats(&look, &seat_pids, now, overdue_days))
}

/// One look at Orca: `{"parts": [...], "bar", "bar_from", "since", "notes": [...]}`.
pub fn read_orca(look: &OrcaLook) -> Value {
    let btime = crate::gather::Boot::read(look.proc_root).epoch.ok().filter(|b| *b > 0.0);
    let mut notes: Vec<String> = Vec::new();
    let mut parts = Vec::new();
    match gui(look, btime) {
        Ok(got) => parts.push(got),
        Err(why) => notes.push(why),
    }
    match daemons(look, btime) {
        Ok(found) => parts.extend(found),
        Err(why) => notes.push(why),
    }
    let mut bar: Option<(Vec<u64>, String, String, Option<f64>)> = None;
    let mut offer = |version: &str, from: String, since: Option<f64>| {
        let Some(key) = semver(version) else { return };
        let better = match &bar {
            None => true,
            Some((best, _, _, best_since)) => key > *best || (key == *best && since.is_some() && (best_since.is_none() || since < *best_since)),
        };
        if better {
            bar = Some((key, version.to_owned(), from, since));
        }
    };
    if let Some(tag_file) = look.release_tag_file {
        match small_cached(tag_file, RECORD_MAX) {
            Ok(tag) => {
                let tag = tag.trim().trim_start_matches('v').to_owned();
                let since = std::fs::metadata(tag_file).ok().map(|m| m.mtime() as f64);
                if semver(&tag).is_some() {
                    offer(&tag, format!("the release feed ({})", tag_file.display()), since);
                } else {
                    notes.push(format!("{} holds no release tag", tag_file.display()));
                }
            }
            Err(e) => notes.push(format!("the release feed {} did not read ({e}): the newest running is the bar", tag_file.display())),
        }
    }
    for p in &parts {
        if let Some(v) = p.get("version").and_then(Value::as_str) {
            let role = p.get("role").and_then(Value::as_str).unwrap_or("part");
            let pid = p.get("pid").and_then(Value::as_u64).unwrap_or(0);
            offer(v, format!("the running {role} pid {pid}"), p.get("started").and_then(Value::as_f64));
        }
    }
    let (bar, bar_from, since) = bar.map_or((None, None, None), |(_, v, from, since)| (Some(v), Some(from), since));
    json!({"parts": parts, "bar": bar, "bar_from": bar_from, "since": since, "notes": notes})
}

/// How many releases `running` is behind `bar`: the patch distance within one minor line, `u64::MAX` across lines,
/// None when either does not read.
pub fn releases_behind(running: &str, bar: &str) -> Option<u64> {
    let (mine, theirs) = (semver(running)?, semver(bar)?);
    if mine >= theirs {
        return Some(0);
    }
    let same_line = mine.len() == theirs.len() && mine.len() >= 2 && mine[..mine.len() - 1] == theirs[..theirs.len() - 1];
    Some(if same_line { theirs[theirs.len() - 1] - mine[mine.len() - 1] } else { u64::MAX })
}

/// The board's judgement of one look (`read_orca`): each part gains `color` and `detail`, and the whole gains the worst
/// `color` and a `detail` line. Green: a part runs the bar. Yellow: UNKNOWN, or behind within `bound`. Red: behind past it.
pub fn judge_orca(reading: &Value, now: f64, bound: LagBound) -> Value {
    let mut out = reading.as_object().cloned().unwrap_or_default();
    let bar = reading.get("bar").and_then(Value::as_str).map(str::to_owned);
    let from = reading.get("bar_from").and_then(Value::as_str).unwrap_or("UNKNOWN").to_owned();
    let behind_s = reading.get("since").and_then(Value::as_f64).map(|at| (now - at).max(0.0));
    let rank = |c: &str| match c { "red" => 2, "yellow" => 1, _ => 0 };
    let mut worst = "green";
    let mut judged = Vec::new();
    for p in reading.get("parts").and_then(Value::as_array).cloned().unwrap_or_default() {
        let mut p: Map<String, Value> = p.as_object().cloned().unwrap_or_default();
        let role = p.get("role").and_then(Value::as_str).unwrap_or("part").to_owned();
        let pid = p.get("pid").and_then(Value::as_u64).unwrap_or(0);
        let version = p.get("version").and_then(Value::as_str).map(str::to_owned);
        let (color, detail) = match (&version, &bar) {
            (Some(v), Some(b)) => match releases_behind(v, b) {
                Some(0) => ("green", format!("{role} pid {pid} runs {v}, the newest ({from})")),
                by => {
                    let lag = lag_words(by, behind_s);
                    let todo = if role == "gui" {
                        "the owner updates Orca at the desktop (the Orca upgrade runbook); an agent never relaunches the GUI"
                    } else {
                        "it keeps the panes it hosts until they close or the owner restarts Orca (the Orca upgrade runbook); never signalled from here"
                    };
                    let color = if bound.past(by, behind_s) { "red" } else { "yellow" };
                    (color, format!("{role} pid {pid} runs {v}, {b} is the newest ({from}): behind {lag}; {todo}"))
                }
            },
            _ => ("yellow", format!("{role} pid {pid}: {}", p.get("why").and_then(Value::as_str).unwrap_or("UNKNOWN version, never behind"))),
        };
        if rank(color) > rank(worst) {
            worst = color;
        }
        p.insert("color".into(), json!(color));
        p.insert("detail".into(), json!(detail));
        judged.push(Value::Object(p));
    }
    let notes: Vec<String> = reading.get("notes").and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_str).map(str::to_owned).collect();
    let detail = if judged.is_empty() {
        worst = "yellow";
        format!("no Orca process read: {}", if notes.is_empty() { "UNKNOWN".to_owned() } else { notes.join("; ") })
    } else {
        let behind = judged.iter().filter(|p| p.get("color").and_then(Value::as_str) != Some("green")).count();
        format!("{} Orca process(es) read, {behind} not on the newest {}", judged.len(), bar.as_deref().unwrap_or("UNKNOWN"))
    };
    out.insert("parts".into(), Value::Array(judged));
    out.insert("color".into(), json!(worst));
    out.insert("detail".into(), json!(detail));
    out.insert("bound".into(), json!({"releases": bound.releases, "days": bound.days}));
    Value::Object(out)
}

// The hub's Orca never learns a client's release (a paired client's RPC carries clientKind, pairedDeviceId and
// clientCapabilities, never its app version: upstream src/main/runtime/rpc/callers/ rpc-caller-identity.ts;
// ~/.config/orca/orca-devices.json keeps lastSeenAt per device and no version; only the client compares,
// src/shared/remote-runtime/host-updates/remote-server-version-skew.ts). So the orca-client-check job (beside
// orca-release-check) reads each client machine's window over ssh, the same asar reading [`read_orca`] makes of
// the hub's, into `<dir>/<host>.json`; [`read_clients`] reads those records and [`judge_clients`] compares each
// client with the hub's window (the process whose runtime port the client types into), never with the release bar.

/// Where the client records are read (the orca-client-check job (beside orca-release-check) writes one `<host>.json` per client); empty: none.
pub const CLIENT_DIR_KEY: &str = "seats.orca_client_version_dir";
/// What is known about typing between two releases: words `CLIENT:HUB:ok` (tried) or `CLIENT:HUB:bad` (known to fail).
pub const CLIENT_PAIRS_KEY: &str = "seats.orca_client_pairs";
/// How old a client record may be, in seconds, before it is too old to judge.
pub const CLIENT_STALE_KEY: &str = "seats.orca_client_stale_s";

/// The client rule: [`CLIENT_PAIRS_KEY`] and [`CLIENT_STALE_KEY`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientRule {
    pub pairs: Vec<String>,
    pub stale_s: u64,
}

impl ClientRule {
    /// Whether the pairs name `client` against `hub` with `word` (`ok` or `bad`).
    fn says(&self, client: &str, hub: &str, word: &str) -> bool {
        let want = format!("{client}:{hub}:{word}");
        self.pairs.iter().any(|p| p.trim() == want)
    }
}

pub fn utc(epoch: f64) -> String {
    crate::fold::iso_utc_seconds(epoch).replace("+00:00", "Z")
}

fn client_part(host: &str, gui: Option<&Value>, record: &Value, why: Option<String>) -> Value {
    let f = |k: &str| record.get(k).and_then(Value::as_f64);
    json!({
        "role": "client",
        "host": host,
        "pid": gui.and_then(|g| g.get("pid")).and_then(Value::as_u64).unwrap_or(0),
        "version": gui.and_then(|g| g.get("version")).and_then(Value::as_str).filter(|v| semver(v).is_some()),
        "started": gui.and_then(|g| g.get("started")).and_then(Value::as_f64),
        "read_at": f("read_at"),
        "tried_at": f("tried_at"),
        "why": why.or_else(|| record.get("why").and_then(Value::as_str).map(str::to_owned)),
    })
}

/// Every client record in `dir`: `{"dir", "parts": [{"role": "client", "host", "pid", "version", "started", "read_at",
/// "tried_at", "why"}], "notes"}`, one part per window a record names, one with no version for a record that names none.
pub fn read_clients(dir: &Path) -> Value {
    let mut parts = Vec::new();
    let mut notes = Vec::new();
    match std::fs::read_dir(dir) {
        Err(e) => notes.push(format!("no Orca client reading: {} did not list ({e}); the orca-client-check job writes it", dir.display())),
        Ok(entries) => {
            let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
            files.sort();
            if files.is_empty() {
                notes.push(format!("no Orca client reading in {}: the orca-client-check job has not run", dir.display()));
            }
            for path in files {
                let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let record = small_cached(&path, RECORD_MAX).ok().and_then(|raw| serde_json::from_str::<Value>(&raw).ok()).filter(Value::is_object);
                let Some(record) = record else {
                    parts.push(client_part(&stem, None, &Value::Null, Some(format!("{} is not a client record", path.display()))));
                    continue;
                };
                let host = record.get("host").and_then(Value::as_str).unwrap_or(&stem).to_owned();
                let guis = record.get("guis").and_then(Value::as_array).cloned().unwrap_or_default();
                if guis.is_empty() {
                    let none = record.get("read_at").and_then(Value::as_f64).is_some().then(|| "no Orca window was running".to_owned());
                    parts.push(client_part(&host, None, &record, record.get("why").and_then(Value::as_str).map(str::to_owned).or(none)));
                }
                for gui in &guis {
                    parts.push(client_part(&host, Some(gui), &record, None));
                }
            }
        }
    }
    json!({"dir": dir.display().to_string(), "parts": parts, "notes": notes})
}

/// Judge each client of `clients` ([`read_clients`]) against the hub's window in `judged` ([`judge_orca`]'s line): the
/// parts join the line's, each with `color` and `detail`, and the line takes the worst color. Green: the client runs the
/// window's release, or the pair is `ok`. Red: the pair is `bad`. Yellow: another release not tried (Orca lets releases
/// differ and tells the client itself when it refuses one), the rule did not resolve, either release is unread, or a
/// record older than the rule's `stale_s` (a reading too old to judge).
pub fn judge_clients(judged: &mut Value, clients: &Value, now: f64, rule: Result<ClientRule, String>) {
    let parts = judged.get("parts").and_then(Value::as_array).cloned().unwrap_or_default();
    let hub = parts.iter().find(|p| p.get("role").and_then(Value::as_str) == Some("gui"));
    let hub_pid = hub.and_then(|p| p.get("pid")).and_then(Value::as_u64).unwrap_or(0);
    let hub_v = hub.and_then(|p| p.get("version")).and_then(Value::as_str).map(str::to_owned);
    let hub_started = hub.and_then(|p| p.get("started")).and_then(Value::as_f64).map(|t| format!(", started {}", utc(t))).unwrap_or_default();
    let hub_at = judged.get("read_at").and_then(Value::as_f64).unwrap_or(now);
    let hub_words = match &hub_v {
        Some(v) => format!("the hub's Orca window pid {hub_pid} runs {v} (read {}{hub_started})", utc(hub_at)),
        None => "the hub's Orca window release is unread".to_owned(),
    };
    let rank = |c: &str| match c { "red" => 2, "yellow" => 1, _ => 0 };
    let mut worst = judged.get("color").and_then(Value::as_str).unwrap_or("green").to_owned();
    let mut judged_parts = parts.clone();
    let mut differ = 0usize;
    let mut same = 0usize;
    let clients_v: Vec<Value> = clients.get("parts").and_then(Value::as_array).cloned().unwrap_or_default();
    for c in &clients_v {
        let mut c: Map<String, Value> = c.as_object().cloned().unwrap_or_default();
        let host = c.get("host").and_then(Value::as_str).unwrap_or("client").to_owned();
        let pid = c.get("pid").and_then(Value::as_u64).unwrap_or(0);
        let version = c.get("version").and_then(Value::as_str).map(str::to_owned);
        let read_at = c.get("read_at").and_then(Value::as_f64);
        let why = c.get("why").and_then(Value::as_str).map(|w| format!("; last try: {w}")).unwrap_or_default();
        let seen = read_at.map_or_else(|| "never read".to_owned(), |t| format!("read {}", utc(t)));
        let (color, detail) = match (&rule, &version, &hub_v) {
            (Err(e), _, _) => ("yellow", format!("client {host}: {e}: UNKNOWN rule, never judged ({CLIENT_PAIRS_KEY}, {CLIENT_STALE_KEY})")),
            (_, None, _) => ("yellow", format!("client {host}: UNKNOWN release, never judged ({seen}{why})")),
            (_, Some(cv), None) => ("yellow", format!("client {host} pid {pid} runs {cv} ({seen}); {hub_words}: UNKNOWN, never judged")),
            (Ok(r), Some(cv), Some(hv)) => {
                let age = read_at.map(|t| (now - t).max(0.0));
                if age.is_none_or(|a| a > r.stale_s as f64) {
                    ("yellow", format!("client {host} pid {pid} ran {cv} when last {seen} ({:.0} s ago, past {CLIENT_STALE_KEY} {}{why}); {hub_words}: \
                                        too old to judge, the orca-client-check job has not read it since", age.unwrap_or(0.0), r.stale_s))
                } else {
                    match semver(cv).zip(semver(hv)).map(|(a, b)| a.cmp(&b)) {
                        Some(std::cmp::Ordering::Equal) => {
                            same += 1;
                            ("green", format!("client {host} pid {pid} runs {cv} ({seen}), the same as {hub_words}"))
                        }
                        Some(_) => {
                            differ += 1;
                            let (color, known) = if r.says(cv, hv, "bad") {
                                ("red", "typing between these two is known to fail: bring both to one release")
                            } else if r.says(cv, hv, "ok") {
                                ("green", "typing between these two was tried")
                            } else {
                                ("yellow", "typing between these two was not tried: if a pane takes no typing, reopen or update Orca there")
                            };
                            (color, format!("client {host} pid {pid} runs {cv} ({seen}); {hub_words}: {known} ({CLIENT_PAIRS_KEY})"))
                        }
                        None => ("yellow", format!("client {host} pid {pid} runs {cv} ({seen}); {hub_words}: UNKNOWN comparison")),
                    }
                }
            }
        };
        if rank(color) > rank(&worst) {
            worst = color.to_owned();
        }
        c.insert("color".into(), json!(color));
        c.insert("detail".into(), json!(detail));
        judged_parts.push(Value::Object(c));
    }
    let mut detail = judged.get("detail").and_then(Value::as_str).unwrap_or("").to_owned();
    if !clients_v.is_empty() {
        let compared = same + differ;
        if compared == clients_v.len() {
            detail.push_str(&format!("; {compared} Orca client(s) read, {differ} not on the hub window's {}", hub_v.as_deref().unwrap_or("UNKNOWN")));
        } else {
            let read = clients_v.iter().filter(|c| c["version"].is_string() && c["read_at"].is_number()).count();
            detail.push_str(&format!("; {read} Orca client(s) read, {compared} compared, {differ} differ, {} not judged", clients_v.len() - compared));
        }
    }
    for n in clients.get("notes").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        detail.push_str("; ");
        detail.push_str(n);
    }
    if let Some(out) = judged.as_object_mut() {
        out.insert("parts".into(), Value::Array(judged_parts));
        out.insert("color".into(), json!(worst));
        out.insert("detail".into(), json!(detail));
    }
}
