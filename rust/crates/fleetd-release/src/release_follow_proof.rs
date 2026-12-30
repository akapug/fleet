//! The release follower's staging proof of each release it made live: one run per promoted release, never one per
//! landed commit. On a follow tick with no activation pending, a live release not yet proven starts
//! go/staging/launch.sh live in a transient unit of its own, never waited on: one background fab job off the hub
//! that runs the release's own files, with the timer sweep and the no-Python witness. At most
//! release.follow.release_proof_per_day starts in 24 h; 0 turns it off.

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
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub paged_steps: Vec<String>,
}

pub const UNIT: &str = "fleet-release-proof";
/// The record, beside follow-state.json: {"release", "at", "exit"} per run that ended.
pub const RECORD: &str = "release-proof.jsonl";
/// The unit's RuntimeMaxSec: a background job can wait in line for hours before it runs.
const TIMEOUT_S: u64 = 43_200;
const DAY_S: u64 = 86_400;

/// The unit: the checkout's launch.sh on the release directory, its output kept beside the record, then the row.
pub fn start_argv(s: &ReleaseFollowerSettings, live: &str, record: &Path) -> Vec<String> {
    let release = s.estate_root.join("releases").join(live);
    let run = r#"rm -f "$4" || { printf '{"release":"%s","at":%s,"exit":1,"job":"","end":"none"}\n' "$2" "$(date +%s)" >>"$3"; exit 1; }
sh go/staging/launch.sh live "$1" >"$4" 2>&1; rc=$?; cat "$4"
job=$(grep -o 'job_[0-9a-f]\{24\}' "$4" | head -n 1)
end=none
! grep -qx 'proof: release red' "$4" || end=red
[ "$rc" != 0 ] || ! grep -qx 'proof: release passed' "$4" || end=pass
steps=$(grep '^  FAIL ' "$4" | sed -E 's/^  FAIL //; s/ rc=.*$//; s/  +/ /g; s/^ //; s/ $//; s/[\\"\t\r]/ /g' | sort -u | sed 's/^/"/; s/$/"/' | paste -sd, -)
[ -n "$steps" ] && steps="[$steps]" || steps="[]"
printf '{"release":"%s","at":%s,"exit":%s,"job":"%s","end":"%s","steps":%s}\n' "$2" "$(date +%s)" "$rc" "$job" "$end" "$steps" >>"$3"
exit $rc"#;
    ["systemd-run", "--user", "--quiet", "--collect", &format!("--unit={UNIT}"),
        "-p", &format!("RuntimeMaxSec={TIMEOUT_S}"), &format!("--working-directory={}", s.repo.display()), "-E", "PATH",
        "--", "sh", "-c", run, UNIT, &release.display().to_string(), live,
        &record.display().to_string(), &record.with_extension("log").display().to_string()]
        .map(str::to_owned).to_vec()
}

/// The row of the run of `release` started at `since`, when it left one.
fn run_row(record: &Path, release: &str, since: u64) -> Option<Value> {
    // No readable record is no row: retried, then paged as "no result", never a pass.
    let body = fleetd_infra::fs::read_regular(record).ok()?; // fail-open-allow: no record reads as no verdict, which pages
    String::from_utf8_lossy(&body).lines().rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|r| r["release"] == release && r["end"] != "passed_over" && r["end"] != "paged" && r["at"].as_u64().is_some_and(|at| at >= since))
}

fn row_steps(row: &Value) -> Option<Vec<String>> {
    let list = row["steps"].as_array()?;
    let mut steps: Vec<String> = list.iter().filter_map(|s| s.as_str()).map(str::to_owned).collect();
    if steps.is_empty() { return None; }
    steps.sort();
    steps.dedup();
    Some(steps)
}

