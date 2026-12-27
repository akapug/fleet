//! THE ACT IS THE EXISTING QUEUED RELAUNCH, NEVER MID-TURN. A behind seat is asked to relaunch through the front's own
//! door (`Seams::relaunch`, `fleet seat relaunch <seat> --expect-pid PID --why ...`), which is the idle-gated door: a
//! Claude Code seat has its exit typed and is held to its turn end, a vendor CLI seat is drained at its turn end
//! (duty.rs `queue_turn_end`), and a seat between turns is ended and started now. This pass types nothing and stops
//! nothing itself.
//!
//! AGY HAS NO RELEASE LAYOUT: one 345 MB binary, `~/.local/libexec/fleet-vendor/agy`, that agy's own updater
//! (`~/.gemini/antigravity-cli/updater/`) replaces in place, leaving a running process on `agy.<n>.old (deleted)`.
//! So a start already runs the newest installed agy ([`newest_release`] has nothing to move: the record's program
//! IS the installed file), and a process the updater left behind is judged by its exe: deleted, or older than the
//! installed file, is one release behind since the installed file landed.
//!
//! THE BOARD: a reading also says HOW FAR behind (`behind_by` releases, and `installed_at`, when the newer release
//! landed), and crate::versionlag's `harness_badge` judges it against one lag bound (`seats.version_lag_releases`,
//! `seats.version_lag_days`): the seat card's `harness` badge reads yellow while the idle ask should still move it
//! and red once it is past the bound (fleetd-console seat_walk.rs `versions`). Orca's GUI and daemons are read
//! under the same bound by crate::versionlag.
//!
//! THE SETTING: `seats.stale_binary_relaunch` (on/off, the act), `seats.stale_binary_scope` (`behind` asks every behind
//! seat, `deleted` only one whose binary file is gone) and `seats.stale_binary_families` (the per-family allow list: a
//! family it does not name is judged by nothing and asked nothing). Every ask, refusal and reading is a
//! `seat.stale_binary` event; the record `<fleet global>/.state/seat-harness.json` keeps the asks across restarts and
//! the readings `fleet seat status` prints as `[behind: runs X, installed Y]`.

use crate::bodies::{num, on, read_record, text, words, write_record, Emitted, Pass, Seams, Worker};
use crate::relaunchwatch::LivePass;
use crate::{relaunchqueue, SeatsDuty};
use fleetd_bones::clock::Mount;
use fleetd_bones::Bones;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The record this pass keeps under `<fleet global>/.state/`.
pub const RECORD: &str = "seat-harness.json";
/// The `fleet q` projection reading this pass's record and queued relaunches.
pub const PROJECTION: &str = crate::relaunchwatch::HARNESS_PROJECTION;
pub const TICK: &str = "timer:kernel:tick:seat-harness";
/// The event every ask, refusal and reading is filed as.
pub const EVENT: &str = "seat.stale_binary";
/// The act's switch: whether a behind seat is asked to relaunch at its idle.
pub const ENABLED_KEY: &str = "seats.stale_binary_relaunch";
/// How this rule's own ask begins its reason, by which its queued restart is known ([`asked`]).
const ASKS: &str = "stale binary: ";

/// Whether the words of a relaunch are this rule's ask: its reason, naming its switch.
pub(crate) fn asked(args: &[String]) -> bool {
    args.windows(2).any(|w| w[0] == "--why" && w[1].starts_with(ASKS) && w[1].contains(ENABLED_KEY))
}
/// When this rule first asked the process of `pids` that `seat` runs, from the pass's record; None when it never did.
pub(crate) fn asked_since(global: &Path, seat: &str, pids: &[i64]) -> Option<f64> {
    let doc = read_record(&global.join(".state").join(RECORD)).ok().flatten()?;
    let ask = doc.get("seats")?.get(seat)?;
    ask.get("pid").and_then(Value::as_i64).filter(|pid| pids.contains(pid))?;
    ask.get("since").or_else(|| ask.get("at")).and_then(Value::as_f64)
}
/// The per-family allow list: only a family it names is judged and asked.
pub const FAMILIES_KEY: &str = "seats.stale_binary_families";
/// How often the pass looks, and how long one process's ask holds.
pub const LOOK_KEY: &str = "bones.seat_harness.look_s";
pub const RETRY_KEY: &str = "bones.seat_harness.retry_s";
/// How many asks one seat gets to move off one running release onto one installed release before the bound stops
/// asking and pages once instead.
pub const MAX_ASKS_KEY: &str = "bones.seat_harness.max_asks";
/// A reading's field: the relaunch that waits in the queue for this process, since when and for what.
pub const QUEUED: &str = "queued";
/// Which behind seats are asked: `behind` (every seat the judgement reads behind) or `deleted`.
pub const SCOPE_KEY: &str = "seats.stale_binary_scope";
pub use fleetd_infra::proc::{strip_deleted, DELETED};
/// Where fleet installs the vendor CLIs' one binary, and Claude Code's and Devin's releases, under `$HOME`.
pub const VENDOR_DIR: &str = ".local/libexec/fleet-vendor";
pub const CLAUDE_VERSIONS: &str = ".local/share/claude/versions";
pub const DEVIN_VERSIONS: &str = ".local/share/devin/cli/_versions";

