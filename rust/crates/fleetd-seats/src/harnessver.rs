//! Which harness release a live seat runs, whether a newer one is installed, and the queued relaunch that brings it
//! current — gen3 `fleetd/seats/harnessver.py` (874564355c, 11-10) restored as a gen5 seat pass.
//!
//! THE CLASS (12-12, brief `seat-stale-binary-1212`). A seat keeps running an old or deleted vendor binary for days,
//! because nothing compares a live seat's `/proc/<pid>/exe` to the version installed now. MEASURED: a seat's pid
//! 644723 ran 28 h on `~/.local/libexec/fleet-vendor/agy.1797062561017095615.old (deleted)` while agy 1.5.30 was
//! installed at 12-12 00:02Z; the hub's screenshots showed claude 2.1.335, 2.1.337 and 2.1.346 running side by side.
//! Owner 12-12 (relayed by meta 7f788cd2), his words: "agy sucks as a harness, we should make sure we dont run old
//! versions or anything".
//!
//! GEN3'S RULE, kept whole: a seat's release is read from its OWN process — the kernel's path for its mapped binary
//! (`exe_of`) — never from a count of argv matches, and never from the seat's record, which names what the seat was
//! STARTED with. The newest installed release is read beside the exe's own path (`versions_dir`), so no setting names a
//! versions directory. `pending` is the one answer a seat state needs: the seat runs a version, a newer one is installed,
//! and the seat is behind. An unreadable version is UNKNOWN and never behind: an unread version is not evidence of a
//! stale one, so a shim or npm install (no version in its path) asks nothing.
//!
//! WHAT GEN5 EXTENDS (the divergence row `stale-binary-judged-for-every-vendor-cli`): gen3 read one layout, Claude
//! Code's `.../claude/versions/<semver>`. Fleet installs four CLIs now, and this pass reads each one's own layout, all
//! derived from the paths the processes and records already carry:
//!
//! - claude: `~/.local/share/claude/versions/<semver>` (gen3's own layout, and gen3's `DEFAULT_VERSIONS_DIR`);
//! - devin: `~/.local/share/devin/cli/_versions/<semver>/bin/devin`, a release named by an ANCESTOR directory;
//! - agy, grok and any other vendor CLI: one installed binary under `~/.local/libexec/fleet-vendor/<family>` (agy's
//!   file, grok's and devin's symlink chain), whose releases carry no version in the path at all. A process is behind
//!   when its exe ends ` (deleted)` (an install replaced the file under it — the measured case) or when it runs a
//!   binary that is not the installed one and is older than it, by mtime.
//!
//! THE ACT IS THE EXISTING QUEUED RELAUNCH, NEVER MID-TURN. A behind seat is asked to relaunch through the front's own
//! door (`Seams::relaunch`, `fleet seat relaunch <seat> --expect-pid PID --why ...`), which is the idle-gated door: a
//! Claude Code seat has its exit typed and is held to its turn end, a vendor CLI seat is drained at its turn end
//! (duty.rs `queue_turn_end`), and a seat between turns is ended and started now. This pass types nothing and stops
//! nothing itself.
//!
//! THE ASK IS KEYED ON THE MOVE, NOT THE PROCESS (12-13, meta 37b, after 1fec4c2391 looped). The first cut keyed one ask
//! on pid and starttime, and the relaunch it asked started the release the seat's record pinned (`claude_exe`
//! `.../versions/2.1.337`), so every relaunch came back behind as a new pid and was asked again each look: a seat
//! relaunched five times in an hour. Two fixes, one each side. The start resolves the release from the record's program at
//! launch (crate::duty `start_release` over [`newest_release`]), so a relaunch lands on the newest release. And the ask is
//! keyed on (the release it runs, the release installed): a new process on the same release is never asked again, the same
//! process is asked again only past `bones.seat_harness.retry_s`, and once `bones.seat_harness.max_asks` asks have not
//! moved it the bound pages ONE alarm (crate::seatmem's page, keyed) and stops until either release changes.
//!
//! AGY HAS NO RELEASE LAYOUT (measured on the hub 12-14): one 345 MB binary, `~/.local/libexec/fleet-vendor/agy`, that agy's
//! own updater (`~/.gemini/antigravity-cli/updater/`) replaces in place, leaving a running process on
//! `agy.<n>.old (deleted)`. So a start already runs the newest installed agy ([`newest_release`] has nothing to move: the
//! record's program IS the installed file), and a process the updater left behind is judged by its exe: deleted, or older
//! than the installed file, is one release behind since the installed file landed.
//!
//! THE BOARD (12-14, brief harness-version-lag-1214): a reading also says HOW FAR behind (`behind_by` releases, and
//! `installed_at`, when the newer release landed), and crate::versionlag's `harness_badge` judges it against one lag
//! bound (`seats.version_lag_releases`, `seats.version_lag_days`): the seat card's `harness` badge reads yellow while the idle
//! ask should still move it and red once it is past the bound (fleetd-console seat_walk.rs `versions`). Orca's GUI and
//! daemons are read under the same bound by crate::versionlag.
//!
//! THE SETTING: `seats.stale_binary_relaunch` (on/off, the act), `seats.stale_binary_scope` (`behind` asks every behind
//! seat, `deleted` only one whose binary file is gone) and `seats.stale_binary_families` (the per-family allow list: a
//! family it does not name is judged by nothing and asked nothing). Every ask, refusal and reading is a
//! `seat.stale_binary` event; the record `<fleet global>/.state/seat-harness.json` keeps the asks across restarts and
//! the readings `fleet seat status` prints as `[behind: runs X, installed Y]`.

