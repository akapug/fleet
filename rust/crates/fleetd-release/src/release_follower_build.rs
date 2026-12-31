//! Reattach to the release build by its submit key, never by reading its workload log.

use serde::Deserialize;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

// What a release builds is rust/ships.args, which the landing door type-checks too (fleet's row of
// land.next.projects), so that a program that does not build without the tests' features stays off main. With
// --compiler-use rust, the worker may put the target outside the checkout. Do not reach that warm target if cargo
// failed: it can still hold another commit's binaries. LTO is off for the follower's own builds alone: thin-local
// was about a third of their compile CPU, for about 3 % more CPU a call. rust/Cargo.toml and the public build
// (scripts/package-release) keep it. The word is part of BUILD, so of the key, and [`BUILT_WITH`] is what the
// release's record says.
pub(super) const BUILT_WITH: &str = "CARGO_PROFILE_RELEASE_LTO=off";
const BUILD: &str = "cd rust && CARGO_PROFILE_RELEASE_LTO=off cargo build --release --locked $(cat ships.args) || exit; T=; for d in \"${CARGO_TARGET_DIR:-}\" target /tmp/fab-sccache/target; do [ -n \"$d\" ] && [ -x \"$d/release/fleetd\" ] && T=$d && break; done; [ -n \"$T\" ] && mkdir -p ../out && cp \"$T/release/fleetd\" \"$T/release/fabd\" \"$T/release/fleet-land\" ../out/ || exit; [ ! -f \"$T/release/fleetc-hook\" ] || cp \"$T/release/fleetc-hook\" ../out/";
pub(super) const ARTIFACT_BASE: &str = ".fab-artifacts";
/// The `Confirmed` state of a build that SUCCEEDED and whose files fab says it no longer holds.
pub(super) const ARTIFACTS_GONE: &str = "SUCCEEDED, and fab no longer holds its artifacts";
const BUILD_MAX_CORES: u64 = 64;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum BuildFailure {
    /// Only this lets the caller advance the persisted generation.
    Confirmed {
        key: String,
        job: String,
        state: &'static str,
    },
    /// The follower's own wait bound expired. Fab may still finish the job.
    WaitTimedOut { key: String, job: String },
    /// Keep the same generation, including when a successful build's artifacts are unreadable (but not when fab answers that
    /// it holds none: `Confirmed`, `ARTIFACTS_GONE`).
    Retryable {
        key: String,
        job: Option<String>,
        detail: String,
    },
}

impl BuildFailure {
    /// The fab job the failure names, when a verified submit receipt named one.
    pub(super) fn job(&self) -> Option<&str> {
        match self {
            Self::Confirmed { job, .. } | Self::WaitTimedOut { job, .. } => Some(job),
            Self::Retryable { job, .. } => job.as_deref(),
        }
    }
}

impl fmt::Display for BuildFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Confirmed { key, job, state } => {
                write!(f, "fab build {job} ({key}) ended {state}")
            }
            Self::WaitTimedOut { key, job } => {
                write!(f, "fab build {job} ({key}): wait timed out; keep the build generation")
            }
            Self::Retryable { key, job, detail } => {
                write!(f, "fab build {key}")?;
                if let Some(job) = job {
                    write!(f, " ({job})")?;
                }
                write!(f, ": {detail}; keep the build generation")
            }
        }
    }
}

/// What the release build asks fab for beyond its commit: the least measured core speed (`--min-core-speed`, 0 asks none), the elastic least of its `least:64` cores, and the `--strict WHY` that makes that least a need fab's grant mover never trims under (fleetd-fab grant_release::movable_least; empty sends none).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct BuildAsk<'a> {
    pub min_core_speed: f64,
    pub min_cores: u64,
    pub strict: &'a str,
    /// Fab's class for the job (`release.follow.build_priority`), bound into the replay key with the rest.
    pub priority: &'a str,
    /// The nodes it would rather not run on (comma-separated; empty wishes nothing): fab's
    /// FAB_AVOID_HOSTS, which yields after node.pin_patience_s. Where it runs changes no byte, so it is not in the key.
    pub avoid: &'a str,
}

fn build_key(sha: &str, ask: BuildAsk<'_>, generation: u64) -> String {
    let BuildAsk { min_core_speed, min_cores, strict, priority, avoid: _ } = ask;
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    // A strict ask is a different submit: its own key, so a non-strict build is never replayed for it (and back).
    // No --strict hashes as before it was asked, so a build submitted then still replays with the setting off.
    let strict = if strict.is_empty() { String::new() } else { format!("\0strict={strict}") };
    for byte in BUILD
        .bytes()
        .chain(format!("\0min-core-speed={min_core_speed}\0cores={min_cores}:{BUILD_MAX_CORES}\0--priority {priority}{strict}").bytes())
    {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    let mut key = format!("current-follow-{sha}-{hash:016x}");
    if generation > 0 {
        key.push_str(&format!("-g{generation}"));
    }
    key
}

#[derive(Deserialize)]
struct SubmitReceipt {
    job: String,
    project: String,
    key: String,
    receipt: AcceptedReceipt,
}

#[derive(Deserialize)]
struct AcceptedReceipt {
    outcome: String,
    receipt_id: String,
    commit_seq: u64,
    job_id: String,
}

impl SubmitReceipt {
    fn matches(&self, key: &str) -> bool {
        self.key == key
            && self.job == self.receipt.job_id
            && self
                .job
                .strip_prefix("job_")
                .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()))
            && !self.project.is_empty()
            && self.receipt.outcome == "ACCEPTED"
            && !self.receipt.receipt_id.is_empty()
            && self.receipt.commit_seq > 0
    }

    fn argv(&self, verb: &str) -> Vec<String> {
        let mut argv: Vec<String> = ["fab", "job", verb, "--project", &self.project, &self.job]
            .into_iter()
            .map(str::to_owned)
            .collect();
        if verb == "wait" {
            argv.push("--json".to_owned());
        }
        argv
    }
}