pub fn semver(text: &str) -> Option<Vec<u64>> {
    text.trim().split('.').map(|part| part.parse().ok().filter(|_| !part.starts_with('+'))).collect()
}

fn release_word(text: &str) -> Option<String> {
    semver(text).filter(|_| text.contains('.')).map(|_| text.trim().to_owned())
}

fn basename(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, tail)| tail)
}

/// Claude Code names the release by the binary's own name (`.../claude/versions/2.1.346`); Devin names it by a
/// directory above the binary (`.../devin/cli/_versions/3000.15.14/bin/devin`). Neither reads a command line.
pub fn release_in_path(exe: &str) -> Option<(String, PathBuf)> {
    let exe = strip_deleted(exe).strip_suffix('/').unwrap_or(strip_deleted(exe));
    if let Some(word) = release_word(basename(exe)) {
        return Path::new(exe).parent().map(|dir| (word, dir.to_path_buf()));
    }
    let parts: Vec<&str> = exe.split('/').filter(|p| !p.is_empty()).collect();
    // The binary itself is the last part; a release directory is an ancestor of it.
    for (i, part) in parts.iter().enumerate().rev().skip(1) {
        if let Some(word) = release_word(part) {
            let dir = format!("/{}", parts[..i].join("/"));
            return Some((word, PathBuf::from(dir)));
        }
    }
    None
}

pub fn newest_installed(folder: &Path) -> Option<String> {
    installed_releases(folder)?.pop().map(|(_, word)| word)
}

/// Installed releases, each as its comparable key and its word, oldest first.
pub type Releases = Vec<(Vec<u64>, String)>;

pub fn installed_releases(folder: &Path) -> Option<Releases> {
    let entries = std::fs::read_dir(folder).ok()?;
    let mut found: Releases = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(word) = release_word(&name) else { continue };
        let Some(key) = semver(&word) else { continue };
        found.push((key, word));
    }
    found.sort();
    found.dedup();
    (!found.is_empty()).then_some(found)
}

pub fn update_pending(running: &str, newest: &str) -> bool {
    match (semver(running), semver(newest)) {
        (Some(mine), Some(theirs)) => mine < theirs,
        _ => false,
    }
}

/// What a recorded program resolves to at launch: the path to start, the release the record names, and the newest one
/// installed beside it. `path` is the recorded program itself when it is current.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub path: String,
    pub running: String,
    pub newest: String,
}

/// THE ONE LAUNCH-TIME RESOLUTION: an absolute program path that names an installed release resolves to the same
/// install's newest release, the words below the release kept (`.../claude/versions/2.1.337` ->
/// `.../claude/versions/2.1.346`; `.../_versions/3000.11.205/bin/devin` -> `.../_versions/3000.15.14/bin/devin`).
/// None when the program is not an absolute path, names no release, or no installed release reads beside it: an
/// unread install is never a reason to move, and neither is a newest release whose program file is not there (a
/// half install is not a start).
pub fn newest_release(program: &str) -> Option<Release> {
    let program = strip_deleted(program.trim());
    if !program.starts_with('/') {
        return None;
    }
    let (running, dir) = release_in_path(program)?;
    let newest = newest_installed(&dir)?;
    if !update_pending(&running, &newest) {
        return Some(Release { path: program.to_owned(), running: running.clone(), newest: running });
    }
    let below = Path::new(program).strip_prefix(dir.join(&running)).ok()?;
    let moved = if below.as_os_str().is_empty() { dir.join(&newest) } else { dir.join(&newest).join(below) };
    if !moved.is_file() {
        return None;
    }
    Some(Release { path: moved.to_string_lossy().into_owned(), running, newest })
}

/// Where fleet installs this family's CLI now: the releases it names by version, or the one binary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Install {
    pub versions: Option<PathBuf>,
    /// The one installed binary, for a vendor CLI whose releases carry no version in their path.
    pub binary: Option<PathBuf>,
}

impl Install {
    /// The installed word `fleet seat status` prints: the newest release, else the binary's name, else UNKNOWN.
    pub fn installed_word(&self) -> Option<String> {
        if let Some(dir) = &self.versions {
            if let Some(newest) = newest_installed(dir) {
                return Some(newest);
            }
        }
        self.binary.as_deref().map(|b| basename(&b.to_string_lossy()).to_owned())
    }
}

/// The installed CLI a record names: `agent_cmd`'s first word when it is a path (the command fleet launches for a vendor
/// seat), else the vendor directory's own name for the family. Never a guess at a version.
fn installed_binary(record: &Map<String, Value>, family: &str, home: &Path) -> Option<PathBuf> {
    let named = record.get("agent_cmd").and_then(Value::as_str)
        .map(|cmd| cmd.split_whitespace().next().unwrap_or(""))
        .filter(|word| word.starts_with('/'))
        .map(PathBuf::from);
    named.or_else(|| Some(home.join(VENDOR_DIR).join(family)))
}