use crate::bodies::{num, on, read_record, text, words, write_record, Emitted, Pass, Seams, Tick};
use crate::health_read::SeatPassCache;
use crate::SeatsDuty;
use fleetd_bones::clock::Mount;
use fleetd_bones::Bones;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The record this pass keeps under `<fleet global>/.state/`.
pub const RECORD: &str = "seat-harness.json";
/// The clock mount (gen3 `bones/live.py` mounted `harnessver` nowhere: gen3 judged in the seat state; gen5 asks).
pub const TICK: &str = "timer:kernel:tick:seat-harness";
/// The event every ask, refusal and reading is filed as.
pub const EVENT: &str = "seat.stale_binary";
/// The act's switch: whether a behind seat is asked to relaunch at its idle.
pub const ENABLED_KEY: &str = "seats.stale_binary_relaunch";
/// The per-family allow list: only a family it names is judged and asked.
pub const FAMILIES_KEY: &str = "seats.stale_binary_families";
/// How often the pass looks, and how long one process's ask holds.
pub const LOOK_KEY: &str = "bones.seat_harness.look_s";
pub const RETRY_KEY: &str = "bones.seat_harness.retry_s";
/// How many asks one seat gets to move off one running release onto one installed release before the bound stops asking
/// and pages once instead (the loop guard, 12-13).
pub const MAX_ASKS_KEY: &str = "bones.seat_harness.max_asks";
/// Which behind seats are asked: `behind` (every seat the judgement reads behind) or `deleted` (only a process whose own
/// binary file is gone, the measured 12-12 agy case).
pub const SCOPE_KEY: &str = "seats.stale_binary_scope";
/// The suffix the kernel appends to a mapped binary whose file is gone (gen3 `harnessver.DELETED`, procs.py:278-281).
pub const DELETED: &str = " (deleted)";
/// Where fleet installs the vendor CLIs' one binary, and Claude Code's and Devin's releases, under `$HOME`.
pub const VENDOR_DIR: &str = ".local/libexec/fleet-vendor";
pub const CLAUDE_VERSIONS: &str = ".local/share/claude/versions";
pub const DEVIN_VERSIONS: &str = ".local/share/devin/cli/_versions";

/// gen3 `harnessver._semver` (20-26): a version as a comparable tuple of ints, or None when it is not one.
pub fn semver(text: &str) -> Option<Vec<u64>> {
    let parts: Vec<&str> = text.trim().split('.').collect();
    if parts.is_empty() {
        return None;
    }
    let mut out: Vec<u64> = Vec::with_capacity(parts.len());
    for part in parts {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        out.push(part.parse().ok()?);
    }
    Some(out)
}