#[derive(Deserialize)]
struct JobDoc {
    job_id: String,
    project_id: String,
    terminal: bool,
    state: JobState,
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum JobState {
    Succeeded,
    Failed,
    Cancelled,
    #[serde(other)]
    Unconfirmed,
}

// The Host appends stderr to stdout. The submit receipt is one JSON line, but live `fab job get` and `fab job
// wait` print the job document pretty, over many lines. Read exactly the one JSON value stdout opens with,
// whatever its line breaks; never search later output for something resembling a receipt or a job document.
fn first_json<T: serde::de::DeserializeOwned>(text: &str) -> Option<T> {
    serde_json::Deserializer::from_str(text).into_iter::<T>().next()?.ok()
}

fn terminal_state(receipt: &SubmitReceipt, text: &str) -> Option<JobState> {
    let doc: JobDoc = first_json(text)?;
    if doc.job_id != receipt.job || doc.project_id != receipt.project || !doc.terminal {
        return None;
    }
    match doc.state {
        JobState::Unconfirmed => None,
        state => Some(state),
    }
}

fn fetch(
    run: &mut impl FnMut(&[String], &Path) -> (i32, String),
    scratch: &Path,
    receipt: &SubmitReceipt,
) -> Result<PathBuf, String> {
    let out = fetch_tree(run, scratch, receipt)?;
    for name in ["fleetd", "fabd", "fleet-land"] {
        let path = out.join(name);
        if !fs::symlink_metadata(&path).is_ok_and(|meta| {
            meta.is_file() && meta.len() > 0 && meta.permissions().mode() & 0o111 != 0
        }) {
            return Err(format!(
                "not a nonempty executable artifact: {}",
                path.display()
            ));
        }
    }
    Ok(out.join("fleetd"))
}

/// The job's `out` folder, fetched.
fn fetch_tree(
    run: &mut (impl FnMut(&[String], &Path) -> (i32, String) + ?Sized),
    scratch: &Path,
    receipt: &SubmitReceipt,
) -> Result<PathBuf, String> {
    let scratch = scratch
        .canonicalize()
        .map_err(|e| format!("{}: {e}", scratch.display()))?;
    let base = scratch.join(ARTIFACT_BASE);
    match fs::symlink_metadata(&base) {
        Ok(meta) if meta.is_dir() => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        _ => return Err(format!("not a real artifact directory: {}", base.display())),
    }
    // The Go client honors an inherited FAB_ARTIFACT_DIR; pin it instead of reading a path
    // from output. Require its publication line as well: a no-tree fetch can exit zero.
    let mut argv = vec![
        "env".to_owned(),
        format!("FAB_ARTIFACT_DIR={ARTIFACT_BASE}"),
    ];
    argv.extend(receipt.argv("artifacts"));
    let (code, text) = run(&argv, &scratch);
    // The client prints fabd's refusal by its code (fabclient FetchArtifacts, Refused.Error). One key names one job for good,
    // so a job whose files fab no longer holds can only be built again under the next generation's key.
    let gone = format!("fab: artifact delivery FAILED for {}: NO_ARTIFACTS: ", receipt.job);
    if code != 0 && text.lines().any(|line| line.starts_with(&gone)) {
        return Err(ARTIFACTS_GONE.to_owned());
    }
    if code != 0 {
        // The client's last own line says why (its exit is one code for every trouble between it and fabd).
        let why = text.lines().rev().find(|line| line.starts_with("fab")).unwrap_or("it said nothing");
        return Err(format!("fab job artifacts exited {code}: {}", why.chars().take(300).collect::<String>()));
    }
    let published = format!("fab: artifacts in {ARTIFACT_BASE}/{}", receipt.job);
    if !text.lines().any(|line| line == published) {
        return Err("fab job artifacts did not publish the submitted job's tree".into());
    }
    let job = base.join(&receipt.job);
    let out = job.join("out");
    for dir in [&base, &job, &out] {
        if !fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
            return Err(format!("not a real artifact directory: {}", dir.display()));
        }
    }
    Ok(out)
}

pub(crate) enum ReadyBuild {
    Running(String),
    /// Fab gave no answer that settles it; the same key asks again.
    Unread(String),
    Failed(String),
    /// Its `out` folder, fetched.
    Built(PathBuf),
}