pub fn install_for(exe: Option<&str>, record: &Map<String, Value>, family: &str, home: &Path) -> Install {
    let mut install = Install::default();
    if let Some((_, dir)) = exe.and_then(release_in_path) {
        install.versions = Some(dir);
    }
    match family {
        // A Claude Code seat's family word is its transport row's (`claude-native`, `claude-proxy`: the family table
        // has no `claude` row, so crate::recipe::program_row answers the transport for every Claude seat). `claude` is
        // kept as the same layout's hand-written word.
        "claude" | crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY => {
            install.versions.get_or_insert_with(|| home.join(CLAUDE_VERSIONS));
        }
        "devin" => {
            install.versions.get_or_insert_with(|| home.join(DEVIN_VERSIONS));
            install.binary = installed_binary(record, family, home);
        }
        // Every other family fleet installs is one binary in the vendor directory (agy, grok, and a CLI the table has
        // no row for). A family with no word of its own is read by its name, and an absent path is UNKNOWN below.
        _ => install.binary = installed_binary(record, family, home),
    }
    install
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub running: Option<String>,
    pub installed: Option<String>,
    pub behind: bool,
    pub why: String,
    /// How many installed releases are newer than the one it runs (a one-binary install: 1 when behind, 0 when not);
    /// None when not told.
    pub behind_by: Option<u64>,
    /// When the installed release it is judged against landed on disk (its file's mtime, epoch seconds): how long a
    /// behind seat has been behind. None when it does not stat.
    pub installed_at: Option<f64>,
}

/// Per-pass memo of version directory scans, symlink canonicalizations and binary mtimes so
/// `Watch::tick` scans `~/.local/share/claude/versions` and vendor binaries once per pass instead of
/// twice per seat.
#[derive(Default)]
struct JudgeMemo {
    releases: BTreeMap<PathBuf, Option<Releases>>,
    canon: BTreeMap<PathBuf, Option<PathBuf>>,
    mtimes: BTreeMap<PathBuf, Option<std::time::SystemTime>>,
}

impl JudgeMemo {
    fn releases_in(&mut self, dir: &Path) -> Option<&Releases> {
        if !self.releases.contains_key(dir) {
            self.releases.insert(dir.to_path_buf(), installed_releases(dir));
        }
        self.releases.get(dir).and_then(Option::as_ref)
    }

    fn newest_in(&mut self, dir: &Path) -> Option<String> {
        self.releases_in(dir).and_then(|all| all.last()).map(|(_, word)| word.clone())
    }

    /// How many releases installed in `dir` are newer than `running`.
    fn newer_than(&mut self, dir: &Path, running: &str) -> Option<u64> {
        let mine = semver(running)?;
        self.releases_in(dir).map(|all| all.iter().filter(|(key, _)| *key > mine).count() as u64)
    }

    fn canonical(&mut self, path: &Path) -> Option<PathBuf> {
        if let Some(hit) = self.canon.get(path) {
            return hit.clone();
        }
        let got = std::fs::canonicalize(path).ok();
        self.canon.insert(path.to_path_buf(), got.clone());
        got
    }