/// A release WORD as gen3's `VERSIONED_EXE` demands it: `\d+(\.\d+)+`, so `2.1.346` is one and `3000` or `agy` is not.
fn release_word(text: &str) -> Option<String> {
    semver(text).filter(|_| text.contains('.')).map(|_| text.trim().to_owned())
}

/// gen3 `harnessver.version_of_exe`'s DELETED strip (procs.py:278-281), shared with the census.
pub fn strip_deleted(exe: &str) -> &str {
    exe.strip_suffix(DELETED).unwrap_or(exe)
}

fn basename(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, tail)| tail)
}

/// The release a mapped executable path names, and the directory its install keeps releases in (gen3
/// `harnessver.version_of_exe` + `versions_dir`, 31-47, extended to a release named by an ancestor directory).
///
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

/// gen3 `harnessver.newest_installed` (50-62): the highest release installed in `folder`, by name, or None when none
/// can be read. A folder that will not read is None, never an empty answer that would read as "nothing installed".
pub fn newest_installed(folder: &Path) -> Option<String> {
    installed_releases(folder)?.pop().map(|(_, word)| word)
}

/// Installed releases, each as its comparable key and its word, oldest first.
pub type Releases = Vec<(Vec<u64>, String)>;

/// Every release installed in `folder`, oldest first, or None when the folder will not read or holds none (gen3
/// `newest_installed`'s walk, kept whole so the board can say HOW MANY releases a seat runs behind, not only that it is).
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

/// gen3 `harnessver.update_pending` (79-84): a running release behind the newest installed one; either side UNKNOWN is
/// False, because an unreadable version is not evidence of a stale one.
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

/// THE ONE LAUNCH-TIME RESOLUTION (12-13, crate::duty::start_release): an absolute program path that names an installed
/// release resolves to the same install's newest release, the words below the release kept (`.../claude/versions/2.1.337`
/// -> `.../claude/versions/2.1.346`; `.../_versions/3000.11.205/bin/devin` -> `.../_versions/3000.15.14/bin/devin`).
/// None when the program is not an absolute path, names no release, or no installed release reads beside it: an unread
/// install is never a reason to move, and neither is a newest release whose program file is not there (a half install is
/// not a start).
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
    /// The directory holding releases named by version (gen3's one layout; Devin's `_versions`).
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

/// The install layout of one seat's family, derived from the exe's own path first (gen3's rule: no setting names it),
/// else from the family's own home.
pub fn install_for(exe: Option<&str>, record: &Map<String, Value>, family: &str, home: &Path) -> Install {
    let mut install = Install::default();
    if let Some((_, dir)) = exe.and_then(release_in_path) {
        install.versions = Some(dir);
    }
    match family {
        // A Claude Code seat's family word is its transport row's (`claude-native`, `claude-proxy`: the family table
        // has no `claude` row, so crate::recipe::family_of answers the transport for every Claude seat). `claude` is
        // kept as the same layout's hand-written word.
        "claude" | crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY => {
            if install.versions.is_none() {
                install.versions = Some(home.join(CLAUDE_VERSIONS));
            }
        }
        "devin" => {
            if install.versions.is_none() {
                install.versions = Some(home.join(DEVIN_VERSIONS));
            }
            install.binary = installed_binary(record, family, home);
        }
        // Every other family fleet installs is one binary in the vendor directory (agy, grok, and a CLI the table has
        // no row for). A family with no word of its own is read by its name, and an absent path is UNKNOWN below.
        _ => install.binary = installed_binary(record, family, home),
    }
    install
}

/// What one seat's process was read as (gen3 `harnessver.reading`): the release it runs, the one installed, and whether
/// it is behind. `why` says how the answer was reached, or why it could not be.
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

/// gen3's judgement (`update_pending`, 79-84) over every layout fleet installs: THE ONE ANSWER the pass acts on.
///
/// - an exe that did not read is UNKNOWN and never behind (gen3's rule, harnessver.py doc);
/// - a release named by the path is compared to the newest installed beside it, and either side unread is UNKNOWN;
/// - an exe ending ` (deleted)` is behind: the file it runs is gone, which is what an install leaves behind (the
///   measured 12-12 case);
/// - otherwise it is behind when it runs a binary that is not the installed one and is older than it.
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

