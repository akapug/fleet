//! The release follower's land driver step.
//!
//! On every follow tick with no activation pending, the lander the live release ships (scripts/stage-fleetd:
//! <release>/lander/{land,land-lock-adopt}; land-census and the land board's land-flow ride beside them, read by no step here)
//! is compared by git blob with what the driver runs, read from
//! driver.pid, /proc and its unit's drop-in, and with what its canonical unit would start again (the scripts/land its
//! effective ExecStart names: a restart, a boot, a waiter that finds it down): files only, no process. When any differs and the driver's is one this
//! release's history holds, the release's own scripts/land --handover moves the lock to it, and the driver is read back.
//! The handover runs in a transient unit of its own, outside the follower's, so a follower that is killed or times out
//! never cuts a bridge that holds the lock; RuntimeMaxSec bounds it. A failure keeps what the handover put back, is said
//! in the follow line, is tried again on a later tick at most release.follow.land_repin_retries times a release, and
//! is paged once.

use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::release_follower::{short, ReleaseFollowerSettings, Host};

/// The step's settings (catalog keys release.follow.land_repin*).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LandRepinSettings {
    /// release.follow.land_repin: off, nothing is read and nothing handed over.
    pub enabled: bool,
    /// release.follow.land_repin_timeout_s: the handover unit's RuntimeMaxSec.
    pub timeout_s: u64,
    /// release.follow.land_repin_retries: tries after a failed one, per release.
    pub retries: u32,
    /// release.follow.land_repin_readback_s: how long the new driver may take to read back.
    pub readback_s: u64,
    /// The land lead: land.red_cap.lead, else release.lag_page_seat.
    pub page_seat: String,
    /// release.follow.land_repin_gate_wait_max_s: the most seconds an ordinary handover waits for a gate in flight on the
    /// driver; 0 never waits.
    #[serde(default = "LandRepinSettings::default_gate_wait_max_s")]
    pub gate_wait_max_s: u64,
}

impl LandRepinSettings {
    pub const DEFAULT_TIMEOUT_S: u64 = 3600;
    pub const DEFAULT_RETRIES: u64 = 1;
    /// Past LAND_RESIDENT_DRAIN_S (30): a driver between passes lets go of the lock for that long.
    pub const DEFAULT_READBACK_S: u64 = 45;
    pub const DEFAULT_GATE_WAIT_MAX_S: u64 = 3600;

    fn default_gate_wait_max_s() -> u64 { Self::DEFAULT_GATE_WAIT_MAX_S }

    pub fn off() -> Self {
        Self { enabled: false, timeout_s: Self::DEFAULT_TIMEOUT_S, retries: Self::DEFAULT_RETRIES as u32, readback_s: Self::DEFAULT_READBACK_S, page_seat: String::new(),
            gate_wait_max_s: Self::DEFAULT_GATE_WAIT_MAX_S }
    }
}

/// What the step remembers between ticks (follow-state.json land_repin).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LandRepin {
    /// The release the tries below count for.
    #[serde(default)] release: String,
    #[serde(default)] tries: u32,
    /// Why the last try failed.
    #[serde(default, skip_serializing_if = "Option::is_none")] why: Option<String>,
    /// The release whose failure was paged.
    #[serde(default, skip_serializing_if = "Option::is_none")] paged: Option<String>,
    /// The (land, land-lock-adopt) blobs a driver was last seen running as its release shipped them: another lander since
    /// then is a hand's choice (a rollback), left until a release ships another one.
    #[serde(default, skip_serializing_if = "Option::is_none")] settled: Option<(String, String)>,
    /// The ordinary-repin hold: when the automatic handover waits for a gate in flight on the driver (None when it did not,
    /// or it is over). A (target, since, until): the clock the ordinary pick that started it read, and since plus
    /// land_repin_gate_wait_max_s. The bound never moves: churn (a new gate, another driver) cannot renew it, and the wait is
    /// honored only while no cure is seen and the target is still the live release — either failing drops the hold and
    /// proceeds at once. An attempted handover sets until to 0 (consumed); a successful readback clears it, as does settlement.
    #[serde(default, skip_serializing_if = "Option::is_none")] deferred: Option<(String, u64, u64)>,
}


/// scripts/land --handover's exit when another handover holds handover.lock.
const BUSY_EXIT: i32 = 7;
const HANDOVER_UNIT: &str = "fleet-land-repin";
const LAND: &str = "scripts/land";
const ADOPT: &str = "scripts/land-lock-adopt";
/// Where a release ships those two (scripts/stage-fleetd), beside the land-census the handover's plan prints.
const SHIPPED_LAND: &str = "lander/land";
const SHIPPED_ADOPT: &str = "lander/land-lock-adopt";