/// One step on the keyed build of `sha` asked at `at`, never waiting on it. The build is the commit's own
/// scripts/package-release, so there is no second recipe; LTO is off as for the follower's builds, and the address in its
/// `install` is never asked, for the archive lies beside it.
pub(crate) fn ready_build(run: &mut dyn FnMut(&[String], &Path) -> (i32, String), repo: &Path, scratch: &Path, sha: &str, at: u64) -> ReadyBuild {
    let key = format!("ready-release-{sha}-{at}");
    let mut submit: Vec<String> = ["fab", "test", "--repo"].map(str::to_owned).to_vec();
    submit.push(repo.to_string_lossy().into_owned());
    submit.extend(
        ["--ref", sha, "--key", &key, "--compiler-use", "rust", "--artifact", "out", "--detach", "--json", "--quiet", "--no-supersede",
            "--priority", "background", "--cores", "4:16", "--wall-min", "90", "--", "env", "CARGO_PROFILE_RELEASE_LTO=off", "FLEET_RELEASE_URL=file:///ready",
            "sh", "scripts/package-release"]
            .map(str::to_owned),
    );
    submit.extend([format!("ready-{sha:.12}"), "out".to_owned()]);
    let mut run = |argv: &[String], cwd: &Path| run(argv, cwd);
    let receipt = match submit_once(&mut run, &submit, scratch, &key) {
        Ok(receipt) => receipt,
        Err(why) => return ReadyBuild::Unread(why),
    };
    let (code, text) = run(&receipt.argv("get"), scratch);
    match (code == 0).then(|| terminal_state(&receipt, &text)).flatten() {
        None => ReadyBuild::Running(receipt.job),
        Some(JobState::Succeeded) => match fetch_tree(&mut run, scratch, &receipt) {
            Ok(out) => ReadyBuild::Built(out),
            Err(why) if why == ARTIFACTS_GONE => ReadyBuild::Failed(format!("{} {ARTIFACTS_GONE}", receipt.job)),
            Err(why) => ReadyBuild::Unread(why),
        },
        Some(_) => ReadyBuild::Failed(format!("{} did not succeed", receipt.job)),
    }
}

/// The release build as fab says it went, for the release-lag page: its node, its core grant against its ask (and least),
/// how long it queued, its state and fab's placement note (`fab job get JOB`, the job document). A job that does not
/// read is named with why, never dropped.
pub(super) fn job_line(mut run: impl FnMut(&[String], &Path) -> (i32, String), scratch: &Path, job: &str) -> String {
    let argv: Vec<String> = ["fab", "job", "get", job].into_iter().map(str::to_owned).collect();
    let (code, text) = run(&argv, scratch);
    let doc = (code == 0).then(|| first_json::<serde_json::Value>(&text)).flatten().filter(|d| d["job_id"].as_str() == Some(job));
    let Some(d) = doc else { return format!("The release build {job} did not read (fab job get exit {code}). ") };
    let num = |v: &serde_json::Value| v.as_f64().map_or_else(|| "?".to_owned(), |n| format!("{n}"));
    let state = d["state"].as_str().unwrap_or("state unread");
    let wait = if state == "ACCEPTED" {
        format!("queued {} s", num(&d["queue"]["waited_s"]))
    } else {
        // A requeue resets queued_ms. Never pair that timestamp with a previous attempt.
        let ms = d["queue"]["queued_ms"].as_u64().and_then(|queued| {
            let started = d["attempts"].as_array()?.last()?["started_ms"].as_u64()?;
            started.checked_sub(queued)
        });
        ms.map_or_else(|| "wait to start unknown".to_owned(), |ms| format!("wait to start {} s", ms / 1000))
    };
    let node = d["assigned_host"].as_str().or_else(|| d["node"].as_str()).unwrap_or("no node");
    let ask = d["resources"]["cpu_millicores_asked"].as_f64().map(|m| m / 1000.0).map_or_else(|| num(&d["max_cores"]), |n| format!("{n}"));
    let note = d["placement_note"].as_str().filter(|n| !n.is_empty()).map(|n| format!("; fab placed it: {n}")).unwrap_or_default();
    format!("The release build {job}: {state}, {node}, grant {} of {ask} cores asked (least {}), {wait}{note}. ",
        num(&d["grant"]), num(&d["min_cores"]))
}

/// The build's replay key and its submit words: one shape for the follow's build and the watch's pre-build, so a pre-build
/// submitted while the post-flip watch is open is the very job the flip after it replays (fab keys a submit; the same key
/// answers with the same job, never a second build).
fn plan(repo: &Path, sha: &str, ask: BuildAsk<'_>, generation: u64) -> Result<(String, Vec<String>), BuildFailure> {
    let BuildAsk { min_core_speed, min_cores, strict, priority, avoid } = ask;
    let strict = strict.trim();
    // Fab accepts thousandths. Use the same effective floor for the replay key and the submit;
    // all values that omit the flag (including negative zero) share the existing zero-floor key.
    let speed = (min_core_speed * 1000.0).round() / 1000.0;
    let speed = if speed == 0.0 { 0.0 } else { speed };
    let key = build_key(sha, BuildAsk { min_core_speed: speed, min_cores, strict, priority, avoid }, generation);
    let refused = |detail: &str| BuildFailure::Retryable { key: key.clone(), job: None, detail: detail.to_owned() };
    if sha.len() != 40 || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(refused("release build needs a full commit SHA"));
    }
    let Some(repo) = repo.to_str() else {
        return Err(refused("release repo path is not UTF-8"));
    };
    if !min_core_speed.is_finite() || min_core_speed < 0.0 {
        return Err(refused("release build speed floor must be finite and non-negative"));
    }
    if !(1..=BUILD_MAX_CORES).contains(&min_cores) {
        return Err(refused("release.follow.build_min_cores must be in 1..=64"));
    }
    if !matches!(priority, "p0" | "normal") {
        return Err(refused("release.follow.build_priority must be p0 or normal"));
    }
    if strict.starts_with('-') {
        return Err(refused("release.follow.build_strict must not start with '-': fab would read it as a flag"));
    }
    // A lone --cores N is a ceiling, not a floor. Keep the build elastic above its minimum.
    let cores = format!("{min_cores}:{BUILD_MAX_CORES}");
    // A branch-derived supersede hint would change the payload (and could cancel another job).
    let mut submit = vec![
        "fab",
        "test",
        "--repo",
        repo,
        "--ref",
        sha,
        "--key",
        &key,
        "--compiler-use",
        "rust",
        "--artifact",
        "out",
        "--detach",
        "--json",
        "--quiet",
        "--no-supersede",
        "--priority",
        priority,
        "--cores",
        &cores,
    ];
    let speed_arg = speed.to_string();
    if speed > 0.0 {
        submit.extend(["--min-core-speed", &speed_arg]);
    }
    if !strict.is_empty() {
        submit.extend(["--strict", strict]);
    }
    submit.extend(["--", "bash", "-c", BUILD]);
    let wish = (!avoid.trim().is_empty()).then(|| ["env".to_owned(), format!("FAB_AVOID_HOSTS={}", avoid.trim())]);
    let submit = wish.into_iter().flatten().chain(submit.into_iter().map(str::to_owned)).collect();
    Ok((key, submit))
}