    fn same_file(&mut self, left: &Path, right: &Path) -> bool {
        match (self.canonical(left), self.canonical(right)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
    }

    fn mtime(&mut self, path: &Path) -> Option<std::time::SystemTime> {
        if let Some(hit) = self.mtimes.get(path) {
            return *hit;
        }
        let got = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        self.mtimes.insert(path.to_path_buf(), got);
        got
    }

    fn installed_word(&mut self, install: &Install) -> Option<String> {
        if let Some(dir) = &install.versions {
            if let Some(newest) = self.newest_in(dir) {
                return Some(newest);
            }
            return install.binary.as_deref().map(|b| basename(&b.to_string_lossy()).to_owned());
        }
        install.installed_word()
    }
}

fn judge_with(exe: Option<&str>, install: &Install, memo: &mut JudgeMemo) -> Reading {
    let reading = |running: Option<String>, installed: Option<String>, behind: bool, why: String| Reading {
        running, installed, behind, why, behind_by: None, installed_at: None,
    };
    let Some(exe) = exe else {
        let installed = memo.installed_word(install);
        return reading(None, installed, false, "its exe did not read: an unread version is UNKNOWN, never behind".into());
    };
    let named = release_in_path(exe);
    if let Some((running, dir)) = &named {
        let folder = install.versions.as_deref().unwrap_or(dir.as_path());
        let Some(newest) = memo.newest_in(folder) else {
            let installed = if install.versions.as_deref() == Some(folder) {
                install.binary.as_deref().map(|b| basename(&b.to_string_lossy()).to_owned())
            } else {
                memo.installed_word(install)
            };
            let why = format!("it runs {running}, and no installed release reads in {}: UNKNOWN, never behind", dir.display());
            return reading(Some(running.clone()), installed, false, why);
        };
        let behind = update_pending(running, &newest);
        let why = if behind {
            format!("it runs {running}, and {newest} is installed")
        } else {
            format!("it runs {running}, and no newer release is installed ({newest})")
        };
        return Reading {
            behind_by: memo.newer_than(folder, running),
            installed_at: memo.mtime(&folder.join(&newest)).and_then(epoch_of),
            ..reading(Some(running.clone()), Some(newest), behind, why)
        };
    }
    let installed = memo.installed_word(install);
    let deleted = exe.ends_with(DELETED);
    let Some(binary) = install.binary.as_deref() else {
        let why = if deleted {
            format!("it runs {} (the file is gone), and no installed binary names its family", basename(strip_deleted(exe)))
        } else {
            "its exe path names no release, and no installed binary names its family: UNKNOWN, never behind".to_string()
        };
        return Reading { behind_by: deleted.then_some(1), ..reading(Some(basename(strip_deleted(exe)).to_owned()), installed, deleted, why) };
    };
    // A one-binary install (agy, grok): its releases carry no version in the path, so one behind is one release behind,
    // and it has been behind since the installed file landed.
    let installed_at = memo.mtime(binary).and_then(epoch_of);
    let one = |running: String, behind: bool, why: String| Reading {
        behind_by: Some(u64::from(behind)), installed_at, ..reading(Some(running), installed.clone(), behind, why)
    };
    let running = basename(strip_deleted(exe)).to_owned();
    if deleted {
        return one(running, true, format!("it runs {exe}, and the file it runs is gone (an install replaced it; {})", binary.display()));
    }
    if memo.same_file(Path::new(exe), binary) {
        return one(running, false, format!("it runs {}, the installed binary", binary.display()));
    }
    match (memo.mtime(Path::new(exe)), memo.mtime(binary)) {
        (Some(mine), Some(theirs)) if mine < theirs => {
            one(running, true, format!("it runs {}, older than the installed {}", Path::new(exe).display(), binary.display()))
        }
        (Some(_), Some(_)) => one(running, false, format!("it runs {}, not older than the installed {}", Path::new(exe).display(), binary.display())),
        _ => Reading {
            installed_at,
            ..reading(Some(running), installed.clone(), false, format!("its exe and the installed {} could not both be dated: UNKNOWN, never behind", binary.display()))
        },
    }
}

fn epoch_of(at: std::time::SystemTime) -> Option<f64> {
    at.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
}

pub fn judge(exe: Option<&str>, install: &Install) -> Reading {
    judge_with(exe, install, &mut JudgeMemo::default())
}

/// The line `fleet seat status` prints for a seat the last look read as behind (`behind: runs X, installed Y`).
pub fn behind_phrase(reading: &Value) -> Option<String> {
    if reading.get("behind").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let word = |k: &str| reading.get(k).and_then(Value::as_str).unwrap_or("UNKNOWN").to_owned();
    Some(format!("behind: runs {}, installed {}", word("running"), word("installed")))
}

/// Maximum byte size of `seat-harness.json` read by cached `readings`.
const HARNESS_RECORD_MAX_BYTES: u64 = 4 << 20;

/// Every seat's last reading, from the record (`{}` when the record is absent or will not read: no reading is not a
/// reading of "current").
pub fn readings(global: &Path) -> BTreeMap<String, Value> {
    let path = global.join(".state").join(RECORD);
    let Ok(bytes) = fleetd_infra::filecache::read_bounded(&path, HARNESS_RECORD_MAX_BYTES) else {
        return BTreeMap::new();
    };
    let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else {
        return BTreeMap::new();
    };
    doc.get("readings").and_then(Value::as_object).cloned().unwrap_or_default().into_iter().collect()
}

pub trait Readers: Send {
    fn enter_pass(&self) -> Option<crate::bodies::PassGuard<'_>> { None }
    /// Stat-cached seat record read (default delegates directly to `register.get_map`).
    fn seat_record(&self, register: &crate::record::Register, seat: &str) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> {
        Ok(register.get_map(seat)?.map(Arc::new))
    }
    fn family(&self, record: &Map<String, Value>) -> Option<String>;
    fn mains(&self, seat: &str) -> Vec<i64>;
    /// Same as `mains`, reusing the already-read seat record instead of re-reading it from disk.
    fn mains_for(&self, seat: &str, _record: &Map<String, Value>) -> Vec<i64> {
        self.mains(seat)
    }
    /// Share the pass's vendor-comm set and state root so `Live` does not re-read all seat records inside `walk_census`.
    fn set_pass_context(&self, _vendored: BTreeSet<String>, _state_root: PathBuf) {}
    /// Stat-cached read of `seat-harness.json`.
    fn read_state_record(&self, path: &Path) -> Result<Option<Value>, String> {
        read_record(path)
    }
    /// Drop stale cache entries for seats no longer in the register and clear pass-local census.
    fn finish_pass(&self, _active_seats: &BTreeSet<String>) {}
    fn exe(&self, pid: i64) -> Option<String>;
    /// The process's identity: its starttime in clock ticks (one ask per process, not per look).
    fn starttime(&self, pid: i64) -> Option<u64>;
    /// Where fleet installs its CLIs (`$HOME`).
    fn home(&self) -> PathBuf;
}

pub struct Watch<R: Readers> {
    pub duty: Arc<SeatsDuty>,
    pub seams: Seams,
    pub readers: R,
    pub why: Option<String>,
    pub last: Map<String, Value>,
}

/// The record's two parts: the asks in flight (one per process) and the last reading of every seat.
type Parts = (Map<String, Value>, Map<String, Value>);

struct PassState {
    /// Whether a behind seat is asked ([`ENABLED_KEY`]); off, it is read all the same.
    asks_on: bool,
    asked: Map<String, Value>,
    readings: Map<String, Value>,
    retry_s: f64,
    max_asks: u64,
}

impl<R: Readers> Watch<R> {
    fn path(&self) -> PathBuf {
        self.duty.fleet_global().join(".state").join(RECORD)
    }