/// Every seat's last reading, from the record (`{}` when the record is absent or will not read: no reading is not a
/// reading of "current").
pub fn readings(global: &Path) -> BTreeMap<String, Value> {
    let Ok(Some(doc)) = read_record(&global.join(".state").join(RECORD)) else { return BTreeMap::new() };
    doc.get("readings").and_then(Value::as_object).cloned().unwrap_or_default().into_iter().collect()
}

/// What a pass reads of the machine, one seat at a time (gen3's injected readers, as `seatmem::Readers`).
pub trait Readers: Send {
    fn enter_pass(&self) -> Option<crate::bodies::PassGuard<'_>> { None }
    /// Stat-cached seat record read (default delegates directly to `register.get_map`).
    fn seat_record(&self, register: &crate::record::Register, seat: &str) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> {
        Ok(register.get_map(seat)?.map(Arc::new))
    }
    /// The family row's name (gen3 `harnesses.family_of(record).name`).
    fn family(&self, record: &Map<String, Value>) -> Option<String>;
    /// The pids of the seat's own window (gen3 `proctree.own_window` over `procs.for_seat`).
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
    /// The kernel's path for the pid's mapped binary, or None when it did not read (gen3 `harnessver.exe_of`, 65-71).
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
        // The scope: `deleted` asks only a process whose own binary file is gone; any other behind reading is shown, not asked.
        if text(&self.seams.setting, SCOPE_KEY) == "deleted" && !exe.as_deref().is_some_and(|e| e.ends_with(DELETED)) {
            return with_why(format!("{}; not asked: {SCOPE_KEY} is deleted and its binary file is still there", reading.why));
        }
        // THE ASK IS KEYED ON THE MOVE IT ASKS FOR (12-13, meta 37b): from the release the seat runs to the one installed. A
        // relaunch that comes back on the same release did not move it, and asking again only relaunches it again (the 01:37Z
        // loop, 5 relaunches of one worker seat in an hour, each new pid a new ask). So a new process on the same release is
        // never asked again, the same process is asked again only past retry_s, and once max_asks asks have not moved it the
        // bound pages ONE alarm and stops; an installed release or a running one that changed is a new move, asked afresh.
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
        let said = format!("stale binary: {}. It is asked to relaunch at its idle ({ENABLED_KEY})", reading.why);
        let pid_word = pid.to_string();
        let args: Vec<String> = ["--expect-pid", pid_word.as_str(), "--why", said.as_str()].iter().map(|s| (*s).to_owned()).collect();
        let (rc, line) = self.seams.relaunch(seat, &args);
        let accepted = rc.is_none_or(|rc| rc == 0);
        out.push((EVENT.to_owned(), format!("{seat}@{pid}"),
                  json!({"seat": seat, "action": if accepted { "relaunch" } else { "refused" }, "pid": pid,
                         "running": running.clone(), "installed": installed.clone(), "exe": exe.clone(), "rc": rc, "said": line,
                         "asks": asks + 1})));
        st.asked.insert(seat.to_owned(), json!({"pid": pid, "starttime": identity, "at": now, "rc": rc,
                                                "running": running, "target": installed, "asks": asks + 1}));
        with_why(format!("{}; relaunch {}: {line}", reading.why, if accepted { "asked" } else { "refused" }))
    }

    /// Page the stuck seat ONCE, as the memory bound pages its holds (crate::seatmem `paged`): to the integrator seat, else
    /// the trunk keeper's escalation seat, under a key naming the seat and the move, so the kernel's keyed delivery says it
    /// once. The answer is what happened to the page.
    fn alarm(&self, seat: &str, running: Option<&str>, installed: Option<&str>, stuck: &str) -> String {
        let s = &self.seams.setting;
        let to = [text(s, "seats.integrator_seat"), text(s, "tasks.trunk_keeper.escalation_seat")].into_iter().find(|t| !t.is_empty());
        let (Some(tell), Some(to)) = (&self.seams.tell, to) else {
            return "no page target (seats.integrator_seat, tasks.trunk_keeper.escalation_seat) or no delivery bound".into();
        };
        let (running, installed) = (running.unwrap_or("UNKNOWN"), installed.unwrap_or("UNKNOWN"));
        let body = format!("[ACT] @{to} {seat} runs harness {running} while {installed} is installed, and the stale-binary bound \
                            stopped asking: {stuck}. Its start resolves the release from its record (`fleet seat relaunch {seat} --dry-run` \
                            names it as `harness:`); `fleet seat status {seat}` shows the reading.");
        match tell(&to, &body, &format!("bones/seat-harness/stuck/{seat}/{running}/{installed}")) {
            Ok(()) => format!("paged {to}"),
            Err(e) => format!("page to {to} not delivered ({e})"),
        }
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

type HarnessCandidate = (String, Arc<Map<String, Value>>, String);

impl<R: Readers> Pass for Watch<R> {
    fn tick(&mut self, now: f64) -> Vec<Emitted> {
        let s = self.seams.setting.clone();
        if !on(&s, ENABLED_KEY) {
            self.why = None;
            return Vec::new();
        }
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
        let mut st = PassState { asked, readings, retry_s: num(&s, RETRY_KEY, 3600.0), max_asks: num(&s, MAX_ASKS_KEY, 2.0).max(1.0) as u64 };
        let register = self.duty.seat_register();
        let names = match register.names() {
            Ok(n) => n,
            Err(e) => {
                self.why = Some(format!("the seat register did not read: {e}"));
                return Vec::new();
            }
        };
        let state_root = register
            .records_dir()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.duty.fleet_global().to_path_buf());
        let mut active_seats: BTreeSet<String> = BTreeSet::new();
        let mut vendored: BTreeSet<String> = BTreeSet::new();
        let mut candidates: Vec<HarnessCandidate> = Vec::new();
        for seat in names {
            active_seats.insert(seat.clone());
            // One unreadable record is no reason to skip the others.
            let Ok(Some(record)) = self.readers.seat_record(&register, &seat) else { continue };
            vendored.extend(crate::census::vendor_names(&record));
            if record.get("error").is_some_and(|v| !v.is_null()) {
                continue;
            }
            let Some(family) = self.readers.family(&record) else { continue };
            if !allow.contains(&family) {
                continue;
            }
            candidates.push((seat, record, family));
        }

        self.readers.set_pass_context(vendored, state_root);
        let (mut out, mut seen) = (Vec::new(), Map::new());
        let mut memo = JudgeMemo::default();
        let _pass = self.readers.enter_pass();
        for (seat, record, family) in candidates {
            let mut got = self.one(&seat, &record, &family, now, &mut st, &mut memo, &mut out);
            got["family"] = json!(family);
            st.readings.insert(seat.clone(), got.clone());
            seen.insert(seat, got);
        }
        drop(_pass);
        self.readers.finish_pass(&active_seats);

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

/// The machine as gen5 reads it: the census's rows under the seat and its own window, and each pid's `/proc/<pid>/exe`.
pub struct Live {
    pub duty: Arc<SeatsDuty>,
    pub home: PathBuf,
    census: crate::bodies::PassCensus,
    cache: SeatPassCache,
}

impl Live {
    pub fn new(duty: Arc<SeatsDuty>, home: PathBuf) -> Self {
        Self { duty, home, census: Default::default(), cache: SeatPassCache::default() }
    }
}

impl Readers for Live {
    fn enter_pass(&self) -> Option<crate::bodies::PassGuard<'_>> {
        self.cache.clear_census();
        Some(self.census.enter())
    }

    fn seat_record(&self, register: &crate::record::Register, seat: &str) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> {
        self.cache.seat_record(register, seat)
    }

    fn family(&self, record: &Map<String, Value>) -> Option<String> {
        crate::recipe::family_of(record).map(|f| f.name.to_owned())
    }

    fn mains(&self, seat: &str) -> Vec<i64> {
        let Ok(Some(record)) = self.duty.seat_register().get(seat) else { return Vec::new() };
        crate::lifecycle::own_window(&record, &self.census.seat_process_rows(&self.duty, seat)).unwrap_or_default()
    }

    fn mains_for(&self, seat: &str, record: &Map<String, Value>) -> Vec<i64> {
        self.cache.mains_over(&self.duty, &self.census, seat, record)
    }

    fn set_pass_context(&self, vendored: BTreeSet<String>, state_root: PathBuf) {
        self.cache.set_pass_context(vendored, state_root);
    }

    fn read_state_record(&self, path: &Path) -> Result<Option<Value>, String> {
        self.cache.state_record(RECORD, path)
    }

    fn finish_pass(&self, active_seats: &BTreeSet<String>) {
        self.cache.finish_pass(active_seats);
    }

    fn exe(&self, pid: i64) -> Option<String> {
        std::fs::read_link(self.duty.proc_dir().join(pid.to_string()).join("exe")).ok().map(|p| p.to_string_lossy().into_owned())
    }

    fn starttime(&self, pid: i64) -> Option<u64> {
        self.cache.with_census(&self.duty, &self.census, |c| c.rows.iter().find(|r| i64::from(r.pid) == pid).map(|r| r.starttime))
    }

    fn home(&self) -> PathBuf {
        self.home.clone()
    }
}

/// The clock mount of a watch: at start, then every `bones.seat_harness.look_s`. Its events are the record's own
/// readings (`fleet seat status`), so the fold is the no-op a `Tick` needs.
pub fn mount_of<R: Readers + 'static>(watch: Watch<R>) -> Mount {
    let setting = watch.seams.setting.clone();
    Mount {
        inputs: Vec::new(),
        due_in: None,
        at_start: true,
        doc: "seats behind the installed harness release are asked to relaunch when idle".into(),
        body: Box::new(Tick { pass: watch, setting, look_key: LOOK_KEY, look_default: 900.0, fold: Box::new(|_, _, _| {}) }),
    }
}