/// One keyed submit: the verified receipt, or why fab gave none for this key.
fn submit_once(run: &mut impl FnMut(&[String], &Path) -> (i32, String), submit: &[String], scratch: &Path, key: &str) -> Result<SubmitReceipt, String> {
    let (code, text) = run(submit, scratch);
    (code == 0)
        .then(|| first_json::<SubmitReceipt>(&text))
        .flatten()
        .filter(|r| r.matches(key))
        .ok_or_else(|| format!("fab test exit {code}, no verified keyed submit receipt"))
}

/// The pre-build (release.follow.prebuild_during_watch): submit the commit's release build detached under the key
/// [`build`] will replay, and never wait on it. -> the fab job.
pub(super) fn prebuild(
    mut run: impl FnMut(&[String], &Path) -> (i32, String),
    repo: &Path,
    scratch: &Path,
    sha: &str,
    ask: BuildAsk<'_>,
    generation: u64,
) -> Result<String, BuildFailure> {
    let (key, submit) = plan(repo, sha, ask, generation)?;
    submit_once(&mut run, &submit, scratch, &key)
        .map(|r| r.job)
        .map_err(|detail| BuildFailure::Retryable { key, job: None, detail })
}

/// Whether fab says this very pre-build ended without a release: failed or cancelled. An answer that does not read says no.
pub(super) fn ended_red(mut run: impl FnMut(&[String], &Path) -> (i32, String), scratch: &Path, job: &str) -> bool {
    let argv: Vec<String> = ["fab", "job", "get", job].into_iter().map(str::to_owned).collect();
    let (code, text) = run(&argv, scratch);
    (code == 0).then(|| first_json::<JobDoc>(&text)).flatten()
        .is_some_and(|d| d.job_id == job && d.terminal && matches!(d.state, JobState::Failed | JobState::Cancelled))
}

/// When fab says this job ended, in epoch seconds. None while it lives, or when the answer does not read.
pub(super) fn ended_at(mut run: impl FnMut(&[String], &Path) -> (i32, String), scratch: &Path, job: &str) -> Option<u64> {
    let argv: Vec<String> = ["fab", "job", "get", job].into_iter().map(str::to_owned).collect();
    let (code, text) = run(&argv, scratch);
    let doc = (code == 0).then(|| first_json::<serde_json::Value>(&text)).flatten()?;
    if doc["job_id"].as_str() != Some(job) { return None; }
    doc["finished_ms"].as_u64().filter(|ms| *ms > 0).map(|ms| ms / 1000)
}

/// Best-effort cancellation of a pre-build that will not ship (a cure took its place, or main took a commit of it back) so
/// it stops burning Fab cores. Never blocks the new submit.
pub(super) fn cancel_prebuild(
    mut run: impl FnMut(&[String], &Path) -> (i32, String),
    scratch: &Path,
    job: &str,
) -> bool {
    if !job
        .strip_prefix("job_")
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return false;
    }
    let argv: Vec<String> = ["fab", "job", "cancel", job, "--reason", "this pre-build will not ship"].into_iter().map(str::to_owned).collect();
    run(&argv, scratch).0 == 0
}