    /// (the asks in flight, the last readings, existed on disk); a record written before a part has none.
    fn record(&self) -> Result<(Parts, bool), String> {
        let Some(doc) = self.readers.read_state_record(&self.path()).map_err(|e| format!("{RECORD} {e}"))? else {
            return Ok(((Map::new(), Map::new()), false));
        };
        let empty = json!({});
        let mut parts = Vec::new();
        for part in [doc.get("seats"), Some(doc.get("readings").unwrap_or(&empty))] {
            let map = part.and_then(Value::as_object).ok_or_else(|| format!("{RECORD} is not a seat-harness record"))?;
            parts.push(map.iter().filter(|(_, e)| e.is_object()).map(|(k, v)| (k.clone(), v.clone())).collect::<Map<_, _>>());
        }
        let readings = parts.pop().unwrap_or_default();
        Ok(((parts.pop().unwrap_or_default(), readings), true))
    }

    #[allow(clippy::too_many_arguments)]
    fn one(&self, seat: &str, record: &Map<String, Value>, family: &str, now: f64, st: &mut PassState,
           memo: &mut JudgeMemo, out: &mut Vec<Emitted>) -> Value {
        let pids: Vec<i64> = {
            let mut p = self.readers.mains_for(seat, record);
            p.sort_unstable();
            p.dedup();
            p
        };
        // Which process is the seat is the one question this pass cannot guess: a seat whose window holds two (or none)
        // is UNKNOWN, and an unknown is never behind.
        let pid = match pids.as_slice() {
            [one] => *one,
            _ => {
                let why = if pids.is_empty() {
                    "no live process of it reads".to_string()
                } else {
                    format!("{} windows of it run, so which one runs the binary is not told", pids.len())
                };
                return json!({"behind": null, "running": null, "installed": null, "why": why});
            }
        };
        let exe = self.readers.exe(pid);
        let install = install_for(exe.as_deref(), record, family, &self.readers.home());
        let reading = judge_with(exe.as_deref(), &install, memo);
        let (running, installed, behind) = (reading.running.clone(), reading.installed.clone(), reading.behind);
        if !behind {
            return json!({"at": now, "pid": pid, "running": running, "installed": installed, "behind": false,
                          "why": reading.why, "exe": exe, "behind_by": reading.behind_by, "installed_at": reading.installed_at});
        }
        let identity = self.readers.starttime(pid);
        let base = json!({"at": now, "pid": pid, "running": running, "installed": installed, "behind": true, "exe": exe,
                          "behind_by": reading.behind_by, "installed_at": reading.installed_at});
        let with_why = |why: String| { let mut v = base.clone(); v["why"] = json!(why); v };
        if matches!(crate::wake::read::rest_record(self.duty.global(), seat), crate::wake::Reader::Read(r) if crate::wake::rest::ordered(&r, now)) {
            st.asked.remove(seat);
            return with_why(format!("{}; at rest; it starts on the new program when it is woken", reading.why));
        }
        // The scope: `deleted` asks only a process whose own binary file is gone; any other behind reading is shown, not asked.
        if text(&self.seams.setting, SCOPE_KEY) == "deleted" && !exe.as_deref().is_some_and(|e| e.ends_with(DELETED)) {
            return with_why(format!("{}; not asked: {SCOPE_KEY} is deleted and its binary file is still there", reading.why));
        }
        let queue = relaunchqueue::read(self.duty.seat_register().records_dir(), seat)
            .filter(|q| relaunchqueue::pids(q).iter().any(|(p, _)| i64::from(*p) == pid));
        if queue.is_some() {
            if let Some(entry) = st.asked.get_mut(seat).and_then(Value::as_object_mut) {
                entry.remove("alarmed");
                entry.insert("asks".into(), json!(1));
            }
        }
        let queued = queue.as_ref().map(|queue| {
            let waits = queue.get(relaunchqueue::WAITS).and_then(Value::as_str).unwrap_or("its turn has not ended");
            let at = queue.get("at").and_then(Value::as_str).unwrap_or("an unread time");
            json!(format!("its relaunch is queued since {at} and waits: {waits}"))
        });
        // Off holds the ask, never the reading: a board kept from before the switch stays red after the seat came back current.
        if !st.asks_on {
            let mut got = with_why(format!("{}; not asked: {ENABLED_KEY} is off", reading.why));
            if let Some(door) = st.readings.get(seat).and_then(|r| r.get("door")) {
                got["door"] = door.clone();
            }
            if let Some(queued) = queued {
                got[QUEUED] = queued;
            }
            return got;
        }
        // A RESTART ALREADY ASKED IS NOT ASKED AGAIN: its door waits for the seat's helpers (crate::helperdoor), so this pass
        // reads it, speaks when what it waits on changed, and pages once when it is past the door's own bounds.
        if let Some(wait) = crate::helperdoor::waiting(self.duty.seat_register().records_dir(), seat, now) {
            let told = wait.told(seat, pid, st.readings.get(seat).and_then(|r| r.get("door")), |said, key| self.page(said, key));
            out.extend(told.rows.into_iter().map(|row| (EVENT.to_owned(), format!("{seat}@{pid}"), row)));
            let mut got = with_why(format!("{}; {}", reading.why, told.said));
            got["door"] = told.reading;
            if let Some(queued) = queued {
                got[QUEUED] = queued;
            }
            return got;
        }
        if let (Some(queue), Some(queued)) = (queue, queued) {
            let mut held = with_why(format!("{}; its relaunch is {}", reading.why, relaunchqueue::phrase(&queue)));
            held[QUEUED] = queued;
            return held;
        }
        // THE ASK IS KEYED ON THE MOVE IT ASKS FOR: from the release the seat runs to the one installed. A relaunch that
        // comes back on the same release did not move it, and asking again only relaunches it again. So a new process on
        // the same release is never asked again, the same process is asked again only past retry_s, and once max_asks asks
        // have not moved it the bound pages ONE alarm and stops; an installed release or a running one that changed is a
        // new move, asked afresh.
        let prior = st.asked.get(seat).filter(|a| a.get("running") == Some(&json!(running)) && a.get("target") == Some(&json!(installed)));
        let asks = prior.and_then(|a| a.get("asks")).and_then(Value::as_u64).unwrap_or(0);
        if let Some(prior) = prior.cloned() {
            if let Some(alarmed) = prior.get("alarmed").filter(|v| !v.is_null()) {
                return with_why(format!("{}; {asks} relaunch ask(s) did not move it, alarmed at {alarmed}: not asked again until the release it runs or the one installed changes", reading.why));
            }
            let at = prior.get("at").and_then(Value::as_f64).unwrap_or(0.0);
            let same = prior.get("pid").and_then(Value::as_i64) == Some(pid) && prior.get("starttime").and_then(Value::as_u64) == identity;
            let stuck = if !same {
                Some(format!("it was asked to relaunch and came back on {} as pid {pid}, so a relaunch does not move it", running.as_deref().unwrap_or("UNKNOWN")))
            } else if now - at < st.retry_s {
                return with_why(format!("{}; relaunch asked {}s ago for this process ({RETRY_KEY})", reading.why, (now - at) as i64));
            } else if asks >= st.max_asks {
                Some(format!("{asks} relaunch ask(s) over {}s did not move it ({MAX_ASKS_KEY} {})", (now - at) as i64, st.max_asks))
            } else {
                None
            };
            if let Some(stuck) = stuck {
                let said = self.alarm(seat, running.as_deref(), installed.as_deref(), &stuck);
                out.push((EVENT.to_owned(), format!("{seat}@{pid}"),
                          json!({"seat": seat, "action": "alarm", "pid": pid, "running": running.clone(), "installed": installed.clone(),
                                 "exe": exe.clone(), "asks": asks, "said": stuck, "page": said})));
                let mut entry = prior;
                entry["alarmed"] = json!(now);
                st.asked.insert(seat.to_owned(), entry);
                return with_why(format!("{}; {stuck}: not asked again, alarmed ({said})", reading.why));
            }
        }
        // How long this process has been asked to move, over every ask and release of it: a queue dropped for a rest and
        // asked again keeps its age ([`asked_since`]).
        let since = st.asked.get(seat)
            .filter(|a| a.get("pid").and_then(Value::as_i64) == Some(pid) && a.get("starttime").and_then(Value::as_u64) == identity)
            .and_then(|a| a.get("since").or_else(|| a.get("at"))).and_then(Value::as_f64).unwrap_or(now);
        let said = format!("{ASKS}{}. It is asked to relaunch at its idle ({ENABLED_KEY})", reading.why);
        let (rc, line) = crate::relaunchwatch::ask_relaunch(&self.seams, seat, pid, false, &said);
        let accepted = rc.is_none_or(|rc| rc == 0);
        out.push((EVENT.to_owned(), format!("{seat}@{pid}"),
                  json!({"seat": seat, "action": if accepted { "relaunch" } else { "refused" }, "pid": pid,
                         "running": running.clone(), "installed": installed.clone(), "exe": exe.clone(), "rc": rc, "said": line,
                         "asks": asks + 1})));
        st.asked.insert(seat.to_owned(), json!({"pid": pid, "starttime": identity, "at": now, "since": since, "rc": rc,
                                                "running": running, "target": installed, "asks": asks + 1}));
        with_why(format!("{}; relaunch {}: {line}", reading.why, if accepted { "asked" } else { "refused" }))
    }

