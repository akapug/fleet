//! The release follower's staging proof of each release it made live: one run per promoted release, never one per
//! landed commit. On a follow tick with no activation pending, a live release not yet proven starts
//! go/staging/launch.sh live in a transient unit of its own, never waited on: one background fab job off the hub
//! that runs the release's own files, with the timer sweep and the no-Python witness. At most
//! release.follow.release_proof_per_day starts in 24 h; 0 turns it off.
//!
//! The unit appends one row to the record when the job ends: {release, at, exit, job, end}, end being "pass", "red" (the
//! release's own run judged it, or the checks leg did) or "none" (nothing judged it: a refused launch, a lost job, a
//! set-up fault, a red of the reference). The last STARTED release is judged whatever is live by then. A red is paged
//! once. A run that left no verdict (no row and no unit, or "none") is started once more, then paged as "no result". A
//! release the daily limit passes over gets one row, end "passed_over".
//!
//! The same job also runs the whole checks suite over the release's own tree, `checks/run --base` the release
//! proved before it (proved_before: the newest pass-or-red row of the record for another release whose checks leg
//! did not go red; none on the first proof, and the leg is skipped): main's own check keeps a clock now that the
//! lander is gone. A checks red is the proof's red, said "proof: checks red", and does not advance the base.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

use crate::release_follower::{short, Host, ReleaseFollowerSettings};

/// What the step remembers between ticks (follow-state.json release_proof).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReleaseProof {
    /// The release the last start proves, and when that start was.
    #[serde(default)] pub release: String,
    #[serde(default)] pub started: u64,
    /// Every start of the last 24 h.
    #[serde(default)] pub starts: Vec<u64>,
    /// The last start has had its verdict, or its "no result" page.
    #[serde(default)] pub settled: bool,
    /// The last start was the one retry.
    #[serde(default)] pub retried: bool,
    /// The release whose passed-over row is written.
    #[serde(default, skip_serializing_if = "String::is_empty")] pub passed_over: String,
}

pub const UNIT: &str = "fleet-release-proof";
/// The record, beside follow-state.json: {"release", "at", "exit"} per run that ended.
pub const RECORD: &str = "release-proof.jsonl";
/// The unit's RuntimeMaxSec: a background job can wait in line for hours before it runs.
const TIMEOUT_S: u64 = 43_200;
const DAY_S: u64 = 86_400;

/// The unit: the checkout's launch.sh on the release directory, its output kept beside the record, then the row.
pub fn start_argv(s: &ReleaseFollowerSettings, live: &str, record: &Path, checks_base: &str) -> Vec<String> {
    let release = s.estate_root.join("releases").join(live);
    // The last run's log goes first: a run that could not write its own must not be read off the old one.
    let run = r#"rm -f "$4" || { printf '{"release":"%s","at":%s,"exit":1,"job":"","end":"none"}\n' "$2" "$(date +%s)" >>"$3"; exit 1; }
sh go/staging/launch.sh live "$1" >"$4" 2>&1; rc=$?; cat "$4"
job=$(grep -o 'job_[0-9a-f]\{24\}' "$4" | head -n 1)
checks=skip
! grep -qx 'proof: checks passed' "$4" || checks=pass
! grep -qx 'proof: checks red' "$4" || checks=red
end=none
! grep -qx 'proof: release red' "$4" || end=red
! grep -qx 'proof: checks red' "$4" || end=red
[ "$rc" != 0 ] || ! grep -qx 'proof: release passed' "$4" || end=pass
printf '{"release":"%s","at":%s,"exit":%s,"job":"%s","end":"%s","checks":"%s"}\n' "$2" "$(date +%s)" "$rc" "$job" "$end" "$checks" >>"$3"
exit $rc"#;
    let checks_base = format!("STAGING_LIVE_CHECKS_BASE={checks_base}");
    ["systemd-run", "--user", "--quiet", "--collect", &format!("--unit={UNIT}"),
        "-p", &format!("RuntimeMaxSec={TIMEOUT_S}"), &format!("--working-directory={}", s.repo.display()), "-E", "PATH",
        "-E", checks_base.as_str(), "--", "sh", "-c", run, UNIT, &release.display().to_string(), live,
        &record.display().to_string(), &record.with_extension("log").display().to_string()]
        .map(str::to_owned).to_vec()
}