/// The run of releases the record's tail passed over, and the row of the last proof that ran before them: the count of
/// trailing "passed_over" rows, and the first row behind them whose end is a run's own. A "paged" row is only the
/// receipt of a page already sent — it neither counts nor ends the run, else this feature's own page would restart
/// every count and page on the second pass-over of every run, not once a run.
fn passed_over_run(record: &Path) -> (u64, Option<Value>) {
    let Ok(body) = fleetd_infra::fs::read_regular(record) else { return (0, None) };
    let (mut over, mut ran) = (0, None);
    for row in String::from_utf8_lossy(&body).lines().rev().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        match row["end"].as_str() {
            Some("passed_over") => over += 1,
            Some("paged") => {}
            Some(_) => { ran = Some(row); break; }
            None => break,
        }
    }
    (over, ran)
}

/// The last release the record proves — its newest "pass" row — and how many releases' outcomes stand after it: every
/// distinct release with a run's own row or a passed-over one since, a "paged" receipt counting for nothing. `None`
/// when no row proves a release.
fn last_proven(record: &Path) -> Option<(String, u64)> {
    let body = fleetd_infra::fs::read_regular(record).ok()?; // fail-open-allow: no record proves nothing to name
    let rows: Vec<Value> = String::from_utf8_lossy(&body).lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok()).collect();
    let at = rows.iter().rposition(|r| r["end"].as_str() == Some("pass"))?;
    let mut ago: Vec<&str> = Vec::new();
    for row in &rows[at + 1..] {
        if !matches!(row["end"].as_str(), Some("pass" | "red" | "none" | "passed_over")) { continue; }
        if let Some(release) = row["release"].as_str() {
            if !ago.contains(&release) { ago.push(release); }
        }
    }
    rows[at]["release"].as_str().map(|sha| (sha.to_owned(), ago.len() as u64))
}

/// The newest answer the staging proof of `release` left in `RECORD` at or after `since`, as its `end` and the fab job
/// that ran it: `pass (job_…)`, `red (job_…)`. `None` when the record holds no such row, which is a proof still running,
/// a proof that was paged, or one that left no record at all — the state's own `settled` says settled for all three, so
/// a reader that only reads it cannot tell them apart.
pub fn outcome(state_dir: &Path, release: &str, since: u64) -> Option<String> {
    let row = run_row(&state_dir.join(RECORD), release, since)?;
    let job = row["job"].as_str().filter(|j| !j.is_empty()).unwrap_or("no job named");
    Some(format!("{} ({job})", row["end"].as_str().unwrap_or("no end named")))
}

/// Any WHOSE lines the log holds (checks/runners.go writes them): whose change each file it names is, so the page says who cures it.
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