    /// Page the stuck seat ONCE, as the memory bound pages its holds (crate::seatmem `paged`): to the seat the
    /// dots pass pages (crate::seatdots `page_seat`), under a key naming the seat and the move, so the kernel's keyed delivery says it
    /// once. The answer is what happened to the page.
    fn alarm(&self, seat: &str, running: Option<&str>, installed: Option<&str>, stuck: &str) -> String {
        let (running, installed) = (running.unwrap_or("UNKNOWN"), installed.unwrap_or("UNKNOWN"));
        self.page(&format!("{seat} runs harness {running} while {installed} is installed, and the stale-binary bound \
                            stopped asking: {stuck}. Its start resolves the release from its record (`fleet seat relaunch {seat} --dry-run` \
                            names it as `harness:`); `fleet seat status {seat}` shows the reading."),
                  &format!("bones/seat-harness/stuck/{seat}/{running}/{installed}"))
    }

    fn page(&self, said: &str, key: &str) -> String {
        crate::seatdots::page(&self.seams, said, key).map_or_else(|why| why, |to| format!("paged {to}"))
    }
}

/// True when two seat reading objects agree on every semantic field (ignoring the tick timestamp `at`),
/// so an unchanged pass does not rewrite `seat-harness.json` every tick just because `now` moved.
fn readings_same(a: &Map<String, Value>, b: &Map<String, Value>) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().all(|(seat, va)| {
        let Some(vb) = b.get(seat) else { return false };
        match (va.as_object(), vb.as_object()) {
            (Some(oa), Some(ob)) => {
                let ka = oa.iter().filter(|(k, _)| k.as_str() != "at");
                let kb = ob.iter().filter(|(k, _)| k.as_str() != "at");
                ka.eq(kb)
            }
            _ => va == vb,
        }
    })
}