/// Mount the stale-binary bound's Tick, beside duty 2's other seat passes.
pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>, seams: Seams) -> Result<(), String> {
    let home = std::env::var("HOME").ok().filter(|h| !h.is_empty()).map_or_else(|| PathBuf::from("/root"), PathBuf::from);
    let readers = Live::new(Arc::clone(&duty), home);
    bones.mount(TICK, mount_of(Watch { duty, seams, readers, why: None, last: Map::new() }))
}

#[cfg(test)]
mod pass_census_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn live_tick_walks_census_once_across_all_seats() {
        let dir = std::env::temp_dir().join(format!("g5-harnessver-once-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        let state = global.join("fleetd-front");
        let seats_dir = state.join("seats");
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::create_dir_all(&seats_dir).unwrap();
        for i in 0..10 {
            let seat = format!("seat-{i:02}");
            let rec = json!({"seat": seat, "family": "agy", "agent_cmd": "/usr/bin/agy"});
            std::fs::write(seats_dir.join(format!("{seat}.json")), rec.to_string()).unwrap();
        }
        let walks = Arc::new(AtomicUsize::new(0));
        let walks_c = Arc::clone(&walks);
        let duty = Arc::new(SeatsDuty::new(&global, &state, None).with_runtime(
            dir.clone(),
            Arc::new(move |_| {
                walks_c.fetch_add(1, Ordering::SeqCst);
                crate::census::Census::default()
            }),
            Arc::new(|| Ok(Vec::new())),
        ));
        let seams = Seams {
            setting: Arc::new(|k| match k {
                ENABLED_KEY => json!(true),
                FAMILIES_KEY => json!(["agy"]),
                RETRY_KEY => json!(3600),
                _ => Value::Null,
            }),
            relaunch: Some(Arc::new(|_, _| (Some(0), "ok".into()))),
            tell: None,
            rows: None,
        };
        let mut watch = Watch {
            duty: Arc::clone(&duty),
            seams,
            readers: Live::new(duty, dir.clone()),
            why: None,
            last: Map::new(),
        };
        let _ = watch.tick(1000.0);
        assert_eq!(walks.load(Ordering::SeqCst), 1, "10 seats in one tick must share ONE census walk");
        let _ = watch.tick(2000.0);
        assert_eq!(walks.load(Ordering::SeqCst), 2, "next tick must walk a fresh census once");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