/// The release proved before `release`: the newest record row with a real verdict (pass or red) for another release
/// whose checks leg did not go red. `checks/run --base` it inside the proof's job covers every commit landed since,
/// while holding the base across a checks-red release so its ratcheted findings are not bleached on the next proof;
/// "" when the record holds none (the first proof, or a record that never judged: none, passed_over and paged rows
/// prove nothing).
fn proved_before(record: &Path, release: &str) -> String {
    let Ok(body) = fleetd_infra::fs::read_regular(record) else { return String::new() }; // fail-open-allow: no record names no base, and the leg is skipped
    String::from_utf8_lossy(&body).lines().filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|r| match (r["release"].as_str(), r["end"].as_str(), r["checks"].as_str()) {
            (Some(of), Some("pass" | "red"), checks) if of != release && checks != Some("red") => Some(of.to_owned()),
            _ => None,
        })
        .next_back()
        .unwrap_or_default()
}

/// The row of the run of `release` started at `since`, when it left one.
fn run_row(record: &Path, release: &str, since: u64) -> Option<Value> {
    // No readable record is no row: retried, then paged as "no result", never a pass.
    let body = fleetd_infra::fs::read_regular(record).ok()?; // fail-open-allow: no record reads as no verdict, which pages
    String::from_utf8_lossy(&body).lines().rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|r| r["release"] == release && r["end"] != "passed_over" && r["end"] != "paged" && r["at"].as_u64().is_some_and(|at| at >= since))
}

/// The checks leg's own last lines (checks/runners.go): whose change each file it names is, so the page says who cures it.
fn whose(log: &Path) -> String {
    let body = fleetd_infra::fs::read_regular(log).unwrap_or_default(); // fail-open-allow: the page names the log itself
    let text = String::from_utf8_lossy(&body);
    let mut said: Vec<&str> = text.lines().filter_map(|l| l.trim().strip_prefix("WHOSE ")).collect();
    let more = said.len().saturating_sub(5);
    said.truncate(5);
    if said.is_empty() { return String::new(); }
    format!("; whose: {}{}", said.join("; "), if more > 0 { format!("; and {more} more") } else { String::new() })
}

/// A proof's page reached a seat: the row the board reads that from. -> why it could not be written.
pub fn record_paged(state_dir: &Path, release: &str) -> Result<(), String> {
    append(&state_dir.join(RECORD), &serde_json::json!({"release": release, "end": "paged"}))
}

fn append(record: &Path, row: &Value) -> Result<(), String> {
    std::fs::OpenOptions::new().create(true).append(true).open(record) // fail-open-allow: an append whose error is carried out below
        .and_then(|mut f| std::io::Write::write_all(&mut f, format!("{row}\n").as_bytes()))
        .map_err(|e| format!("{}: {e}", record.display()))
}

/// One follow tick's step: what it did, in the follow line's words ("" when nothing is owed), and the page it owes, as
/// (release, words).
pub fn converge(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut ReleaseProof, state_dir: &Path, live: &str, now: u64,
    save: &mut dyn FnMut(&ReleaseProof) -> Result<(), String>) -> (String, Option<(String, String)>) {
    if !s.enabled { return (String::new(), None); }
    let record: PathBuf = state_dir.join(RECORD);
    let mut page = None;
    let said = step(s, host, state, &record, live, now, save, &mut page).unwrap_or_else(|why| why);
    (if said.is_empty() { said } else { format!("; release proof: {said}") }, page)
}