/// Submit the pinned commit or replay its key; do not mint another key on uncertainty.
/// `run` must preserve stdout before stderr, as the follower's Host does.
#[allow(clippy::too_many_arguments)]
pub(super) fn build(
    mut run: impl FnMut(&[String], &Path) -> (i32, String),
    mut before_wait: impl FnMut(&str) -> Result<(), String>,
    repo: &Path,
    scratch: &Path,
    sha: &str,
    ask: BuildAsk<'_>,
    follow_attempts: u64,
    generation: u64,
) -> Result<PathBuf, BuildFailure> {
    let (key, submit) = plan(repo, sha, ask, generation)?;
    let retryable = |job, detail| BuildFailure::Retryable {
        key: key.clone(),
        job,
        detail,
    };
    let mut receipt = None;
    let mut succeeded = false;
    let mut detail = String::new();
    for attempt in 0..follow_attempts.max(1) {
        if receipt.is_none() {
            match submit_once(&mut run, &submit, scratch, &key) {
                Ok(r) => receipt = Some(r),
                Err(why) => detail = why,
            }
        }
        let Some(job) = &receipt else { continue };
        if !succeeded {
            let mut last = String::new();
            let (code, text) = run(&job.argv("get"), scratch);
            let mut state = (code == 0).then(|| terminal_state(job, &text)).flatten();
            if state.is_none() {
                // Publish only a verified receipt, before the potentially hour-long wait. A failed checkpoint
                // reattaches by the same key; it is not a terminal build failure.
                before_wait(&job.job).map_err(|e| retryable(Some(job.job.clone()), e))?;
                let (code, text) = run(&job.argv("wait"), scratch);
                // Only the host's own deadline proves a timeout. A process exit code (even 124) does not.
                if code == -2 && attempt + 1 == follow_attempts.max(1) {
                    return Err(BuildFailure::WaitTimedOut { key: key.clone(), job: job.job.clone() });
                }
                // wait returns the job's exit code, which can overlap a transport error.
                // Only its typed job document (never the exit status itself) can settle it.
                let word = text.lines().find(|l| !l.trim().is_empty() && !l.starts_with("fab: job ")).unwrap_or_default();
                last = format!(" (the wait's exit {code}: {})", word.chars().take(200).collect::<String>());
                state = (code >= 0).then(|| terminal_state(job, &text)).flatten();
            }
            match state {
                Some(JobState::Succeeded) => succeeded = true,
                Some(state @ (JobState::Failed | JobState::Cancelled)) => {
                    let state = if matches!(state, JobState::Failed) {
                        "FAILED"
                    } else {
                        "CANCELLED"
                    };
                    return Err(BuildFailure::Confirmed {
                        key,
                        job: job.job.clone(),
                        state,
                    });
                }
                _ => {
                    detail =
                        format!("fab job get/wait did not confirm a terminal state for the submitted job{last}");
                    continue;
                }
            }
        }
        match fetch(&mut run, scratch, job) {
            Ok(path) => return Ok(path),
            Err(why) if why == ARTIFACTS_GONE => return Err(BuildFailure::Confirmed { key, job: job.job.clone(), state: ARTIFACTS_GONE }),
            Err(why) => detail = why,
        }
    }
    Err(retryable(receipt.map(|r| r.job), detail))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_release_builds_what_ships_args_names() {
        let ships = include_str!("../../../ships.args");
        assert!(super::BUILD.contains("cargo build --release --locked $(cat ships.args) "), "the release reads rust/ships.args");
        // The follower's own builds skip LTO; the public build and Cargo.toml do not.
        assert!(super::BUILD.starts_with("cd rust && CARGO_PROFILE_RELEASE_LTO=off cargo build "), "{}", super::BUILD);
        for name in ["fleetd", "fabd", "fleet-land", "fleetc-hook"] {
            assert!(ships.contains(&format!("--bin {name}")) && super::BUILD.contains(&format!("\"$T/release/{name}\"")), "{name}");
        }
    }

    use super::*;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, Ordering};

    const SHA: &str = "2a97fd1839d10cb986ce385f404ec6294dac0beb";
    const JOB: &str = "job_abc0123456789def01234567";
    const PROJECT: &str = "release-project";
    const GENERATION: u64 = 7;
    const STRICT: &str = crate::release_follower::BUILD_STRICT_DEFAULT;

    #[test]
    fn lag_line_does_not_count_execution_as_queue_wait() {
        let line = |doc: &serde_json::Value| job_line(|_, _| (0, doc.to_string()), Path::new("."), JOB);
        // Batch 22: immediate dispatch, then the grant dropped from 40 to 8 while waited_s kept advancing.
        let mut doc = json!({"job_id": JOB, "state": "RUNNING", "node": "node-b", "grant": 8,
            "placement_note": "placed on 40 of its 64 cores", "queue": {"queued_ms": 10000, "waited_s": 1212},
            "attempts": [{"started_ms": 10000}]});
        let running = line(&doc);
        assert!(running.contains("RUNNING") && running.contains("wait to start 0 s") && !running.contains("queued"), "{running}");

        doc["state"] = json!("SUCCEEDED");
        doc["attempts"] = json!([{"started_ms": 1000}, {"started_ms": 17000}]);
        let done = line(&doc);
        assert!(done.contains("wait to start 7 s") && !done.contains("1212"), "{done}");

        doc["queue"]["queued_ms"] = json!(20000);
        assert!(line(&doc).contains("wait to start unknown"));
        doc["state"] = json!("ACCEPTED");
        let waiting = line(&doc);
        assert!(waiting.contains("queued 1212 s") && !waiting.contains("ran on"), "{waiting}");
    }

    /// A default follower's ask: release.follow.build_strict at its shipped default.
    fn ask(min_core_speed: f64, min_cores: u64) -> BuildAsk<'static> {
        BuildAsk { min_core_speed, min_cores, strict: STRICT, priority: "normal", avoid: "" }
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fake {
        scratch: PathBuf,
        steps: VecDeque<(&'static str, i32, String)>,
        keys: Vec<String>,
    }

    impl Fake {
        fn new(steps: impl IntoIterator<Item = (&'static str, i32, String)>) -> Self {
            let path = std::env::temp_dir().join(format!(
                "release-follower-build-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self {
                scratch: path.canonicalize().unwrap(),
                steps: steps.into_iter().collect(),
                keys: Vec::new(),
            }
        }

        fn run_build(&mut self, attempts: u64) -> Result<PathBuf, BuildFailure> {
            let scratch = self.scratch.clone();
            build(
                |args, cwd| self.run(args, cwd),
                |_| Ok(()),
                Path::new("/fixture/repo"),
                &scratch,
                SHA,
                ask(0.5, 8),
                attempts,
                GENERATION,
            )
        }

        fn run(&mut self, args: &[String], cwd: &Path) -> (i32, String) {
            assert_eq!(cwd, self.scratch);
            let (op, code, output) = self.steps.pop_front().expect("unexpected transport call");
            let words: Vec<&str> = args.iter().map(String::as_str).collect();
            match op {
                "submit" => {
                    let key = words[7];
                    assert_eq!(
                        words,
                        [
                            "fab",
                            "test",
                            "--repo",
                            "/fixture/repo",
                            "--ref",
                            SHA,
                            "--key",
                            key,
                            "--compiler-use",
                            "rust",
                            "--artifact",
                            "out",
                            "--detach",
                            "--json",
                            "--quiet",
                            "--no-supersede",
                            "--priority",
                            "normal",
                            "--cores",
                            "8:64",
                            "--min-core-speed",
                            "0.5",
                            "--strict",
                            STRICT,
                            "--",
                            "bash",
                            "-c",
                            BUILD
                        ]
                    );
                    self.keys.push(key.to_owned());
                }
                "artifacts" => assert_eq!(
                    words,
                    [
                        "env",
                        "FAB_ARTIFACT_DIR=.fab-artifacts",
                        "fab",
                        "job",
                        op,
                        "--project",
                        PROJECT,
                        JOB
                    ]
                ),
                "wait" => assert_eq!(words, ["fab", "job", op, "--project", PROJECT, JOB, "--json"]),
                _ => assert_eq!(words, ["fab", "job", op, "--project", PROJECT, JOB]),
            }
            (code, output)
        }

        fn output_dir(&self) -> PathBuf {
            self.scratch.join(ARTIFACT_BASE).join(JOB).join("out")
        }

        fn put_artifacts(&self) {
            let out = self.output_dir();
            fs::create_dir_all(&out).unwrap();
            for name in ["fleetd", "fabd", "fleet-land"] {
                let path = out.join(name);
                fs::write(&path, b"fixture").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.scratch);
        }
    }

    fn accepted(key: &str) -> String {
        format!(
            "{}\nfab: WARNING: fixture submit note\n",
            json!({
                "job": JOB, "project": PROJECT, "key": key, "state": "ACCEPTED", "replayed": true,
                "receipt": {"outcome": "ACCEPTED", "receipt_id": "rcpt_fixture", "commit_seq": 19, "job_id": JOB},
            })
        )
    }

    fn submit() -> (&'static str, i32, String) {
        ("submit", 0, accepted(&build_key(SHA, ask(0.5, 8), GENERATION)))
    }

    #[test]
    fn a_failed_wait_checkpoint_keeps_the_verified_job_and_generation() {
        let mut fake = Fake::new([submit(), ("get", 0, status(JOB, "RUNNING", false))]);
        let scratch = fake.scratch.clone();
        let result = build(
            |args, cwd| fake.run(args, cwd),
            |job| {
                assert_eq!(job, JOB);
                Err("checkpoint refused".into())
            },
            Path::new("/fixture/repo"),
            &scratch,
            SHA,
            ask(0.5, 8),
            1,
            GENERATION,
        );
        assert_eq!(result, Err(BuildFailure::Retryable {
            key: build_key(SHA, ask(0.5, 8), GENERATION),
            job: Some(JOB.into()),
            detail: "checkpoint refused".into(),
        }));
    }

    fn status(id: &str, state: &str, terminal: bool) -> String {
        format!(
            "{}\nfab: fixture status note\n",
            json!({
                "job_id": id, "project_id": PROJECT, "terminal": terminal, "state": state, "revision": 4, "node": null,
            })
        )
    }

    fn fetched() -> (&'static str, i32, String) {
        (
            "artifacts",
            0,
            format!("fab: artifacts in {ARTIFACT_BASE}/{JOB}\n"),
        )
    }

    #[test]
    fn successful_wait_delivers_only_the_receipted_jobs_tree() {
        let mut fake = Fake::new([
            submit(),
            ("get", 0, status(JOB, "RUNNING", false)),
            ("wait", 0, status(JOB, "SUCCEEDED", true)),
            fetched(),
        ]);
        fake.put_artifacts();
        assert_eq!(fake.run_build(1), Ok(fake.output_dir().join("fleetd")));
        assert!(fake.steps.is_empty());
    }

    #[test]
    fn confirmed_failure_is_typed_even_if_wait_exit_matches_unknown() {
        let mut fake = Fake::new([
            submit(),
            ("get", 0, status(JOB, "RUNNING", false)),
            ("wait", 94, status(JOB, "FAILED", true)),
        ]);
        assert_eq!(
            fake.run_build(4),
            Err(BuildFailure::Confirmed {
                key: build_key(SHA, ask(0.5, 8), GENERATION),
                job: JOB.into(),
                state: "FAILED",
            })
        );
        assert!(fake.steps.is_empty());
    }

    #[test]
    fn unknown_submit_replays_same_key_next_tick_and_unknown_wait_reattaches() {
        let mut fake = Fake::new([
            ("submit", 94, format!("fab: job {JOB}: FAILED\n")),
            submit(),
            ("get", 0, status(JOB, "RUNNING", false)),
            ("wait", -2, "client died with no answer".into()),
            ("get", 0, status(JOB, "SUCCEEDED", true)),
            fetched(),
        ]);
        let key = build_key(SHA, ask(0.5, 8), GENERATION);
        assert!(matches!(
            fake.run_build(1),
            Err(BuildFailure::Retryable { job: None, .. })
        ));
        fake.put_artifacts();
        assert_eq!(fake.run_build(2), Ok(fake.output_dir().join("fleetd")));
        assert_eq!(fake.keys, [key.clone(), key]);
        assert!(fake.steps.is_empty());
    }

    #[test]
    fn exit_codes_wrong_jobs_and_unknown_states_are_not_terminal_evidence() {
        let mut fake = Fake::new([
            ("submit", 0, accepted("unrelated-key")),
            submit(),
            (
                "get",
                0,
                status("job_000000000000000000000000", "FAILED", true),
            ),
            (
                "wait",
                1,
                status("job_000000000000000000000000", "FAILED", true),
            ),
            ("get", 0, status(JOB, "FAILED", false)),
            ("wait", 94, status(JOB, "UNKNOWN", false)),
            ("get", 1, "no response".into()),
            ("wait", 1, format!("fab: job {JOB}: FAILED\n")),
        ]);
        assert!(
            matches!(fake.run_build(4), Err(BuildFailure::Retryable { job: Some(job), .. }) if job == JOB)
        );
        assert!(fake.steps.is_empty());
    }

    #[test]
    fn artifact_trouble_does_not_spend_a_generation_or_resubmit() {
        let mut fake = Fake::new([
            submit(),
            ("get", 0, status(JOB, "SUCCEEDED", true)),
            ("artifacts", 97, "delivery interrupted".into()),
            ("artifacts", 0, "no tree published".into()),
            fetched(),
        ]);
        // Publishing the expected directory name is not sufficient; fleetd must actually exist.
        assert!(
            matches!(fake.run_build(3), Err(BuildFailure::Retryable { job: Some(job), .. }) if job == JOB)
        );
        assert!(fake.steps.is_empty());
    }

    /// Fab's own NO_ARTIFACTS (the node's gc took them) is an answer, not trouble: the key names that job for good, so only
    /// the next generation builds again. The same words about another job, or a delivery cut short, spend nothing.
    #[test]
    fn artifacts_fab_no_longer_holds_spend_a_generation() {
        let gone = |job: &str| format!("fab: artifact delivery FAILED for {job}: NO_ARTIFACTS: gate-host-a holds none for this job\n");
        let mut fake = Fake::new([submit(), ("get", 0, status(JOB, "SUCCEEDED", true)), ("artifacts", 97, gone(JOB))]);
        assert_eq!(fake.run_build(3), Err(BuildFailure::Confirmed { key: build_key(SHA, ask(0.5, 8), GENERATION), job: JOB.into(), state: ARTIFACTS_GONE }));
        for other in [gone("job_ffffffffffffffffffffffff"), format!("fab: artifact delivery FAILED for {JOB}: EXECUTOR_UNREACHABLE: gate-host-a\n")] {
            let mut fake = Fake::new([submit(), ("get", 0, status(JOB, "SUCCEEDED", true)), ("artifacts", 97, other.clone())]);
            assert!(matches!(fake.run_build(1), Err(BuildFailure::Retryable { detail, .. }) if detail.contains(other.trim())), "the line says why: {other}");
        }
    }

    #[test]
    fn an_existing_tree_without_fresh_delivery_is_not_success() {
        let mut fake = Fake::new([
            submit(),
            ("get", 0, status(JOB, "SUCCEEDED", true)),
            ("artifacts", 0, "no tree published".into()),
        ]);
        fake.put_artifacts();
        assert!(matches!(
            fake.run_build(1),
            Err(BuildFailure::Retryable { .. })
        ));
        assert!(fake.steps.is_empty());
    }

    /// Live `fab job get` / `fab job wait` print the job document as pretty, multi-line JSON on stdout, and the Host
    /// appends stderr after it.
    fn pretty_status(id: &str, state: &str, terminal: bool) -> String {
        format!(
            "{}\nfab: job {id}: {state} gate-host-a\n",
            serde_json::to_string_pretty(&json!({
                "allocated_cores": 11, "job_id": id, "project_id": PROJECT, "terminal": terminal, "state": state,
                "attempts": [{"attempt_id": "att_fixture", "exit_code": 0}], "node": "gate-host-a",
            }))
            .unwrap()
        )
    }

    #[test]
    fn pretty_printed_job_documents_from_live_fab_settle_the_build() {
        let mut fake = Fake::new([
            submit(),
            ("get", 0, pretty_status(JOB, "RUNNING", false)),
            ("wait", 0, pretty_status(JOB, "SUCCEEDED", true)),
            fetched(),
        ]);
        fake.put_artifacts();
        assert_eq!(fake.run_build(1), Ok(fake.output_dir().join("fleetd")));
        assert!(fake.steps.is_empty());

        let mut failed = Fake::new([submit(), ("get", 0, pretty_status(JOB, "FAILED", true))]);
        assert_eq!(
            failed.run_build(1),
            Err(BuildFailure::Confirmed { key: build_key(SHA, ask(0.5, 8), GENERATION), job: JOB.into(), state: "FAILED" })
        );
        // A status line ahead of the document is still not a document.
        let mut prefixed = Fake::new([
            submit(),
            ("get", 0, format!("fab: job {JOB}: FAILED\n{}", pretty_status(JOB, "FAILED", true))),
            ("wait", 0, format!("fab: job {JOB}: FAILED\n{}", pretty_status(JOB, "FAILED", true))),
        ]);
        assert!(matches!(prefixed.run_build(1), Err(BuildFailure::Retryable { .. })));
    }

    #[test]
    fn build_key_changes_with_generation_and_placement_floor() {
        let zero = build_key(SHA, ask(0.5, 8), 0);
        assert!(zero.starts_with(&format!("current-follow-{SHA}-")));
        assert_ne!(zero, build_key(SHA, ask(0.6, 8), 0));
        assert_eq!(
            build_key(SHA, ask(0.5, 8), GENERATION),
            format!("{zero}-g{GENERATION}")
        );
    }

    #[test]
    fn a_default_follower_build_holds_its_least_with_strict_and_off_sends_none() {
        let words = |ask| {
            let (key, argv) = plan(Path::new("/fixture/repo"), SHA, ask, 0).unwrap();
            (key, argv.into_iter().take_while(|w| w != "--").collect::<Vec<_>>())
        };
        let (strict_key, strict) = words(ask(0.3, 8));
        assert!(strict.windows(2).any(|w| w[0] == "--strict" && w[1] == STRICT && !STRICT.trim().is_empty()), "{strict:?}");
        for off in ["", "  "] {
            let (key, argv) = words(BuildAsk { strict: off, ..ask(0.3, 8) });
            assert!(!argv.iter().any(|w| w == "--strict"), "{off:?}: {argv:?}");
            // The switch never replays a build submitted under the other ask; off keys as before --strict was asked.
            assert_ne!(key, strict_key);
            assert_eq!(key, build_key(SHA, BuildAsk { strict: "", ..ask(0.3, 8) }, 0));
        }
        assert_ne!(strict_key, words(BuildAsk { strict: "another reason", ..ask(0.3, 8) }).0);
        assert!(plan(Path::new("/fixture/repo"), SHA, BuildAsk { strict: "--host", ..ask(0.3, 8) }, 0).is_err());
    }

    #[test]
    fn the_release_build_is_asked_at_the_class_the_setting_names_and_is_keyed_by_it() {
        let at = |priority| plan(Path::new("/fixture/repo"), SHA, BuildAsk { priority, ..ask(0.3, 8) }, 0);
        let (key, argv) = at("p0").unwrap();
        assert!(argv.windows(2).any(|w| w == ["--priority", "p0"]), "{argv:?}");
        assert_ne!(key, at("normal").unwrap().0);
        for bad in ["", "urgent", "--p0", "background"] { assert!(at(bad).is_err(), "{bad:?}"); }
        assert_eq!(crate::release_follower::BUILD_PRIORITY_DEFAULT, "normal", "a release build lends the land reserve back to a train");
    }

    #[test]
    fn a_changed_core_floor_cannot_replay_a_narrow_build() {
        let at = |min| plan(Path::new("/fixture/repo"), SHA, ask(0.3, min), 0);
        let (key, argv) = at(12).unwrap();
        assert!(argv.windows(2).any(|w| w == ["--cores", "12:64"]));
        assert_ne!(key, at(1).unwrap().0);
        assert_ne!(key, at(8).unwrap().0);
        assert!(at(0).is_err() && at(65).is_err());
        assert!(at(64).is_ok());
    }

    #[test]
    fn equivalent_submitted_floors_replay_the_same_job() {
        let submit = |floor| {
            let fake = Fake::new([]);
            let mut argv = Vec::new();
            let _ = build(
                |args, _| { argv = args.to_vec(); (1, String::new()) },
                |_| Ok(()),
                Path::new("/fixture/repo"), &fake.scratch, SHA, ask(floor, 8), 1, GENERATION,
            );
            assert!(argv.iter().any(|word| word == "--key"));
            assert!(argv.windows(2).any(|w| w == ["--priority", "normal"]));
            argv
        };
        let zero = submit(0.0);
        for equivalent in [0.0004, -0.0] {
            assert_eq!(submit(equivalent), zero, "an omitted floor must replay the zero-floor job");
        }
        let min = submit(0.123);
        assert_eq!(submit(0.1234), min, "the rounded floor must replay the same job");
        fn key(argv: &[String]) -> &str {
            &argv.windows(2).find(|w| w[0] == "--key").expect("submit key")[1]
        }
        assert_ne!(key(&submit(0.1236)), key(&min), "a different submitted floor must get a different key");
    }

    #[test]
    fn the_floor_is_asked_in_thousandths_and_one_under_a_thousandth_asks_none() {
        for (floor, want) in [(0.3, Some("0.3")), (0.1234, Some("0.123")), (0.0004, None), (0.0, None)] {
            let mut seen = None;
            let fake = Fake::new([]);
            let _ = build(
                |args, _| {
                    seen = Some(args.windows(2).find(|w| w[0] == "--min-core-speed").map(|w| w[1].clone()));
                    (1, String::new())
                },
                |_| Ok(()),
                Path::new("/fixture/repo"),
                &fake.scratch,
                SHA,
                ask(floor, 8),
                1,
                0,
            );
            assert_eq!(seen.expect("a submit").as_deref(), want, "{floor}");
        }
    }
}