/// What a tick proves: the live release, or the one it rehearses while a row holds every version back, which spends nothing of
/// the day's limit (its own is 7200 s) and whose newest answer every line says.
#[derive(Clone, Copy)]
pub enum Of<'a> { Live(&'a str), Held(&'a str) }

/// One follow tick's step: what it did, in the follow line's words ("" when nothing is owed), and the page it owes, as
/// (release, words).
pub fn converge(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut ReleaseProof, state_dir: &Path, of: Of<'_>, now: u64,
    save: &mut dyn FnMut(&ReleaseProof) -> Result<(), String>) -> (String, Option<(String, String)>) {
    if !s.enabled { return (String::new(), None); }
    let record: PathBuf = state_dir.join(RECORD);
    let mut page = None;
    let mut said = step(s, host, state, &record, of, now, save, &mut page).unwrap_or_else(|why| why);
    if let (Of::Held(sha), true) = (of, said.is_empty()) {
        said = match run_row(&record, sha, 0) {
            Some(r) => format!("{}, held back, played: {} ({})", short(sha), r["end"].as_str().unwrap_or("unread"), r["job"].as_str().unwrap_or("no job named")),
            None => format!("{}, held back, is being played", short(sha)),
        };
    }
    (if said.is_empty() { said } else { format!("; release proof: {said}") }, page)
}

#[allow(clippy::too_many_arguments)]
fn step(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut ReleaseProof, record: &Path, of: Of<'_>, now: u64,
    save: &mut dyn FnMut(&ReleaseProof) -> Result<(), String>, page: &mut Option<(String, String)>) -> Result<String, String> {
    state.starts.retain(|at| now < at.saturating_add(DAY_S));
    let (live, held) = match of { Of::Live(live) => (live, false), Of::Held(sha) => (sha, true) };
    let spent = !held && state.starts.len() as u64 >= s.release_proof_per_day;
    let limit = format!("{} run(s) started in the last 24 h (release.follow.release_proof_per_day {})", state.starts.len(), s.release_proof_per_day);
    if !state.release.is_empty() && !state.settled {
        // Ask the unit before reading: a row written between the two is then read, not lost.
        let running = active(s, host);
        let row = run_row(record, &state.release, state.started);
        let end = row.as_ref().and_then(|r| r["end"].as_str()).unwrap_or_default();
        let of = state.release.clone();
        if end == "pass" {
            state.settled = true;
            state.paged_steps.clear();
        } else {
            let job = row.as_ref().and_then(|r| r["job"].as_str()).filter(|j| !j.is_empty()).unwrap_or("none named");
            let log = record.with_extension("log");
            if end == "red" {
                state.settled = true;
                let steps = row.as_ref().and_then(row_steps);
                if let Some(steps) = &steps {
                    if !steps.iter().any(|s| !state.paged_steps.contains(s)) {
                        return Ok(format!("{} is red, the same steps as the last page", short(&of)));
                    }
                }
                let named = match &steps {
                    Some(steps) => {
                        let news: Vec<String> = steps.iter().filter(|s| !state.paged_steps.contains(s)).cloned().collect();
                        if news.is_empty() { String::new() } else { format!(", new failing step(s): {}", news.join("; ")) }
                    }
                    None => String::new(),
                };
                state.paged_steps = steps.unwrap_or_default();
                *page = Some((of.clone(), format!("the staging proof of release {} went red{} (fab job {job}): {}{}", short(&of), named, log.display(), whose(&log))));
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
    if (s.release_proof_per_day == 0 && !held) || state.release == live { return Ok(String::new()); }
    if spent {
        if state.passed_over == live { return Ok(String::new()); }
        let row = serde_json::json!({"release": live, "at": now, "end": "passed_over"});
        append(record, &row)?;
        state.passed_over = live.to_owned();
        // The second pass-over of a run pages once, naming the last release proven and how many releases ago, with the
        // last run beside it when that run was red or left no verdict; the count is exact, so a third pass-over derives
        // more and a fresh run after any verdict counts anew.
        let (over, ran) = passed_over_run(record);
        if over == 2 {
            if let Some(ran) = ran {
                let mut words = match last_proven(record) {
                    Some((proven, ago)) => format!("the release proof has passed over {over} releases in a row; last proven release {}, {ago} releases ago", short(&proven)),
                    None => format!("the release proof has passed over {over} releases in a row; no release proven yet"),
                };
                if ran["end"].as_str() != Some("pass") {
                    let sha = ran["release"].as_str().unwrap_or("no release named");
                    let end = ran["end"].as_str().unwrap_or("no end named");
                    words.push_str(&format!("; last run {} was {end}", short(sha)));
                }
                *page = Some((live.to_owned(), words));
            }
        }
        return Ok(format!("{} is passed over: {limit}", short(live)));
    }
    if active(s, host) { return Ok(format!("{} waits for the run of {}", short(live), short(&state.release))); }
    start(s, host, state, record, live, false, now, save).map(|()| {
        if held { state.starts.pop(); }
        format!("started {UNIT} for release {}", short(live))
    })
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
    let (code, out) = host.run(&start_argv(s, release, record), &s.repo);
    if code != 0 {
        *state = before;
        save(state)?;
        return Err(format!("systemd-run exit {code} did not start {UNIT}: {}", out.trim()));
    }
    Ok(())
}
