//! Duty 7 (`fleetd-release`) on the shared `fleetd_infra::duty::Duty` seam.
//!
//! Duty 7 owns release door, systemd units, follow/handover, canary, export, and
//! `fleet pieces`. It has no daemon ops in `ledger/routes-duty1.jsonl`.
//!
//! `fab release ...` rides `cli.run` as the words `release ...` (gen3's client
//! strips the product word), and `ledger/rows.jsonl` gives those four rows
//! (`invocation:routes:fab release`, `release nightly run`, `release nightly
//! status`, `release nightly --install-timer`) to duty 7, so `verbs()` claims
//! `release` and `fleetd-front`'s words router hands it here. `ReleaseDuty::call`
//! then serves the whole grammar through `serve_release_argv` with a fail-closed
//! read/write classifier (`release_writes`): follow (status, run, break-glass),
//! nightly (status, run, --install-timer), export follow, and the door
//! subcommands.
//!
//! NOT registered, because its ledger row gives another duty, so claiming it
//! would refuse the front's start (`fleetd_front::duty::register`):
//! - `work release`: duty 8's map row (`ledger/duty8.jsonl`) gives it duty 8; the
//!   release duty serves the release door, not work leases.
//!
//! `pieces` (`invocation:routes:fleet pieces`) is claimed by duty 7 via
//! `ledger/duty7.jsonl` and served through `crate::pieces::serve`.
//!
//! The `fab`-prefixed spelling in `call` is for direct callers; no ledger verb
//! carries the literal word `fab`, so it is not claimed either.

use crate::argv::{parse_release_argv, ParsedReleaseCommand};
use crate::door::GcMode;
use crate::export_pieces::ExportFollowAction;
use crate::follow::{FollowAction, NightlyAction};
use crate::probes::{
    count_active_call_scopes, probe_handover_once, probe_handover_preconditions,
    run_pre_flip_gates, scan_proc_snapshot, LinuxUnitInspector,
};
use crate::units::UnitPathInput;
use crate::{dispatch, CommandOutput, DoorCommand, ReleaseError, ReleaseSettings, RouteCommand};
use fleetd_infra::argv::{self, Arity, FlagSpec, Grammar, NextValue, Positionals, Repeat, Terminator, UnknownOption, ValueForm};
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// Duty 7's `cli.run` verb grammar for `fleet pieces`.
const PIECES_GRAMMAR: Grammar<'static> = Grammar {
    flags: &[
        FlagSpec {
            name: "--json",
            aliases: &[],
            arity: Arity::Switch,
            repeat: Repeat::Last,
        },
        FlagSpec {
            name: "--apply",
            aliases: &[],
            arity: Arity::Switch,
            repeat: Repeat::Last,
        },
        FlagSpec {
            name: "--because",
            aliases: &[],
            arity: Arity::Value(ValueForm::Either(NextValue::Any)),
            repeat: Repeat::Last,
        },
    ],
    positionals: Positionals::Intermixed,
    unknown: UnknownOption::Reject,
    terminator: Terminator::DoubleDash,
};

pub(crate) fn fleet_global_for(global: &Path) -> &Path {
    if global.file_name().and_then(|n| n.to_str()) == Some("fleetd-front")
        && global.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) == Some("_global")
    { global.parent().unwrap_or(global) } else { global }
}

/// Resolve the release door's artifact estate root for a fleet `_global` directory:
/// `$FLEET_ARTIFACT_ROOT` when set and non-empty, else `<global>/artifacts/fleet`.
/// When `global` is `<fleet_home>/_global/fleetd-front`, step up to `_global`.
pub fn estate_root_for_global(global: &Path) -> PathBuf {
    std::env::var_os("FLEET_ARTIFACT_ROOT").filter(|v| !v.is_empty()).map(PathBuf::from)
        .unwrap_or_else(|| fleet_global_for(global).join("artifacts").join("fleet"))
}

/// The resident front can run a cold check outside its heap. The ordinary CLI stays in-process.
type ExportCheck = fn(&Path, &[String], std::time::Duration) -> Value;

/// Duty 7 on the front's shared `Duty` seam, serving one global estate root.
#[derive(Debug, Clone)]
pub struct ReleaseDuty {
    settings: ReleaseSettings,
    export_check: Option<ExportCheck>,
}

impl ReleaseDuty {
    /// Construct Duty 7 rooted at the front's server-owned `global` directory.
    pub fn new(global: &Path) -> Self {
        let mut settings = ReleaseSettings::with_estate_root(estate_root_for_global(global));
        let fleet_settings_path = fleet_global_for(global).join("settings.json");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        settings.units = settings.units.with_fleet_settings(&fleet_settings_path, now);
        settings.door.fleet_settings_path = fleet_settings_path.display().to_string();
        settings.global_root = Some(global.to_path_buf());
        Self::with_settings(settings)
    }

    /// Construct Duty 7 with explicit settings.
    pub fn with_settings(settings: ReleaseSettings) -> Self {
        Self { settings, export_check: None }
    }

    /// Run admitted export checks in the front's short-lived worker, never retrying them here.
    pub fn with_export_check(mut self, run: ExportCheck) -> Self {
        self.export_check = Some(run);
        self
    }
}

