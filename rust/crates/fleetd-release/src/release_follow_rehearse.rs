//! The release follower's revert-rehearsal step.
//!
//! The release live now is rehearsed after it goes live, beside the land driver's repin (release_follow_repin.rs), the
//! follower's other step on the live release: on a follow tick with no activation pending, when the live record holds no
//! row naming this release within a day (EVERY_S), the release's own lander/land-revert-live is
//! started in a transient unit of its own (systemd-run, no wait, RuntimeMaxSec bounded), so a follow tick never waits on
//! it. That script submits the rehearsal as one fab job on the release's tree (fab places it; never the hub) and appends its
//! row, with the release, to the live record. One start per release within the bound (follow-state.json
//! revert_rehearsal): a start that fails, a release that ships no script, or a unit that ends with no row appends one row of
//! outcome "error" with why, never a pass, and is not started again until the bound passes or another release is live.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::release_follower::{short, Host, ReleaseFollowerSettings};

/// The step's settings (catalog key release.follow.revert_rehearsal).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevertRehearsalSettings {
    /// release.follow.revert_rehearsal: off, nothing is read, started or written.
    pub enabled: bool,
    /// How long one release's row (or its start) stands before it is rehearsed again (EVERY_S; a test's own).
    #[serde(default = "RevertRehearsalSettings::default_every_s")]
    pub every_s: u64,
}

impl RevertRehearsalSettings {
    /// A day: well inside land.front.revert_proof_days (7 by default), so a release that stays live keeps its proof fresh.
    pub const EVERY_S: u64 = 86_400;
    /// The unit's RuntimeMaxSec: the fab job builds the release's fleetd and drives two rehearsal worlds.
    pub const TIMEOUT_S: u64 = 7_200;

    fn default_every_s() -> u64 { Self::EVERY_S }

    pub fn off() -> Self { Self { enabled: false, every_s: Self::EVERY_S } }
    pub fn on() -> Self { Self { enabled: true, every_s: Self::EVERY_S } }
}

/// What the step remembers between ticks (follow-state.json revert_rehearsal): the last start.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RevertRehearsal {
    #[serde(default)] pub release: String,
    #[serde(default)] pub at: u64,
    /// The start ended without a row and its error row is written.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")] pub ended: bool,
}

pub const UNIT: &str = "fleet-revert-rehearsal";
/// How far a node's clock (the row's `at`) may run behind the hub's (the start's) and the row still count for the start.
const CLOCK_SKEW_S: u64 = 600;
/// How far ahead of `now` a row's `at` may sit and still count (matching scripts/land front_read / revert_proof `max_ts`).
const FUTURE_SKEW_S: u64 = 300;
pub const RECORD: &str = "trunk-keeper.revert-rehearsals.jsonl";
/// Where a release ships the caller (scripts/stage-fleetd, beside the lander).
pub const SHIPPED: &str = "lander/land-revert-live";

/// The live record's directory: the trunk keeper's state directory for the repo the live release was judged against (its
/// manifest's home_repo, else the follower's checkout), under the fab home; the one scripts/land keeper_state_dir reads.
pub fn record_dir(s: &ReleaseFollowerSettings, live: &str) -> Option<PathBuf> {
    let fab = s.fab_home.clone().or_else(fleetd_infra::fabhome::fab_home)?;
    let door = crate::door::DoorSettings::default();
    let home = crate::releaselag::home_repo(&s.estate_root, live, &door).unwrap_or_else(|| s.repo.clone());
    Some(crate::releaselag::repo_state_dir(&fab, &home).join(".state"))
}

/// The newest unbroken (`break` absent or `"none"`), non-future (`at <= now + FUTURE_SKEW_S`) row in `file`: `(at, release)`.
/// Matches scripts/land revert_proof's `max_by(.at)` selection, so a newer failure on another release is never hidden by an
/// older pass for `live`, and a broken-on-purpose or future-stamped row never suppresses a real rehearsal.
fn newest_unbroken(file: &Path, now: u64) -> Result<Option<(u64, String)>, String> {
    let body = match fleetd_infra::fs::read_regular(file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", file.display())),
    };
    let max_ts = now.saturating_add(FUTURE_SKEW_S);
    Ok(String::from_utf8_lossy(&body).lines()
        // fail-open-allow: a line that does not parse names no release, as front_read's fromjson? skips it
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|r| r.get("break").and_then(serde_json::Value::as_str).unwrap_or("none") == "none")
        .filter_map(|r| {
            let at = r.get("at").and_then(serde_json::Value::as_f64).filter(|a| a.is_finite() && *a >= 0.0)? as u64;
            if at > max_ts { return None; }
            let rel = r.get("release").and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
            Some((at, rel))
        })
        .max_by_key(|(at, _)| *at))
}

fn unit_active(host: &mut dyn Host, repo: &Path) -> bool {
    let (code, out) = host.run(&["systemctl", "--user", "is-active", &format!("{UNIT}.service")].map(str::to_owned), repo);
    code == 0 || matches!(out.trim(), "active" | "activating" | "reloading" | "deactivating")
}

