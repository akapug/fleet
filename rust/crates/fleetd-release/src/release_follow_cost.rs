//! What a release costs beside the one before it, measured apart from the hub, when the hub itself could not settle it.
//!
//! When a version's calls read dearer than those of the version before (release_follow_watch.rs CostByKind), the release's own
//! lander/release-cost-live is started in a transient unit (systemd-run, never waited on). It submits one fab job,
//! go/staging/launch.sh cost: both releases' fronts at once on one node, the same calls, one age, with a control and a plant.
//! Its one row goes to <estate>/release-cost.jsonl, and every follow line of the next day says it. ADVICE: it starts after
//! the watch has acted, and no verdict and no failure here holds, delays or reverts a flip.
//!
//! It adds no load to a full line. The job has fab's lowest class (STAGING_COST_PRIORITY: placed only while nothing of a
//! higher class waits), ONE measurement exists at a time (one unit name: a release that asks while another's waits or runs is
//! noted "not measured" and never queued), and it ends by itself: LIMIT_S after its start the script cancels its job, waiting
//! or running.

use std::path::Path;

use crate::release_follower::{short, Host, ReleaseFollowerSettings};

pub const RECORD: &str = "release-cost.jsonl";
/// Where a release ships the caller (scripts/stage-fleetd, beside the lander).
pub const SHIPPED: &str = "lander/release-cost-live";
pub const UNIT: &str = "fleet-release-cost";
/// How long one measurement may wait and run before its script cancels its job: past it the release has long been judged live.
pub const LIMIT_S: u64 = 7_200;
/// The unit's RuntimeMaxSec: the limit, and time for the script to cancel the job and write its row.
const UNIT_S: u64 = LIMIT_S + 600;
/// How long the newest measurement is said.
const SAID_S: u64 = 86_400;
/// The record's tail a tick reads: a row is under 1 KiB, so this is some 60 releases.
const TAIL_BYTES: u64 = 64 << 10;

/// The newest row that is `of` something, or why none reads.
fn row(s: &ReleaseFollowerSettings, of: impl Fn(&serde_json::Value) -> bool) -> Result<Option<serde_json::Value>, String> {
    let path = s.estate_root.join(RECORD);
    let raw = match fleetd_infra::filecache::read_tail(&path, TAIL_BYTES) {
        Ok((raw, _)) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    Ok(raw.split(|b| *b == b'\n').rev()
        // fail-open-allow: the tail's first line may be cut and a torn line names no release; advice only
        .filter_map(|l| serde_json::from_slice::<serde_json::Value>(l).ok())
        .find(of))
}

/// The follower's own row, beside the script's: a measurement started, or a release that gets none.
fn note(s: &ReleaseFollowerSettings, live: &str, sha: &str, now: u64, verdict: &str, line: &str) -> Result<(), String> {
    use std::io::Write;
    let path = s.estate_root.join(RECORD);
    let row = serde_json::json!({"at": now, "release": sha, "beside": live, "verdict": verdict, "line": line, "job": null, "exit": null});
    let mut f = fleetd_infra::fs::open_no_follow(&path, std::fs::OpenOptions::new().append(true).create(true), false)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let line = format!("{row}\n");
    f.write_all(line.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))
}

/// The measurement of `sha` beside `previous`, the release before it, started once, or noted as not measured. -> its words
/// for the follow line ("" when off or when the release has its row already).
pub fn start(s: &ReleaseFollowerSettings, host: &mut dyn Host, previous: &str, sha: &str, now: u64) -> String {
    if !s.cost_cleanroom { return String::new(); }
    match row(s, |r| r["release"] == sha) {
        Ok(None) => {}
        Ok(Some(_)) => return String::new(),
        // With no record to read, a start could be the second for one release.
        Err(e) => return format!("; cost: not measured: {e}"),
    }
    let releases = s.estate_root.join("releases");
    let script = releases.join(sha).join(SHIPPED);
    let why = if !script.is_file() {
        format!("not measured: release {} ships no {SHIPPED}", short(sha))
    } else if unit_active(host, &s.repo, UNIT) {
        "not measured: another release's measurement still waits or runs, and only one does at a time".to_owned()
    } else {
        // The row first: a start with no row would be made again by the next watch that asks for this release.
        if let Err(e) = note(s, previous, sha, now, "measuring", "being measured on fab") { return format!("; cost: not measured: {e}"); }
        let mut words = [script.as_path(), &s.estate_root.join(RECORD), &releases.join(previous), &releases.join(sha), &s.repo]
            .map(|p: &Path| p.display().to_string()).to_vec();
        words.push(LIMIT_S.to_string());
        match host.run(&unit_argv(s, UNIT, UNIT_S, &words), &s.repo) {
            (0, _) => return format!("; cost: {} beside {} is measured on fab when it has room ({UNIT}; advice, nothing waits on it)", short(sha), short(previous)),
            (code, out) => format!("not measured: {UNIT} did not start (exit {code}): {}", out.trim().chars().take(200).collect::<String>()),
        }
    };
    let unwritten = note(s, previous, sha, now, "not measured", &why).err().map(|e| format!(" ({e})")).unwrap_or_default();
    format!("; cost: {why}{unwritten}")
}

/// The newest measurement of the last day, for every follow line ("" when off or when there is none).
pub fn said(s: &ReleaseFollowerSettings, now: u64) -> String {
    if !s.cost_cleanroom { return String::new(); }
    let r = match row(s, |r| r["at"].as_u64().is_some_and(|at| at.saturating_add(SAID_S) >= now)) {
        Ok(None) => return String::new(),
        Ok(Some(r)) => r,
        Err(e) => return format!("; cost: unread: {e}"),
    };
    let of = short(r["release"].as_str().unwrap_or("an unnamed release")).to_owned();
    if r["verdict"] == "measuring" && now > r["at"].as_u64().unwrap_or(0).saturating_add(UNIT_S) {
        return format!("; cost of {of}: not decidable: its measurement ended with no row");
    }
    let job = r["job"].as_str().map(|j| format!(" ({j})")).unwrap_or_default();
    format!("; cost of {of}: {}{job}", r["line"].as_str().unwrap_or("a row with no line"))
}

fn unit_active(host: &mut dyn Host, repo: &Path, unit: &str) -> bool {
    let (code, out) = host.run(&["systemctl", "--user", "is-active", &format!("{unit}.service")].map(str::to_owned), repo);
    code == 0 || matches!(out.trim(), "active" | "activating" | "reloading" | "deactivating")
}

/// A release's own script and its arguments (`words`), run by bash in the transient unit `unit` for at most `limit_s`.
fn unit_argv(s: &ReleaseFollowerSettings, unit: &str, limit_s: u64, words: &[String]) -> Vec<String> {
    let fab = s.fab_home.clone().or_else(fleetd_infra::fabhome::fab_home).map(|p| p.display().to_string()).unwrap_or_default();
    bash_unit(s, unit, limit_s, &fab, words)
}

fn bash_unit(s: &ReleaseFollowerSettings, unit: &str, limit_s: u64, fab: &str, words: &[String]) -> Vec<String> {
    let mut argv = ["systemd-run", "--user", "--quiet", "--collect", &format!("--unit={unit}"),
        "-p", &format!("RuntimeMaxSec={limit_s}"), &format!("--working-directory={}", s.repo.display()),
        "-E", "PATH", "-E", &format!("FAB_HOME={fab}"), "--", "bash"].map(str::to_owned).to_vec();
    argv.extend_from_slice(words);
    argv
}
