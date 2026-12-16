//! THE BOARD'S VERSION-LAG SENSOR: how far a seat's harness runs behind the newest installed release ([`harness_badge`],
//! over crate::harnessver's readings), and which Orca release the pane host runs, process by process, against the newest
//! one running or released ([`read_orca`], [`judge_orca`]), under one [`LagBound`]: the board's reading of a harness or
//! host binary left behind (brief harness-version-lag-1214; owner 12-13 16:00: "lets make sure our orca version
//! doesnt get stuck again, we are starting to use orca in more complex ways").
//!
//! THE CLASS. An Orca upgrade starts a new GUI and a new daemon, and the old daemon keeps the panes it hosts: measured
//! 12-13, three Orca generations ran at once, and on 12-14 a 1.4.258 daemon still hosted a pane under a 1.4.309 GUI while
//! 1.4.310 was released. Nothing read it. This module reads it, and only reads: it never updates, relaunches, signals or
//! talks to an Orca process (an agent never relaunches the Orca GUI; store orca-update-leaves-the-app-down-relaunch-it).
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

/// THE BOARD'S HARNESS BADGE (12-14, brief harness-version-lag-1214): one seat's last reading (`readings`) as a
/// green/yellow/red badge and the words that say what to do. Green: it runs the newest installed release. Yellow: no
/// reading yet, an UNKNOWN reading, or behind within `bound` (the stale-binary bound asks it to relaunch at its idle).
/// Red: behind past `bound`, so the ask did not move it and a person should.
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
            if bound.past(behind_by, behind_s) {
                ("red", format!("behind {lag}: runs {running}, {installed} installed; past {LAG_RELEASES_KEY} {} / {LAG_DAYS_KEY} {}, so the \
                                 idle ask did not move it: relaunch it at its idle (`fleet seat relaunch {seat}`)", bound.releases, bound.days))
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

/// A process's start, seconds since the epoch: `/proc/stat` btime plus `/proc/<pid>/stat` field 22 over the clock ticks.
fn started(proc_root: &Path, pid: u32) -> Option<f64> {
    let btime = crate::gather::Boot::read(proc_root).epoch.ok().filter(|b| *b > 0.0)?;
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

fn flag(words: &[String], name: &str) -> Option<String> {
    let at = words.iter().position(|w| w == name)?;
    words.get(at + 1).cloned()
}

fn part(role: &str, pid: u32, version: Option<String>, exe: Option<String>, why: Option<String>, start: Option<f64>) -> Value {
    json!({"role": role, "pid": pid, "version": version, "exe": exe, "why": why, "started": start})
}

/// The GUI the runtime file names, when that pid is alive and this user's.
fn gui(look: &OrcaLook) -> Result<Value, String> {
    let file = look.runtime_file.ok_or("no Orca runtime file is set (bones.desktop_wake.orca_runtime_file)")?;
    let raw = small(file, RECORD_MAX).map_err(|e| format!("{} did not read ({e})", file.display()))?;
    let doc: Value = serde_json::from_str(&raw).map_err(|e| format!("{} is not JSON ({e})", file.display()))?;
    let pid = doc.get("pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok())
        .ok_or_else(|| format!("{} names no pid", file.display()))?;
    if !look.proc_root.join(pid.to_string()).is_dir() || !owned_by(look.proc_root, pid, look.uid) {
        return Err(format!("the GUI pid {pid} {} names is not running", file.display()));
    }
    let start = started(look.proc_root, pid);
    let Ok(exe) = std::fs::read_link(look.proc_root.join(pid.to_string()).join("exe")) else {
        return Ok(part("gui", pid, None, None, Some(format!("pid {pid}'s exe did not read: UNKNOWN, never behind")), start));
    };
    let asar = exe.parent().map(|dir| dir.join(ASAR));
    let version = asar.as_deref().and_then(asar_version);
    let why = version.is_none().then(|| format!("no version read from {}: UNKNOWN, never behind",
                                                 asar.as_deref().map_or("its asar".into(), |a| a.display().to_string())));
    Ok(part("gui", pid, version, Some(exe.to_string_lossy().into_owned()), why, start))
}

/// Every daemon of this user, one per socket (an AppImage daemon is two processes, its runtime and the Electron it runs).
fn daemons(look: &OrcaLook) -> Result<Vec<Value>, String> {
    let entries = std::fs::read_dir(look.proc_root).map_err(|e| format!("{} did not list ({e})", look.proc_root.display()))?;
    let mut pids: Vec<u32> = entries.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect();
    pids.sort_unstable();
    let mut by_socket: BTreeMap<String, Value> = BTreeMap::new();
    for pid in pids {
        let comm = small(&look.proc_root.join(pid.to_string()).join("comm"), STAT_MAX).unwrap_or_default();
        if !comm.trim().to_ascii_lowercase().starts_with("orca") || !owned_by(look.proc_root, pid, look.uid) {
            continue;
        }
        let Some(words) = argv(look.proc_root, pid) else { continue };
        if !words.iter().any(|w| w.contains(DAEMON_ENTRY)) {
            continue;
        }
        let socket = flag(&words, "--socket").unwrap_or_else(|| format!("pid {pid}"));
        if by_socket.contains_key(&socket) {
            continue;
        }
        let version = flag(&words, "--app-version").filter(|v| semver(v).is_some());
        let why = version.is_none().then(|| format!("pid {pid} declares no --app-version: UNKNOWN, never behind"));
        let exe = std::fs::read_link(look.proc_root.join(pid.to_string()).join("exe")).ok().map(|p| p.to_string_lossy().into_owned());
        let mut got = part("daemon", pid, version, exe, why, started(look.proc_root, pid));
        got["socket"] = json!(&socket);
        by_socket.insert(socket, got);
    }
    Ok(by_socket.into_values().collect())
}

/// One look at Orca: `{"parts": [...], "bar", "bar_from", "since", "notes": [...]}`.
pub fn read_orca(look: &OrcaLook) -> Value {
    let mut notes: Vec<String> = Vec::new();
    let mut parts = Vec::new();
    match gui(look) {
        Ok(got) => parts.push(got),
        Err(why) => notes.push(why),
    }
    match daemons(look) {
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
        match small(tag_file, RECORD_MAX) {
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