impl<R: Readers> Pass for Watch<R> {
    fn tick(&mut self, now: f64) -> Vec<Emitted> {
        let s = self.seams.setting.clone();
        let allow = words(&s, FAMILIES_KEY);
        if allow.is_empty() {
            self.why = Some(format!("{FAMILIES_KEY} names no family"));
            return Vec::new();
        }
        let ((asked, readings), record_existed) = match self.record() {
            Ok(parts) => parts,
            Err(why) => {
                self.why = Some(why);
                return Vec::new();
            }
        };
        self.why = None;
        let initial_asked = asked.clone();
        let initial_readings = readings.clone();
        let mut st = PassState { asks_on: on(&s, ENABLED_KEY), asked, readings, retry_s: num(&s, RETRY_KEY, 3600.0), max_asks: num(&s, MAX_ASKS_KEY, 2.0).max(1.0) as u64 };
        let Some(scan) = crate::relaunchwatch::scan_seats(
            &self.duty,
            &mut self.why,
            |register, seat| self.readers.seat_record(register, seat),
            |seat, record| {
                let family = self.readers.family(&record)?;
                allow.contains(&family).then_some((seat, record, family))
            },
        ) else {
            return Vec::new();
        };
        self.readers.set_pass_context(scan.vendored, scan.state_root);
        let (mut out, mut seen) = (Vec::new(), Map::new());
        let mut memo = JudgeMemo::default();
        let _pass = self.readers.enter_pass();
        // A name the register no longer lists (renamed away, or removed) is no seat: its old ask and reading go.
        st.asked.retain(|seat, _| scan.active_seats.contains(seat));
        st.readings.retain(|seat, _| scan.active_seats.contains(seat));
        for (seat, record, family) in scan.candidates {
            let mut got = self.one(&seat, &record, &family, now, &mut st, &mut memo, &mut out);
            got["family"] = json!(family);
            st.readings.insert(seat.clone(), got.clone());
            seen.insert(seat, got);
        }
        drop(_pass);
        self.readers.finish_pass(&scan.active_seats);

        let unchanged = st.asked == initial_asked && readings_same(&st.readings, &initial_readings);
        let empty = st.asked.is_empty() && st.readings.is_empty();
        if !(unchanged && (record_existed || empty)) {
            let doc = json!({"v": 1, "seats": st.asked, "readings": st.readings});
            if let Err(e) = write_record(&self.path(), &doc) {
                self.why = Some(format!("{RECORD} not written ({e})"));
            }
        }
        self.last = Map::from_iter([("at".to_owned(), json!(now)), ("seats".to_owned(), Value::Object(seen))]);
        out
    }