/// The resident land driver as it runs now, and what its canonical unit would start on a restart (unit_land, adopt).
struct Driver { pid: u32, land: String, unit_land: Option<String>, adopt: Option<String>, holds_lock: bool }

/// The sha1 git names a file's content by.
fn blob(path: &Path) -> Result<String, String> {
    let body = fleetd_infra::fs::read_regular(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut raw = format!("blob {}\0", body.len()).into_bytes();
    raw.extend_from_slice(&body);
    Ok(fleetd_infra::crypto::sha1_hex(&raw))
}

/// A file's text, None where there is none; any other failure is said, never read as absent.
fn text(path: &Path) -> Result<Option<String>, String> {
    match fleetd_infra::fs::read_regular(path) {
        Ok(b) => Ok(Some(String::from_utf8_lossy(&b).into_owned())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// The driver driver.pid names: None where no driver ever ran on this queue; why, where it is gone or is no resident.
fn read_driver(q: &Path, unit_dir: &Path) -> Result<Option<Driver>, String> {
    let Some(pid) = text(&q.join("driver.pid"))? else { return Ok(None) };
    let pid: u32 = pid.trim().parse().map_err(|_| "driver.pid names no pid".to_owned())?;
    let gone = || format!("no driver runs (driver.pid {pid} is gone)");
    let line = text(Path::new(&format!("/proc/{pid}/cmdline")))?.ok_or_else(gone)?;
    let words: Vec<&str> = line.split('\0').filter(|w| !w.is_empty()).collect();
    let [_, script, "--resident"] = words[..] else { return Err(format!("pid {pid} is no resident driver")) };
    let (unit_land, adopt) = unit_start(q, unit_dir)?;
    Ok(Some(Driver { pid, land: blob(Path::new(script))?, unit_land, adopt, holds_lock: holds_lock(pid, &q.join("lock"))? }))
}

/// What the driver's canonical unit starts on its next start (a restart, Restart=on-failure, a boot, a waiter that
/// finds it down): its effective ExecStart, the last drop-in of its own that sets one (a handover's
/// zz-land-handover.conf), else its unit file (--install-resident). -> (the scripts/land it runs: the first 12
/// digits of a pinned copy's blob, or the whole blob of a checkout's scripts/land; the land-lock-adopt copy's 12
/// digits). None for what it does not name or cannot be read.
fn unit_start(q: &Path, unit_dir: &Path) -> Result<(Option<String>, Option<String>), String> {
    let named = text(&q.join("resident.script"))?.unwrap_or_default();
    let Some(unit) = named.lines().find_map(|l| l.strip_prefix("unit ")) else { return Ok((None, None)) };
    let unit = unit.trim();
    let unit = unit.split_once("-h").map_or(unit, |(canonical, _)| canonical);   // a handover's sibling unit; the drop-in is the canonical one's
    let dir = unit_dir.join(format!("{unit}.service.d"));
    let mut drops = match fleetd_infra::fs::regular_files(&dir) {
        Ok(files) => files,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    drops.retain(|p| p.extension().is_some_and(|x| x == "conf"));   // in file-name order, as systemd reads them
    drops.reverse();
    drops.push(unit_dir.join(format!("{unit}.service")));   // the unit file, read only when no drop-in sets ExecStart
    for file in &drops {
        let body = text(file)?.unwrap_or_default();
        let Some(start) = body.lines().rev().find_map(|l| l.trim().strip_prefix("ExecStart=")) else { continue };
        let digits = |after: &str| start.split_once(after).and_then(|(_, rest)| rest.get(..12))
            .filter(|b| b.bytes().all(|c| c.is_ascii_hexdigit())).map(str::to_owned);
        let land = digits("/logs/land.pinned.").or_else(|| start.split_whitespace().map(|w| w.trim_matches('"'))
            .find(|w| w.ends_with("/scripts/land")).and_then(|w| blob(Path::new(w)).ok()));
        return Ok((land, digits("/logs/land-lock-adopt.")));
    }
    Ok((None, None))
}

/// Whether pid's fd 9 is lock and its open file description holds the lock (scripts/land's own witness).
fn holds_lock(pid: u32, lock: &Path) -> Result<bool, String> {
    use std::os::unix::fs::MetadataExt;
    let (Ok(fd), Ok(file)) = (std::fs::metadata(format!("/proc/{pid}/fd/9")), std::fs::metadata(lock)) else { return Ok(false) };
    let info = text(Path::new(&format!("/proc/{pid}/fdinfo/9")))?.unwrap_or_default();
    Ok((fd.dev(), fd.ino()) == (file.dev(), file.ino())
        && info.lines().any(|l| l.starts_with("lock:") && l.contains("FLOCK ") && l.contains(&format!(":{} ", file.ino()))))
}

impl Driver {
    fn differs(&self, land: &str, adopt: &str) -> Vec<(&'static str, &str)> {
        let mut out = Vec::new();
        if self.land != land { out.push((LAND, self.land.as_str())); }
        if let Some(u) = self.unit_land.as_deref().filter(|u| !land.starts_with(u) && !self.land.starts_with(u)) { out.push((LAND, u)); }
        if let Some(a) = self.adopt.as_deref().filter(|a| !adopt.starts_with(a)) { out.push((ADOPT, a)); }
        out
    }

    /// Its unit's next start, when it is another lander than the driver runs now.
    fn unit_lags(&self, land: &str) -> Option<&str> {
        self.unit_land.as_deref().filter(|u| !land.starts_with(u))
    }
}

/// What this follow invocation saw, for the repin's wait: its clock, whether it picked the live release as an ordinary
/// follow (only that starts a wait), and whether it saw a cure (`Urgency`: a p0 land in the range or a break-glass intent),
/// which drops a wait standing from an earlier tick.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RepinTick { pub now: u64, pub ordinary: bool, pub urgent: bool }

/// Save before starting the handover so a follower that dies in it has still spent the try.
pub(crate) fn converge(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut LandRepin, live: &str, tick: RepinTick, save: &mut dyn FnMut(&LandRepin) -> Result<(), String>) -> String {
    if !s.enabled || !s.land_repin.enabled { return String::new(); }
    match step(s, host, state, live, tick, save) {
        Ok(said) | Err(said) if said.is_empty() => said,
        Ok(said) | Err(said) => format!("; land driver: {said}"),
    }
}

/// The most of an `ahead.<pid>.ids` file read: one line of ticket ids, a train's worth (fab_alarm's bound).
const AHEAD_IDS_MAX_BYTES: u64 = 65536;

/// The gate ahead scripts/land composed for `pid` and is still holding: the same files its own `stack_riding` reads
/// (`ahead.<pid>.ids`, a live pid, no `.drop` beside it). -> the ids, empty when nothing stands. The read is regular and
/// bounded; a missing or unreadable file grants nothing (as fab_alarm's reader, which defaults it).
fn gate_ahead_ids(q: &Path, pid: u32) -> Vec<String> {
    let file = q.join(format!("ahead.{pid}.ids"));
    if q.join(format!("ahead.{pid}.drop")).exists() || !fleetd_infra::proc::pid_alive(pid) { return Vec::new(); }
    let Ok((body, _)) = fleetd_infra::fs::read_no_follow(&file, AHEAD_IDS_MAX_BYTES, false) else { return Vec::new() };
    String::from_utf8_lossy(&body).split_whitespace().map(str::to_owned).collect()
}

/// The tickets a train gate of `pid` is gating now: scripts/land's own claims (`inflight_claim train`), one empty
/// `inflight/<pid>/train.<ticket>` each, read as its ticket_riding and has_inflight read them (a live pid). Pre-gate claims
/// are not counted. A missing or unreadable directory grants nothing.
fn train_gate_ids(q: &Path, pid: u32) -> Vec<String> {
    if !fleetd_infra::proc::pid_alive(pid) { return Vec::new(); }
    let Ok(files) = fleetd_infra::fs::regular_files(&q.join("inflight").join(pid.to_string())) else { return Vec::new() };
    files.iter().filter_map(|p| p.file_name()?.to_str()?.strip_prefix("train.").map(str::to_owned)).collect()
}

/// The gate in flight on the driver, in words, or None: its train gate first, then its gate ahead.
fn gate_in_flight(q: &Path, pid: u32) -> Option<String> {
    let train = train_gate_ids(q, pid);
    if !train.is_empty() { return Some(format!("a train gate of {} ticket(s) (inflight/{pid}/train.*)", train.len())); }
    let ahead = gate_ahead_ids(q, pid);
    (!ahead.is_empty()).then(|| format!("a gate ahead of {} ticket(s) (ahead.{pid}.ids)", ahead.len()))
}

fn step(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut LandRepin, live: &str, tick: RepinTick, save: &mut dyn FnMut(&LandRepin) -> Result<(), String>) -> Result<String, String> {
    // LAND_QUEUE_DIR: the directory of the ledger the lander writes beside its driver.pid and lock.
    let q = s.land_runs.parent().ok_or("release.follow.land_runs names no queue directory")?;
    let Some(now) = read_driver(q, &s.unit_dir)? else { return Ok(String::new()) };
    let release = s.estate_root.join("releases").join(live);
    let (land, adopt) = (blob(&release.join(SHIPPED_LAND))?, blob(&release.join(SHIPPED_ADOPT))?);
    let wanted = (land.clone(), adopt.clone());
    let differs = now.differs(&land, &adopt);
    if differs.is_empty() {
        // Settlement clears any hold: the driver runs the release's lander again, nothing is owed.
        state.settled = Some(wanted);
        state.why = None;
        state.deferred = None;
        return Ok(String::new());
    }
    let restarts = now.unit_lags(&land).map(|u| format!(" (its unit restarts on {})", short(u))).unwrap_or_default();
    let runs = format!("pid {} runs {}{restarts}, release {} ships {}", now.pid, short(&now.land), short(live), short(&land));
    if state.settled.as_ref() == Some(&wanted) {
        return Ok(format!("{runs}; changed by hand since it ran this release's lander, so left until a release ships another"));
    }
    if state.release != live { (state.release, state.tries, state.why) = (live.to_owned(), 0, None); }
    if state.tries > s.land_repin.retries {
        return Ok(format!("{runs}; {} tries failed for this release ({})", state.tries, state.why.as_deref().unwrap_or("no reason recorded")));
    }
    for (path, running) in &differs {
        // A main newer than this release may have been handed over by hand: only a lander this release grew out of is replaced.
        let (code, out) = host.run(&["env", "GIT_CONFIG_GLOBAL=/dev/null", "git", "-C", &s.repo.display().to_string(), "log", "-m", "--full-history", "-1",
            "--format=%H", &format!("--find-object={running}"), live, "--", path].map(str::to_owned), &s.repo);
        if code != 0 || out.trim().is_empty() {
            return Ok(format!("{runs}; its {path} {} is not in this release's history (newer, or pinned by hand), so left", short(running)));
        }
    }
    let busy = || Ok(format!("{runs}; another handover runs, so this one waits for a later tick"));
    match fleetd_infra::fs::LockGuard::try_exclusive(&q.join("handover.lock")) {
        Ok(free) => drop(free),   // scripts/land --handover takes it itself
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return busy(),
        Err(e) => return Err(format!("{runs}; handover.lock: {e}")),
    }
    // Check after the handover lock. A busy handover or a retry must not start a second wait.
    let max = s.land_repin.gate_wait_max_s;
    let at = tick.now;
    let mut said = String::new();
    match &state.deferred {
        // A wait standing from an earlier tick holds while its gate does, no cure is seen and its target is still live.
        // Timestamps from a backward clock step or corrupt state fail closed; a lowered gate_wait_max_s caps the bound.
        Some((target, since, until)) if *until > 0 && target == live => {
            if at < *since || *until < *since {
                said = format!("the saved wait ({since}..{until}) is invalid at clock {at}, so the handover runs now; ");
            } else {
                let waited = at - *since;
                let cap = (*until).min(since.saturating_add(max));
                match gate_in_flight(q, now.pid) {
                    _ if tick.urgent => said = format!("a cure is seen after the handover waited {waited} s for a gate, so it runs now; "),
                    None => said = format!("the gate the handover waited {waited} s for is answered; "),
                    Some(_) if at >= cap || max == 0 => said = format!("the handover waited {waited} s for a gate still in flight, past release.follow.land_repin_gate_wait_max_s {max}, so it runs anyway; "),
                    Some(gate) => return Ok(format!("{runs}; {gate} is in flight on pid {}, so the handover to release {} waits: {waited} s waited of release.follow.land_repin_gate_wait_max_s {max}",
                        now.pid, short(live))),
                }
            }
        }
        Some(_) => {}
        None if tick.ordinary && !tick.urgent && max > 0 && state.tries == 0 && now.holds_lock => {
            if let Some(gate) = gate_in_flight(q, now.pid) {
                state.deferred = Some((live.to_owned(), at, at.saturating_add(max)));
                save(state)?;
                return Ok(format!("{runs}; {gate} is in flight on pid {}, so the handover to release {} waits: 0 s waited of release.follow.land_repin_gate_wait_max_s {max}",
                    now.pid, short(live)));
            }
        }
        None => {}
    }
    // Once we proceed, consume any remaining wait but retain its marker until settlement. Even
    // exit 7 (which refunds the try) must not let a later ordinary tick renew an interrupted wait.
    if let Some((_, _, until)) = &mut state.deferred { *until = 0; }
    state.tries += 1;
    save(state)?;
    let (code, out) = host.run(&handover_argv(s, q, &release.join(SHIPPED_LAND)), &s.repo);
    if code == BUSY_EXIT {
        state.tries -= 1;
        return busy().map(|b: String| format!("{said}{b}"));
    }
    let mut read = read_driver(q, &s.unit_dir);
    let ok = |d: &Result<Option<Driver>, String>| matches!(d, Ok(Some(d)) if d.holds_lock && d.differs(&land, &adopt).is_empty());
    for _ in 0..if code == 0 { s.land_repin.readback_s } else { 0 } {
        if ok(&read) { break; }
        host.sleep(1);
        read = read_driver(q, &s.unit_dir);
    }
    let after = match &read {
        Ok(Some(d)) => format!("pid {} runs {}{} and {} the lock", d.pid, short(&d.land),
            d.unit_lags(&land).map(|u| format!(" (its unit restarts on {})", short(u))).unwrap_or_default(), if d.holds_lock { "holds" } else { "does not hold" }),
        Ok(None) => "no driver.pid".to_owned(),
        Err(e) => e.clone(),
    };
    if ok(&read) {
        (state.settled, state.why) = (Some(wanted), None);
        // A successful readback settles this repin: the hold that deferred it is over, so it is cleared here rather than
        // waiting for the driver to be read as equal again on a later tick.
        state.deferred = None;
        return Ok(format!("{said}handed over from {} to {}: {after}", short(&now.land), short(&land)));
    }
    // The page carries the reason, never the command's output (it can name a private remote); the follow line keeps both.
    let why = format!("{}; now {after}", exit_means(code));
    state.why = Some(why.clone());
    let tail: String = { let t = out.trim(); t.chars().skip(t.chars().count().saturating_sub(400)).collect() };
    Err(format!("{said}handover failed ({why}){}; it said: {tail}", page(s, host, state, live, &land, &why)))
}

/// scripts/land --handover's exits, in words (its handover_bridge).
fn exit_means(code: i32) -> String {
    let means = match code {
        0 => "it said done and the driver does not read back",
        2 => "refused before anything was stopped",
        3 => "the lock could not be adopted, so nothing was stopped",
        5 => "the new lander gave no witness and the old copy is back",
        6 => "neither the new lander nor the old copy gave a witness; the unit was put back as it was",
        _ => "it ended early or past release.follow.land_repin_timeout_s",
    };
    format!("exit {code}: {means}")
}

/// The release's own scripts/land --handover, from the checkout the driver works in, in a unit of its own.
fn handover_argv(s: &ReleaseFollowerSettings, q: &Path, land: &Path) -> Vec<String> {
    ["systemd-run", "--user", "--quiet", "--wait", "--collect", "--pipe", &format!("--unit={HANDOVER_UNIT}"),
        "-p", &format!("RuntimeMaxSec={}", s.land_repin.timeout_s), &format!("--working-directory={}", s.repo.display()),
        "-E", "PATH", "-E", "LAND_HANDOVER_APPLY=1", "-E", &format!("LAND_QUEUE_DIR={}", q.display()),
        "--", "bash", &land.display().to_string(), "--handover"].map(str::to_owned).to_vec()
}

/// One page a release, retried only while it did not post.
fn page(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut LandRepin, live: &str, land: &str, why: &str) -> String {
    if state.paged.as_deref() == Some(live) { return String::new(); }
    let seat = s.land_repin.page_seat.trim();
    if seat.is_empty() { return "; nobody paged: land.red_cap.lead and release.lag_page_seat name no seat".to_owned(); }
    let text = format!("P0 the land driver was not handed over to release {}'s scripts/land {}: {why}. Every land runs the older lander until it is. \
        By hand, from {}: LAND_HANDOVER_APPLY=1 bash {}/releases/{live}/{SHIPPED_LAND} --handover (without LAND_HANDOVER_APPLY it prints the plan).",
        short(live), short(land), s.repo.display(), s.estate_root.display());
    match host.page_lag(seat, &text, &format!("land-repin/{}", short(live))) {
        Ok(()) => { state.paged = Some(live.to_owned()); format!("; paged {seat}") }
        Err(e) => format!("; the page to {seat} did not post: {e}"),
    }
}