/// Fail-closed read/write classifier for `WORDS_OP` (`cli.run`) across every Duty 7 verb/flag:
/// - `pieces`, `pieces list`, `pieces show ...` -> `false` (read-only)
/// - `release ...` / `fab release ...` -> `false` iff `parse_release_argv` succeeds AND
///   `ParsedReleaseCommand::is_read_only()` is `true`
/// - Every mutating command, unknown verb, or malformed argv -> `true` (fail-closed)
///   so retried writes always join the front's attempts memo.
pub fn release_writes(request: &Map<String, Value>) -> bool {
    let Some(words) = fleetd_infra::duty::words(request) else {
        return true;
    };
    match words.first().map(String::as_str) {
        Some("pieces") => {
            let Ok(parsed) = argv::parse(PIECES_GRAMMAR, &words[1..]) else {
                return true;
            };
            let pos: Vec<&str> = parsed.remaining.iter().map(|t| t.text.as_str()).collect();
            !matches!(pos.as_slice(), [] | ["list"] | ["show", _])
        }
        Some("release") => parse_release_argv(&words[1..])
            .map(|cmd| !cmd.is_read_only())
            .unwrap_or(true),
        Some("fab") if words.get(1).map(String::as_str) == Some("release") => {
            parse_release_argv(&words[2..])
                .map(|cmd| !cmd.is_read_only())
                .unwrap_or(true)
        }
        _ => true,
    }
}

/// The `cli.run` verbs this duty answers, each the first words of a CLI ledger row naming duty 7
/// (`invocation:routes:fab release`, the nightly rows spelled beneath it, and `invocation:routes:fleet pieces`).
pub const VERBS: [&str; 2] = ["release", "pieces"];

impl Duty for ReleaseDuty {
    fn number(&self) -> u8 {
        7
    }

    fn ops(&self) -> &[&'static str] {
        &[]
    }

    fn verbs(&self) -> &[&'static str] {
        &VERBS
    }

    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(release_writes as Writes)
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.caller.is_none() {
            return Err(Refusal::new("authentication_required"));
        }
        if call.op != WORDS_OP {
            return Err(Refusal::new("unsupported_operation"));
        }
        let now_secs = crate::now_epoch_secs().ok_or_else(|| {
            Refusal::with("internal_error", "the wall clock reads no UTC instant")
        })?;
        let words = call.words();
        // A seat pin moves the hook path of another seat: the caller must hold the move's capability now, read live.
        if let Some(cap) = release_capability(&words) {
            call.roster.authorize(call.caller.unwrap_or(&Value::Null), cap)?;
        }
        let release = match words.first().map(String::as_str) {
            Some("pieces") => return Ok(serve_pieces(&self.settings, &words[1..], call.caller, now_secs).to_value()),
            Some("release") => &words[..],
            Some("fab") if words.get(1).map(String::as_str) == Some("release") => &words[1..],
            _ => return Err(Refusal::new("unsupported_operation")),
        };
        if let Some(run) = self.export_check.filter(|_| is_export_check(&release[1..])) {
            let global = self.settings.global_root.as_deref().unwrap_or(&self.settings.estate_root);
            return Ok(run(global, &release[1..], call.left()));
        }
        Ok(serve_release_argv_as(&self.settings, release, now_secs, caller_name(call.caller)).to_value())
    }
}

/// Only an actual check, including `--check --all-tracked`, gets a worker. The deadline
/// extension for `--check` without a target is a separate, narrower policy of the front.
pub fn is_export_check(args: &[String]) -> bool {
    args.first().is_some_and(|w| w == "export") && matches!(parse_release_argv(args),
        Ok(ParsedReleaseCommand::ExportTree { check: true, dry_run: false, .. }
            | ParsedReleaseCommand::ExportNameCounts { .. }))
}

/// The capability a `release ...` write asks of its caller beyond authentication, when it asks one: `seat-pin` and
/// `seat-unpin` (not their `--dry-run`) ask [`crate::door::SEAT_PIN_CAPABILITY`].
fn release_capability(words: &[String]) -> Option<&'static str> {
    let tail = match words.first().map(String::as_str) {
        Some("fab") if words.get(1).map(String::as_str) == Some("release") => &words[2..],
        Some("release") => &words[1..],
        _ => return None,
    };
    match parse_release_argv(tail).ok()? {
        ParsedReleaseCommand::DoorSeatPin { dry_run: false, .. } | ParsedReleaseCommand::DoorSeatUnpin { dry_run: false, .. } => {
            Some(crate::door::SEAT_PIN_CAPABILITY)
        }
        _ => None,
    }
}

/// Parse and execute a `release ...` (or `fab release ...`) argv slice against `settings`.
/// Invalid flags or usage errors return `CliAnswer` with `rc = 2` (`ExitCode::CODE_USAGE`).
pub fn serve_release_argv(settings: &ReleaseSettings, words: &[String], now_secs: u64) -> CliAnswer {
    serve_release_argv_as(settings, words, now_secs, None)
}

/// The proved caller's name, which a seat pin's record and journal row carry as its actor.
fn caller_name(caller: Option<&Value>) -> Option<&str> {
    caller.and_then(|c| c.get("name")).and_then(Value::as_str).filter(|n| !n.is_empty())
}