    fn why(&self) -> Option<String> {
        self.why.clone()
    }
}

pub struct Live {
    pass: LivePass,
    pub home: PathBuf,
}

impl Live {
    pub fn new(duty: Arc<SeatsDuty>, home: PathBuf) -> Self {
        Self { pass: LivePass::new(duty), home }
    }
}

impl Readers for Live {
    fn enter_pass(&self) -> Option<crate::bodies::PassGuard<'_>> { self.pass.enter_pass() }
    fn seat_record(&self, register: &crate::record::Register, seat: &str) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> { self.pass.seat_record(register, seat) }
    fn family(&self, record: &Map<String, Value>) -> Option<String> { LivePass::family(record) }
    fn mains(&self, seat: &str) -> Vec<i64> { self.pass.mains(seat) }
    fn mains_for(&self, seat: &str, record: &Map<String, Value>) -> Vec<i64> { self.pass.mains_for(seat, record) }
    fn set_pass_context(&self, vendored: BTreeSet<String>, state_root: PathBuf) { self.pass.set_pass_context(vendored, state_root); }
    fn read_state_record(&self, path: &Path) -> Result<Option<Value>, String> { self.pass.read_state_record(RECORD, path) }
    fn finish_pass(&self, active_seats: &BTreeSet<String>) { self.pass.finish_pass(active_seats); }
    fn starttime(&self, pid: i64) -> Option<u64> { self.pass.starttime(pid) }

    fn exe(&self, pid: i64) -> Option<String> {
        std::fs::read_link(self.pass.duty.proc_dir().join(pid.to_string()).join("exe")).ok().map(|p| p.to_string_lossy().into_owned())
    }

    fn home(&self) -> PathBuf {
        self.home.clone()
    }
}

/// One look of the pass: the harness release of every seat, then every other dot ([`crate::seatdots`]).
struct Look<R: Readers> {
    harness: Watch<R>,
    dots: crate::seatdots::Watch,
    /// When the harness half last looked: it keeps its own, slower [`LOOK_KEY`] on the dots' clock.
    harness_at: Option<f64>,
}

impl<R: Readers> Pass for Look<R> {
    fn tick(&mut self, now: f64) -> Vec<Emitted> {
        let setting = &self.harness.seams.setting;
        let (every, step) = (crate::bodies::num(setting, LOOK_KEY, 900.0), crate::bodies::num(setting, crate::seatdots::LOOK_KEY, crate::seatdots::LOOK_S));
        let mut out = Vec::new();
        if self.harness_at.is_none_or(|at| now - at >= every - step / 2.0) {
            self.harness_at = Some(now);
            out = self.harness.tick(now);
        }
        out.extend(self.dots.tick(now));
        out
    }

    fn why(&self) -> Option<String> {
        let whys: Vec<String> = [Pass::why(&self.harness), self.dots.why()].into_iter().flatten().collect();
        (!whys.is_empty()).then(|| whys.join("; "))
    }
}

/// The clock mount of a watch: at start, then every `seats.dot_look_s` (the harness half every
/// `bones.seat_harness.look_s`), each pass on its own worker ([`crate::bodies::Worker`], as the Orca roll's):
/// reading every dot walks every seat, as a draw of the Agents page does, and a pass that asks its seats waits on
/// each one's pane. Its events are its records' own readings, so the fold is a no-op.
pub fn mount_of<R: Readers + 'static>(watch: Watch<R>) -> Mount {
    let setting = watch.seams.setting.clone();
    let dots = crate::seatdots::Watch::new(Arc::clone(&watch.duty), watch.seams.clone());
    Mount {
        inputs: Vec::new(),
        due_in: None,
        at_start: true,
        doc: "seats behind the installed harness release are asked to relaunch when idle, and every other dot of the Agents page that is not green gets its remedy, then one page".into(),
        body: Box::new(Worker::new(Look { harness: watch, dots, harness_at: None }, "seat-harness", setting, crate::seatdots::LOOK_KEY, crate::seatdots::LOOK_S, Box::new(|_, _, _| {}))),
    }
}

/// Mount the stale-binary bound and its `fleet q seat-harness` projection beside duty 2's other seat passes.
pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>, seams: Seams) -> Result<(), String> {
    let home = std::env::var("HOME").ok().filter(|h| !h.is_empty()).map_or_else(|| PathBuf::from("/root"), PathBuf::from);
    let global = duty.fleet_global().to_path_buf();
    let records_dir = duty.seat_register().records_dir().to_path_buf();
    let readers = Live::new(Arc::clone(&duty), home);
    bones.mount(TICK, mount_of(Watch { duty, seams, readers, why: None, last: Map::new() }))?;
    crate::relaunchwatch::mount_harness_projection(bones, global, records_dir)
}