/// Append one row of outcome "error" naming the release and why: never a pass.
fn error_row(file: &Path, live: &str, now: u64, why: &str) -> Result<(), String> {
    use std::io::Write;
    let row = serde_json::json!({"at": now, "outcome": "error", "why": why, "release": live, "tree": live, "job": null,
        "by": "release follower (release_follow_rehearse.rs)"});
    let mut f = fleetd_infra::fs::open_no_follow(file, std::fs::OpenOptions::new().append(true).create(true), false)
        .map_err(|e| format!("{}: {e}", file.display()))?;
    writeln!(f, "{row}").map_err(|e| format!("{}: {e}", file.display()))
}

/// The release's own land-revert-live, in a unit of its own, not waited on.
pub fn start_argv(s: &ReleaseFollowerSettings, script: &Path, dir: &Path, live: &str) -> Vec<String> {
    let fab = dir.parent().and_then(Path::parent).map(|p| p.display().to_string()).unwrap_or_default();
    ["systemd-run", "--user", "--quiet", "--collect", &format!("--unit={UNIT}"),
        "-p", &format!("RuntimeMaxSec={}", RevertRehearsalSettings::TIMEOUT_S), &format!("--working-directory={}", s.repo.display()),
        "-E", "PATH", "-E", &format!("FAB_HOME={fab}"),
        "--", "bash", &script.display().to_string(), &dir.display().to_string(), live, &s.repo.display().to_string()]
        .map(str::to_owned).to_vec()
}

/// One follow tick's step on the live release: what it did, in the follow line's words ("" when nothing is owed).
pub fn converge(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut RevertRehearsal, live: &str, now: u64,
    save: &mut dyn FnMut(&RevertRehearsal) -> Result<(), String>) -> String {
    if !s.enabled || !s.revert_rehearsal.enabled { return String::new(); }
    match step(s, host, state, live, now, save) {
        Ok(said) | Err(said) if said.is_empty() => said,
        Ok(said) | Err(said) => format!("; revert rehearsal: {said}"),
    }
}

fn step(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut RevertRehearsal, live: &str, now: u64,
    save: &mut dyn FnMut(&RevertRehearsal) -> Result<(), String>) -> Result<String, String> {
    let dir = record_dir(s, live).ok_or("no fab home, so the live revert-rehearsal record has no place")?;
    if !dir.is_dir() { return Err(format!("{} is no directory, so no row can be written", dir.display())); }
    let file = dir.join(RECORD);
    let every = s.revert_rehearsal.every_s.max(1);
    let fresh = |at: u64| now < at.saturating_add(every);
    let newest = newest_unbroken(&file, now)?;
    if newest.as_ref().is_some_and(|(at, rel)| rel == live && fresh(*at)) { return Ok(String::new()); }
    if state.release == live && fresh(state.at) {
        if state.ended { return Ok(String::new()); }
        if unit_active(host, &s.repo) { return Ok(String::new()); }   // running; its row follows
        // Re-read after is-active (the unit may have appended its row and exited since the top check),
        // allowing CLOCK_SKEW_S behind this start.
        if newest_unbroken(&file, now)?.is_some_and(|(at, rel)| rel == live && at.saturating_add(CLOCK_SKEW_S) >= state.at) {
            return Ok(String::new());
        }
        state.ended = true;
        save(state)?;
        let why = format!("{UNIT} started at {} for release {} ended with no row", state.at, short(live));
        error_row(&file, live, now, &why)?;
        return Err(why);
    }
    // Wait without touching state or writing an error row if the transient unit is still running for a prior release:
    // otherwise systemd-run fails ("already exists") and poisons the new release for a full day.
    if unit_active(host, &s.repo) {
        let prev = if state.release.is_empty() { "another" } else { short(&state.release) };
        return Ok(format!("{UNIT} still running for release {prev}; waiting to rehearse {}", short(live)));
    }
    *state = RevertRehearsal { release: live.to_owned(), at: now, ended: false };
    let script = s.estate_root.join("releases").join(live).join(SHIPPED);
    if !script.is_file() {
        state.ended = true;
        save(state)?;
        let why = format!("release {} ships no {SHIPPED}", short(live));
        error_row(&file, live, now, &why)?;
        return Err(why);
    }
    // Save before starting it, so a follower that dies here has still spent the start.
    save(state)?;
    let (code, out) = host.run(&start_argv(s, &script, &dir, live), &s.repo);
    if code != 0 {
        state.ended = true;
        save(state)?;
        let tail: String = { let t = out.trim(); t.chars().skip(t.chars().count().saturating_sub(300)).collect() };
        let why = format!("systemd-run exit {code} did not start {UNIT}: {tail}");
        error_row(&file, live, now, &why)?;
        return Err(why);
    }
    Ok(format!("started {UNIT} for release {} (one fab job; its row goes to {})", short(live), file.display()))
}