#[allow(clippy::too_many_arguments)]
fn step(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut ReleaseProof, record: &Path, live: &str, now: u64,
    save: &mut dyn FnMut(&ReleaseProof) -> Result<(), String>, page: &mut Option<(String, String)>) -> Result<String, String> {
    state.starts.retain(|at| now < at.saturating_add(DAY_S));
    let spent = state.starts.len() as u64 >= s.release_proof_per_day;
    let limit = format!("{} run(s) started in the last 24 h (release.follow.release_proof_per_day {})", state.starts.len(), s.release_proof_per_day);
    if !state.release.is_empty() && !state.settled {
        // Ask the unit before reading: a row written between the two is then read, not lost.
        let running = active(s, host);
        let row = run_row(record, &state.release, state.started);
        let end = row.as_ref().and_then(|r| r["end"].as_str()).unwrap_or_default();
        let of = state.release.clone();
        if end == "pass" {
            state.settled = true;
        } else {
            let job = row.as_ref().and_then(|r| r["job"].as_str()).filter(|j| !j.is_empty()).unwrap_or("none named");
            let log = record.with_extension("log");
            if end == "red" {
                state.settled = true;
                *page = Some((of.clone(), format!("the staging proof of release {} went red (fab job {job}): {}{}", short(&of), log.display(), whose(&log))));
                return Ok(format!("{} is red", short(&of)));
            }
            if row.is_none() && running {
                return Ok(if of == live { String::new() } else { format!("{} waits for the run of {}", short(live), short(&of)) });
            }
            // With the day's starts spent there is no retry to wait for: the page goes now.
            if !state.retried && !spent {
                return start(s, host, state, record, &of, true, now, save).map(|()| format!("{} left no verdict: started {UNIT} once more", short(&of)));
            }
            state.settled = true;
            let ended = row.as_ref().map_or_else(|| "no row".to_owned(), |r| format!("exit {}", r["exit"]));
            *page = Some((of.clone(), format!("the staging proof of release {} ended with no result, which says nothing about the release (fab job {job}, {ended}): journalctl --user -u {UNIT}, {}", short(&of), log.display())));
            return Ok(format!("{} has no result", short(&of)));
        }
    }
    if s.release_proof_per_day == 0 || state.release == live { return Ok(String::new()); }
    if spent {
        if state.passed_over == live { return Ok(String::new()); }
        let row = serde_json::json!({"release": live, "at": now, "end": "passed_over"});
        append(record, &row)?;
        state.passed_over = live.to_owned();
        return Ok(format!("{} is passed over: {limit}", short(live)));
    }
    if active(s, host) { return Ok(format!("{} waits for the run of {}", short(live), short(&state.release))); }
    start(s, host, state, record, live, false, now, save).map(|()| format!("started {UNIT} for release {}", short(live)))
}

fn active(s: &ReleaseFollowerSettings, host: &mut dyn Host) -> bool {
    let (code, out) = host.run(&["systemctl", "--user", "is-active", &format!("{UNIT}.service")].map(str::to_owned), &s.repo);
    code == 0 || matches!(out.trim(), "active" | "activating" | "reloading" | "deactivating")
}

/// Saved before the start, so a follower that dies here has still spent it; a unit that did not start spends nothing.
#[allow(clippy::too_many_arguments)]
fn start(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut ReleaseProof, record: &Path, release: &str, retry: bool, now: u64,
    save: &mut dyn FnMut(&ReleaseProof) -> Result<(), String>) -> Result<(), String> {
    let before = state.clone();
    (state.release, state.started, state.retried, state.settled) = (release.to_owned(), now, retry, false);
    state.starts.push(now);
    save(state)?;
    let (code, out) = host.run(&start_argv(s, release, record, &proved_before(record, release)), &s.repo);
    if code != 0 {
        *state = before;
        save(state)?;
        return Err(format!("systemd-run exit {code} did not start {UNIT}: {}", out.trim()));
    }
    Ok(())
}