/// [`serve_release_argv`] for an attested caller: a seat pin's actor is the caller the front proved, never a flag.
pub fn serve_release_argv_as(settings: &ReleaseSettings, words: &[String], now_secs: u64, attested: Option<&str>) -> CliAnswer {
    let tail = match words.first().map(String::as_str) {
        Some("fab") if words.get(1).map(String::as_str) == Some("release") => &words[2..],
        Some("release") => &words[1..],
        _ => words,
    };
    let as_json = tail.iter().take_while(|w| w.as_str() != "--").any(|w| w == "--json");
    let mut parsed = match parse_release_argv(tail) {
        Ok(cmd) => cmd,
        Err(err) => return error_to_cli_answer(&err),
    };
    if let (Some(who), ParsedReleaseCommand::DoorSeatPin { actor, .. } | ParsedReleaseCommand::DoorSeatUnpin { actor, .. }) = (attested, &mut parsed) {
        *actor = Some(who.to_owned());
    }
    let global = settings.global_root.as_deref().unwrap_or(&settings.estate_root);
    match parsed {
        ParsedReleaseCommand::ExportFollowStatus => {
            crate::export::follow::export_follow_status(global, &settings.estate_root, &settings.door, as_json, now_secs)
        }
        ParsedReleaseCommand::ExportFollowRun { timer, dry_run, force, public_cut, public_repo } => {
            if settings.global_root.is_none() && timer && !dry_run && !force && !as_json {
                export_follow_run(global, now_secs)
            } else {
                let opts = crate::export::follow::ExportFollowRunOpts { timer, dry_run, force, public_cut, public_repo, as_json };
                crate::export::follow::run_export_follow_pass(global, &settings.estate_root, &settings.door, &opts, now_secs)
            }
        }
        ParsedReleaseCommand::ExportNameCounts { sha, repo, names_file } => {
            let repo = Path::new(repo.as_deref().unwrap_or("."));
            let verdict_cap = crate::export::blobcache::verdict_cache_entries_from_global(global);
            // Even a Git or policy failure may name a file. Only return aggregates or an unmeasured marker.
            let disk_dir = verdict_disk_dir(global);
            let (rc, report) = match crate::export::land::private_names_by_prefix_with_disk(repo, &sha, Path::new(&names_file), verdict_cap, Some(&disk_dir)) {
                Ok(counts) => {
                    let total: usize = counts.values().sum();
                    (if total == 0 { 0 } else { 1 }, serde_json::json!({"total": total, "by_prefix": counts}))
                }
                Err(_) => (2, serde_json::json!({"unmeasured": true})),
            };
            CliAnswer::out(rc, vec![report.to_string()])
        }
        ParsedReleaseCommand::ExportTree { sha, repo, to, check, dry_run, names_file, needles_file, pull_label, onto } => {
            match onto {
                Some(onto) => serve_export_onto(global, sha, onto, repo, names_file, needles_file),
                None => serve_export_tree(global, sha, repo, to, check || dry_run, names_file, needles_file, pull_label, as_json, now_secs),
            }
        }
        ParsedReleaseCommand::NightlyStatus(opts) => {
            crate::nightly::serve_nightly_status(settings, &opts, now_secs)
        }
        ParsedReleaseCommand::NightlyRun(opts) => {
            crate::nightly::serve_nightly_run(settings, &opts, now_secs)
        }
        other => match execute_parsed_release(settings, other, now_secs) {
            Ok(out) => output_to_cli_answer(out, as_json),
            Err(err) => error_to_cli_answer(&err),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn serve_export_tree(
    global: &Path,
    sha: String,
    repo: Option<String>,
    to: Option<String>,
    check_only: bool,
    names_file: Option<String>,
    needles_file: Option<String>,
    pull_label: Option<String>,
    as_json: bool,
    now_secs: u64,
) -> CliAnswer {
    let repo_path = repo.map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    // A written export waits for HARM-1, and is of the very commit its receipt judged; a check writes nothing.
    let (sha, harm1) = if check_only {
        (sha, None)
    } else {
        match crate::export::follow::harm1_gate_rev(global, &repo_path, &sha, now_secs) {
            Ok((full, pass)) => (full, Some(pass)),
            Err(why) => return CliAnswer::refuse(1, why),
        }
    };
    use crate::export::scrub::{resolve_list_file, NAMES_FILE, NEEDLES_FILE};
    let names_path = names_file.map(PathBuf::from).unwrap_or_else(|| resolve_list_file(Some(global), NAMES_FILE));
    let needles_path = needles_file.map(PathBuf::from).unwrap_or_else(|| resolve_list_file(Some(global), NEEDLES_FILE));
    let opts = crate::export::ExportOptions {
        repo: repo_path,
        sha,
        target: to,
        mode: if check_only { crate::export::ExportMode::Check } else { crate::export::ExportMode::Apply },
        names_file: names_path,
        needles_file: needles_path,
        patterns_setting: None,
        pull_label,
    };
    let verdict_cap = crate::export::blobcache::verdict_cache_entries_from_global(global);
    let disk_dir = verdict_disk_dir(global);
    let outcome = crate::export::export_tree_with_disk_verdicts(&opts, verdict_cap, Some(&disk_dir));
    match outcome {
        Ok(outcome) => {
            let rc = if outcome.ok { 0 } else { 1 };
            let notes: Vec<String> = outcome.refusals.iter().map(|r| format!("REFUSED {r}")).collect();
            let lines = if as_json {
                let mut doc = serde_json::json!(&outcome);
                if let Some(pass) = &harm1 {
                    doc["harm1"] = pass.to_json();
                }
                vec![doc.to_string()]
            } else {
                let mut l: Vec<String> = harm1.iter().map(crate::export::follow::Harm1Pass::line).collect();
                for w in &outcome.warnings {
                    l.push(format!("WARN {w}"));
                }
                l.push(outcome.summary.clone());
                l
            };
            CliAnswer { lines, notes, rc }
        }
        Err(err) => error_to_cli_answer(&err),
    }
}

/// `fab release export <tip> --check --onto <main>` (12-14, meta b8f6d160): the one check a builder and the batch
/// (scripts/land-gate --export) both run. It judges the merge of the tip onto main against main: the export's refusal
/// count may not grow, and the merge may add no private name to any tracked file (export::land, the tests and fixtures
/// the export omits included). It was two checks: a builder's export check of the tip alone passed two tips (12-14) that
/// the batch's check of the merge failed with 4 and 7 names. One JSON line, never a name; rc 0 green, 1 red, 2 unmeasured.
fn serve_export_onto(
    global: &Path,
    tip: String,
    onto: String,
    repo: Option<String>,
    names_file: Option<String>,
    needles_file: Option<String>,
) -> CliAnswer {
    use crate::export::scrub::{resolve_list_file, NAMES_FILE, NEEDLES_FILE};
    let repo_path = repo.map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    let names_path = names_file.map(PathBuf::from).unwrap_or_else(|| resolve_list_file(Some(global), NAMES_FILE));
    let needles_path = needles_file.map(PathBuf::from).unwrap_or_else(|| resolve_list_file(Some(global), NEEDLES_FILE));
    let verdict_cap = crate::export::blobcache::verdict_cache_entries_from_global(global);
    let disk_dir = verdict_disk_dir(global);
    let run = OntoRun { verdict_cap, disk_dir: Some(&disk_dir) };
    match export_onto(&repo_path, &tip, &onto, &names_path, &needles_path, &run) {
        Ok(v) => {
            let rc = if v.get("ok").and_then(serde_json::Value::as_bool) == Some(true) { 0 } else { 1 };
            CliAnswer { lines: vec![v.to_string()], notes: Vec::new(), rc }
        }
        Err(why) => CliAnswer { lines: vec![serde_json::json!({"ok": false, "unmeasured": why}).to_string()], notes: Vec::new(), rc: 2 },
    }
}

/// Where the on-disk export verdict cache lives: `<fleet global>/.state/export-verdicts`, beside
/// the other `.state` records (owner-words, owner-pushes, reflex-state). Unwritable or absent is
/// all-miss, never an error.
fn verdict_disk_dir(global: &Path) -> PathBuf {
    fleet_global_for(global).join(".state").join("export-verdicts")
}

fn onto_git(repo: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<crate::export::GitRan, String> {
    crate::export::git_cmd(repo, args, None, env).map_err(|e| e.to_string())
}

/// The commit export_onto judges: the tip itself when it already descends from main, else a merge commit of the two
/// (git merge-tree, then commit-tree with a fixed identity and date, so the same pair is the same commit; no worktree,
/// no ref). A tip that does not merge cleanly is unmeasured, never green.
pub(crate) fn merged_onto(repo: &Path, base: &str, tip: &str) -> Result<String, String> {
    if onto_git(repo, &["merge-base", "--is-ancestor", base, tip], &[])?.ok() {
        return Ok(tip.to_owned());
    }
    let tree = onto_git(repo, &["merge-tree", "--write-tree", base, tip], &[])?;
    if !tree.ok() {
        return Err("the tip does not merge onto main cleanly".to_owned());
    }
    let tree = tree.out_text().lines().next().unwrap_or("").trim().to_owned();
    let id = [("GIT_AUTHOR_NAME", "fab release export"), ("GIT_AUTHOR_EMAIL", "export-check@example.invalid"),
              ("GIT_COMMITTER_NAME", "fab release export"), ("GIT_COMMITTER_EMAIL", "export-check@example.invalid"),
              ("GIT_AUTHOR_DATE", "@0 +0000"), ("GIT_COMMITTER_DATE", "@0 +0000")];
    let made = onto_git(repo, &["commit-tree", &tree, "-p", base, "-p", tip, "-m", "export check: the tip merged onto main"], &id)?;
    let sha = made.out_text().trim().to_owned();
    if !made.ok() || sha.len() != 40 {
        return Err("the merge commit could not be written".to_owned());
    }
    Ok(sha)
}

/// The per-run export settings `export_onto` threads into both tree checks.
struct OntoRun<'a> {
    verdict_cap: usize,
    disk_dir: Option<&'a Path>,
}

fn export_onto(repo: &Path, tip: &str, onto: &str, names: &Path, needles: &Path, run: &OntoRun<'_>) -> Result<serde_json::Value, String> {
    // FLEET_EXPORT_ONTO_SERIAL=1 keeps the old serial order for A/B timing proof.
    export_onto_inner(repo, tip, onto, names, needles, run, std::env::var_os("FLEET_EXPORT_ONTO_SERIAL").is_none())
}

fn export_onto_inner(repo: &Path, tip: &str, onto: &str, names: &Path, needles: &Path, shared: &OntoRun<'_>, parallel: bool) -> Result<serde_json::Value, String> {
    use crate::export::scrub::ScrubClass;
    let rev = |r: &str| -> Result<String, String> {
        let ran = onto_git(repo, &["rev-parse", "--verify", "--end-of-options", &format!("{r}^{{commit}}")], &[])?;
        let sha = ran.out_text().trim().to_owned();
        if ran.ok() && sha.len() == 40 { Ok(sha) } else { Err("a commit does not read".to_owned()) }
    };
    let (base, tip) = (rev(onto)?, rev(tip)?);
    let merged = merged_onto(repo, &base, &tip)?;
    let run = |sha: &str| {
        crate::export::export_tree_with_disk_verdicts(&crate::export::ExportOptions {
            repo: repo.to_path_buf(),
            sha: sha.to_owned(),
            target: None,
            mode: crate::export::ExportMode::Check,
            names_file: names.to_path_buf(),
            needles_file: needles.to_path_buf(),
            patterns_setting: None,
            pull_label: None,
        }, shared.verdict_cap, shared.disk_dir)
        .map_err(|e| format!("the export check did not run: {e}"))
    };
    // The two exports are independent: each reads the same lists and shares only the process-local
    // caches in export/blobcache.rs, whose entries are keyed on content OIDs and policy digests, so
    // concurrent hits and inserts answer exactly what the serial order answered (a verdict computed
    // by either thread is the deterministic scrub of the same bytes under the same digest).
    let (b, m) = if !parallel {
        (run(&base)?, run(&merged)?)
    } else {
        let (rb, rm) = std::thread::scope(|s| {
            let base_run = s.spawn(|| run(&base));
            let merged_run = s.spawn(|| run(&merged));
            let joined = |h: std::thread::ScopedJoinHandle<'_, Result<crate::export::ExportOutcome, String>>| match h.join() {
                Ok(r) => r,
                Err(e) => std::panic::resume_unwind(e),
            };
            (joined(base_run), joined(merged_run))
        });
        (rb?, rm?)
    };
    let unknown = |o: &crate::export::ExportOutcome| {
        o.written || o.kept_files == 0
            || o.refusals.iter().any(|r| matches!(r.class, ScrubClass::PrivateNamesUnknown | ScrubClass::PrivateNeedlesUnknown))
    };
    if unknown(&b) || unknown(&m) {
        return Err("the export check could not read its lists or kept nothing".to_owned());
    }
    let land = crate::export::land::private_names_added(repo, &base, &merged, names)?;
    let mut classes: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for r in &m.refusals { *classes.entry(r.class.code()).or_default() += 1; }
    let ok = m.refusals.len() <= b.refusals.len() && land.added == 0;
    Ok(serde_json::json!({
        "onto": base,
        "tip": tip,
        "source": merged,
        "export_refusals": {"base": b.refusals.len(), "merged": m.refusals.len()},
        "merged_refusal_classes": classes,
        "private_names_added": land.added,
        "private_name_paths": land.paths.iter().map(|(p, n)| serde_json::json!({"path": p, "added": n})).collect::<Vec<_>>(),
        "ok": ok,
    }))
}

/// `fab export follow run [--timer]` (gen3 fabd/exportfollow.py `run` and `cmd_follow`), the fleet-export-follow
/// timer's pass: follows confirmed production deploys (or `bones.goal.candidate`) and exports a scrubbed,
/// parentless certified tree into the local bare repo named by `bones.goal.export_repo`.
pub fn export_follow_run(global: &Path, now_secs: u64) -> CliAnswer {
    let estate = estate_root_for_global(global);
    let door = crate::door::DoorSettings {
        fleet_settings_path: fleet_global_for(global).join("settings.json").display().to_string(),
        ..Default::default()
    };
    let opts = crate::export::follow::ExportFollowRunOpts { timer: true, ..Default::default() };
    crate::export::follow::run_export_follow_pass(global, &estate, &door, &opts, now_secs)
}

fn execute_parsed_release(
    settings: &ReleaseSettings,
    parsed: ParsedReleaseCommand,
    now_secs: u64,
) -> Result<CommandOutput, ReleaseError> {
    let estate = &settings.estate_root;
    let inspector = LinuxUnitInspector::default();
    let route = match parsed {
        ParsedReleaseCommand::FollowStatus => RouteCommand::FabReleaseFollow(FollowAction::Status),
        ParsedReleaseCommand::FollowRun { timer, front_down } => {
            let scope = crate::units::effective_estate_scope(crate::door::Channel::Prod, settings.door.estate_scope.as_deref()).ok().flatten();
            let front_unit = crate::units::scoped_unit_name(scope.as_deref(), &settings.follow.front_unit).unwrap_or_else(|_| settings.follow.front_unit.clone());
            let preconditions = probe_handover_preconditions(
                estate,
                &front_unit,
                &settings.follow,
                &inspector,
            )
            .ok();
            let probes = preconditions
                .as_ref()
                .and_then(|p| p.active_main_pid)
                .map(|pid| {
                    vec![probe_handover_once(
                        estate,
                        Path::new("/proc"),
                        pid,
                        0,
                        &settings.follow,
                    )]
                })
                .unwrap_or_default();
            RouteCommand::FabReleaseFollow(FollowAction::Run {
                timer,
                front_down,
                preconditions,
                probes,
            })
        }
        ParsedReleaseCommand::FollowBreakGlass(req) => {
            RouteCommand::FabReleaseFollow(FollowAction::BreakGlass(req))
        }
        ParsedReleaseCommand::FollowHandRollback { target_sha, actor, reason } => {
            RouteCommand::FabReleaseFollow(FollowAction::HandRollback { target_sha, actor, reason })
        }
        ParsedReleaseCommand::NightlyStatus(_) => {
            RouteCommand::FabReleaseNightly(NightlyAction::Status)
        }
        ParsedReleaseCommand::NightlyRun(opts) => {
            RouteCommand::FabReleaseNightly(NightlyAction::Run {
                dry_run: opts.dry_run,
            })
        }
        ParsedReleaseCommand::NightlyInstallTimer { .. } => {
            RouteCommand::FabReleaseNightly(NightlyAction::InstallTimer {
                path_input: UnitPathInput::installing_user(),
            })
        }
        ParsedReleaseCommand::ExportFollowStatus => {
            RouteCommand::FabReleaseExportFollow(ExportFollowAction::Status)
        }
        ParsedReleaseCommand::ExportFollowRun { .. } | ParsedReleaseCommand::ExportTree { .. }
        | ParsedReleaseCommand::ExportNameCounts { .. } => {
            return Err(ReleaseError::Usage("handled directly by serve_release_argv".to_owned()));
        }
        ParsedReleaseCommand::DoorStatus { channel } => RouteCommand::Door(match channel {
            Some(ch) => DoorCommand::Status { channel: ch },
            None => DoorCommand::StatusAll,
        }),
        ParsedReleaseCommand::DoorMint { channel, source_dir, sha } => {
            RouteCommand::Door(DoorCommand::Mint { source_dir: PathBuf::from(source_dir), sha, channel })
        }
        ParsedReleaseCommand::DoorLedger => RouteCommand::Door(DoorCommand::Ledger),
        ParsedReleaseCommand::DoorPromotion => RouteCommand::Door(DoorCommand::Promotion),
        ParsedReleaseCommand::DoorDeploy { channel, sha, source_dir } => {
            crate::validate_sha(&sha, settings.sha_hex_len)?;
            if let Some(src) = source_dir {
                if !channel.releases_root(estate, &settings.door).join(&sha).exists() {
                    crate::door::mint_and_seal(estate, Path::new(&src), &sha, channel, None, settings, now_secs)?;
                }
            }
            let gates = run_pre_flip_gates(estate, channel, &sha, settings);
            RouteCommand::Door(DoorCommand::Deploy { sha, channel, gates })
        }
        ParsedReleaseCommand::DoorHotfix {
            channel,
            sha,
            reason,
        } => {
            crate::validate_sha(&sha, settings.sha_hex_len)?;
            let gates = run_pre_flip_gates(estate, channel, &sha, settings);
            RouteCommand::Door(DoorCommand::Hotfix {
                sha,
                channel,
                reason,
                gates,
            })
        }
        ParsedReleaseCommand::DoorPromote { sha } => RouteCommand::Door(DoorCommand::Promote { sha }),
        ParsedReleaseCommand::DoorRollback {
            channel,
            target_sha,
            expected_front,
        } => RouteCommand::Door(DoorCommand::Rollback {
            channel,
            target_sha,
            expected_front,
        }),
        ParsedReleaseCommand::DoorHold { reason, clear } => {
            RouteCommand::Door(DoorCommand::Hold { reason, clear })
        }
        ParsedReleaseCommand::DoorPin { sha, reason } => {
            RouteCommand::Door(DoorCommand::Pin { sha, reason })
        }
        ParsedReleaseCommand::DoorUnpin { sha } => RouteCommand::Door(DoorCommand::Unpin { sha }),
        ParsedReleaseCommand::DoorSeatPin { seat, target, reason, actor, dry_run } => {
            RouteCommand::Door(DoorCommand::SeatPin { seat, target, reason, actor, dry_run })
        }
        ParsedReleaseCommand::DoorSeatUnpin { seat, actor, dry_run } => {
            RouteCommand::Door(DoorCommand::SeatUnpin { seat, actor, dry_run })
        }
        ParsedReleaseCommand::DoorStartRehearsal { channel, sha } => {
            RouteCommand::Door(DoorCommand::StartRehearsal { sha, channel })
        }
        ParsedReleaseCommand::DoorGc {
            channel,
            dry_run,
            force,
            scheduled,
            apply,
            gen5,
        } => {
            if dry_run && apply {
                return Err(ReleaseError::Usage("--dry-run and --apply disagree".to_owned()));
            }
            let scan = |releases_dir: &Path, estate_root: &Path| {
                if force {
                    crate::door::ProcSnapshot::scanned(std::collections::BTreeSet::new())
                } else {
                    let trash_root = estate_root.join(&settings.door.trash_dir);
                    scan_proc_snapshot(Path::new("/proc"), &[releases_dir, &trash_root], settings.sha_hex_len)
                }
            };
            let (mode, report_only_scheduled) = if dry_run {
                (GcMode::DryRun, false)
            } else if scheduled && !apply && !crate::door::gc_auto_apply_enabled(&settings.door)? {
                (GcMode::DryRun, true)
            } else {
                (GcMode::HubTrash, false)
            };
            let mut out = if gen5 == crate::argv::GcGen5::Only {
                CommandOutput::ok(String::new(), None)
            } else {
                dispatch(
                    RouteCommand::Door(DoorCommand::Gc {
                        channel,
                        mode,
                        proc_snapshot: scan(&channel.releases_root(estate, &settings.door), estate),
                    }),
                    settings,
                    now_secs,
                )?
            };
            // The Gen5 follower's estate is a second folder of releases; one pass collects both, so the one timer covers it.
            if gen5 != crate::argv::GcGen5::Skip {
                let line = match crate::door::gen5_estate_root(&settings.door) {
                    None if gen5 == crate::argv::GcGen5::Only => {
                        return Err(ReleaseError::Usage("no release follower estate here (release.gen5_follow.estate_root has no live link)".to_owned()))
                    }
                    None => String::new(),
                    Some(root) => {
                        let snapshot = scan(&root.join(&settings.door.releases_dir), &root);
                        match crate::door::run_gen5_gc(&root, estate, mode, &snapshot, &settings.door, now_secs)? {
                            crate::door::Gen5Gc::Busy(why) => format!("follower gc skipped: {why}"),
                            crate::door::Gen5Gc::Ran(report) => {
                                let line = format!("follower gc {}", report.summary());
                                let value = serde_json::to_value(&report)?;
                                out.payload = Some(match out.payload.take() {
                                    Some(Value::Object(mut prod)) => {
                                        prod.insert("gen5".to_owned(), value);
                                        Value::Object(prod)
                                    }
                                    _ => value,
                                });
                                line
                            }
                        }
                    }
                };
                if !line.is_empty() {
                    out.stdout = if out.stdout.is_empty() { line } else { format!("{}\n{line}", out.stdout.trim_end()) };
                }
            }
            if report_only_scheduled {
                out.stdout = format!(
                    "fleet gc: scheduled pass, report only (door.gc_auto_apply is off)\n{}",
                    out.stdout
                );
            }
            return Ok(out);
        }
        ParsedReleaseCommand::DoorDrainCalls => {
            let active_calls = count_active_call_scopes(&inspector)?;
            RouteCommand::Door(DoorCommand::DrainCalls {
                active_calls,
                elapsed_secs: 0,
            })
        }
        ParsedReleaseCommand::DoorRestartResidents { units, live_jobs, batch_size } => {
            if live_jobs.is_none() && batch_size.is_none() {
                RouteCommand::Door(DoorCommand::RestartResidents { units })
            } else {
                RouteCommand::Door(DoorCommand::RestartResidentsPaced { units, live_jobs, batch_size })
            }
        }
        ParsedReleaseCommand::DoorHandRollback { channel, target_sha, actor, reason } => {
            RouteCommand::Door(DoorCommand::HandRollback { channel, target_sha, actor, reason })
        }
        ParsedReleaseCommand::DoorRollbackHold { channel, target_sha, reason, expires_at, clear } => {
            RouteCommand::Door(DoorCommand::RollbackHold { channel, target_sha, reason, expires_at, clear })
        }
        ParsedReleaseCommand::DoorForkWatch { channel, forks_per_sec } => {
            let parsed_rate = forks_per_sec.as_deref().map(|raw| {
                raw.parse::<f64>().map_err(|_| ReleaseError::Usage(format!("invalid --forks-per-sec value: {raw}")))
            }).transpose()?;
            RouteCommand::Door(DoorCommand::ForkWatch { channel, forks_per_sec: parsed_rate })
        }
        ParsedReleaseCommand::DoorSettingCanaryOpen { key, old_value_json, new_value_json, actor, reason, incarnation, release_sha } => {
            RouteCommand::Door(DoorCommand::SettingCanaryOpen {
                key, old_value: serde_json::from_str(&old_value_json)?, new_value: serde_json::from_str(&new_value_json)?,
                actor, reason, incarnation, release_sha,
            })
        }
        ParsedReleaseCommand::DoorSettingCanaryTick { settings_file } => {
            RouteCommand::Door(DoorCommand::SettingCanaryTick { settings_file: settings_file.map(std::path::PathBuf::from) })
        }
        ParsedReleaseCommand::DoorSettingCanaryStatus => RouteCommand::Door(DoorCommand::SettingCanaryStatus),
        ParsedReleaseCommand::DoorInstallUnits { channel, sha, scope, unit_dir } => {
            RouteCommand::Door(DoorCommand::InstallUnits { channel, sha, scope, unit_dir: unit_dir.map(PathBuf::from) })
        }
        ParsedReleaseCommand::DoorGateUnits { channel, sha, scope, unit_dir, bed } => {
            RouteCommand::Door(DoorCommand::GateUnits { channel, sha, scope, unit_dir: unit_dir.map(PathBuf::from), bed })
        }
        ParsedReleaseCommand::DoorInstallLandResident { dest_key, repo_dir, queue_dir, unit_dir, tmpdir, enable_boot } => {
            RouteCommand::Door(DoorCommand::InstallLandResident { dest_key, repo_dir, queue_dir, unit_dir: unit_dir.map(PathBuf::from), tmpdir, enable_boot })
        }
        ParsedReleaseCommand::DoorBoxWeight { apply, settings_file, unit_dir } => {
            RouteCommand::Door(DoorCommand::BoxWeight {
                apply,
                settings_file: settings_file.map(PathBuf::from),
                unit_dir: unit_dir.map(PathBuf::from),
            })
        }
        ParsedReleaseCommand::DoorPointCurrent { channel, sha } => {
            RouteCommand::Door(DoorCommand::PointCurrent { channel, sha })
        }
        ParsedReleaseCommand::DoorReadOnly { subcommand } => match subcommand.as_str() {
            "seats" => RouteCommand::Door(DoorCommand::Seats),
            "claude-changes" => RouteCommand::Door(DoorCommand::ClaudeChanges),
            "duties" => RouteCommand::Door(DoorCommand::Duties),
            "host-files" => RouteCommand::Door(DoorCommand::HostFiles),
            "native-route-plan" => RouteCommand::Door(DoorCommand::NativeRoutePlan),
            other => {
                return Err(ReleaseError::Usage(format!(
                    "unknown door subcommand: {other}"
                )));
            }
        },
        ParsedReleaseCommand::DoorHooks => RouteCommand::Door(DoorCommand::Hooks),
    };
    dispatch(route, settings, now_secs)
}

fn serve_pieces(
    settings: &ReleaseSettings,
    args: &[String],
    caller: Option<&Value>,
    now_secs: u64,
) -> CliAnswer {
    let global = fleet_global_for(
        settings
            .global_root
            .as_deref()
            .unwrap_or(&settings.estate_root),
    );
    crate::pieces::serve(global, args, caller, now_secs)
}

fn output_to_cli_answer(out: CommandOutput, as_json: bool) -> CliAnswer {
    let lines = if as_json {
        match out.payload.and_then(|v| serde_json::to_string(&v).ok()) {
            Some(s) => vec![s],
            None => split_non_empty(&out.stdout),
        }
    } else {
        split_non_empty(&out.stdout)
    };
    CliAnswer {
        lines,
        notes: split_non_empty(&out.stderr),
        rc: out.exit_code.code(),
    }
}

fn error_to_cli_answer(err: &ReleaseError) -> CliAnswer {
    CliAnswer::refuse(err.exit_code().code(), err.to_string())
}

fn split_non_empty(text: &str) -> Vec<String> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.lines().map(str::to_owned).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::duty::Roster;
    use serde_json::json;
    use std::time::Instant;

    struct Nobody;

    impl Roster for Nobody {
        fn known(&self, _name: &str) -> Option<bool> {
            None
        }
    }

    fn words_request(words: &[&str]) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("words".into(), json!(words));
        m
    }

    #[test]
    fn writes_classifier_separates_reads_from_mutations_fail_closed() {
        let duty = ReleaseDuty::new(Path::new("/tmp"));
        let classify = duty.writes(WORDS_OP).expect("cli.run must have classifier");
        assert!(duty.writes("other.op").is_none());

        assert!(!classify(&words_request(&["pieces"])));
        assert!(!classify(&words_request(&["pieces", "list"])));
        assert!(!classify(&words_request(&["pieces", "--json", "list"])));
        assert!(!classify(&words_request(&["pieces", "show", "core"])));

        assert!(classify(&words_request(&["pieces", "uninstall", "core"])));
        assert!(classify(&words_request(&[
            "pieces", "restore", "core", "core-1"
        ])));
        assert!(classify(&words_request(&["pieces", "unknown"])));
        assert!(classify(&Map::new()));
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test User")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test User")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .args(args)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// The two export checks `export_onto` joins answer byte-for-byte the same whether they ran on
    /// two threads or serially. `verdict_cap = 0` disables every process-local cache, so both calls
    /// below recompute every verdict from the objects — the parallel answer cannot lean on a warm
    /// cache the serial answer filled.
    #[test]
    fn export_onto_parallel_answer_is_byte_identical_to_serial() {
        let nonce = fleetd_infra::crypto::random_bytes::<6>()
            .map(|b| fleetd_infra::crypto::hex_encode(&b))
            .unwrap_or_else(|_| format!("{}", std::process::id()));
        let dir = std::env::temp_dir().join(format!("g5-export-onto-par-{nonce}"));
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("export")).unwrap();
        std::fs::create_dir_all(repo.join("checks")).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        let write = |rel: &str, body: &[u8]| std::fs::write(repo.join(rel), body).unwrap();
        write("LICENSE", b"AGPL-3.0\n");
        write("README.md", b"# onto fixture\n");
        write("src/lib.rs", b"pub const WORD: &str = \"cleanword\";\n");
        write("export/manifest.json", br#"{"author":{"name":"Export Bot","email":"export@example.invalid"},"max_file_bytes":4194304,"include":[{"path":"LICENSE","why":"licence"},{"path":"README.md","why":"readme"},{"path":"src/","why":"code"}],"exclude":[{"path":"export/","why":"manifest"},{"path":"checks/","why":"policy"}]}"#);
        write("checks/settings.json", br#"{"leak":{"names_keys":["private-names"],"allow_file":"checks/allow.json","id_len":12},"unscanned_dirs":[]}"#);
        write("checks/allow.json", br#"{"rows": []}"#);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        write("src/lib.rs", b"pub const WORD: &str = \"cleanword\";\npub const MORE: u32 = 2;\n");
        git(&repo, &["commit", "-q", "-am", "tip"]);
        let tip = git(&repo, &["rev-parse", "HEAD"]);
        let names = dir.join("local-names.json");
        let needles = dir.join("private-needles.txt");
        std::fs::write(&names, r#"{"private-names": ["unrelatedword"]}"#).unwrap();
        std::fs::write(&needles, "").unwrap();
        let run = OntoRun { verdict_cap: 0, disk_dir: None };
        let serial = export_onto_inner(&repo, &tip, &base, &names, &needles, &run, false).expect("serial export_onto");
        let parallel = export_onto_inner(&repo, &tip, &base, &names, &needles, &run, true).expect("parallel export_onto");
        assert_eq!(serial["ok"], true, "fixture check should be green: {serial}");
        assert_eq!(serial.to_string(), parallel.to_string(), "parallel and serial verdicts must be byte-identical");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn call_refuses_unauthenticated_and_serves_authenticated_pieces() {
        let nonce = fleetd_infra::crypto::random_bytes::<6>()
            .map(|b| fleetd_infra::crypto::hex_encode(&b))
            .unwrap_or_else(|_| format!("{}", std::process::id()));
        let dir = std::env::temp_dir().join(format!("g5-release-duty-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();

        let duty = ReleaseDuty::new(&dir);
        assert_eq!(duty.number(), 7);
        assert!(duty.ops().is_empty());

        let req = words_request(&["pieces", "list"]);
        let unauth = duty.call(&Call {
            op: WORDS_OP,
            request: &req,
            caller: None,
            roster: &Nobody,
            deadline: Instant::now(),
        });
        assert_eq!(unauth.unwrap_err().reason, "authentication_required");

        let caller = json!({"principal_id": "p-release-test", "name": "tester"});
        let ok = duty
            .call(&Call {
                op: WORDS_OP,
                request: &req,
                caller: Some(&caller),
                roster: &Nobody,
                deadline: Instant::now(),
            })
            .unwrap();
        assert_eq!(ok["rc"], 0);
        let lines = ok["lines"].as_array().unwrap();
        assert!(lines.iter().any(|l| l.as_str().is_some_and(|s| s.contains("tuning"))));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
