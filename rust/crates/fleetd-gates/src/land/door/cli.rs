//! Exposes machine-readable JSON subcommands backed directly by
//! `fleetd_gates::land::door::{journal,state,plan,merge,driver}`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use fleetd_infra::fs::{open_no_follow, read_regular};
use serde_json::{json, Value};

use super::driver::{
    compute_selection_digest, inspect_tree_entries, kick_release_follow, publish_fast_forward_cas,
    publish_fast_forward_cas_chain, publish_via_door_url, reconcile_post_crash_with_work,
    write_land_receipt_with_parts, DoorPublishResult, LandReceipt, PublishResult, ReconcileOutcome,
};
use super::journal::{
    encode_events, parse_jsonl, AgreementRef, DoorEvent, PublishIntent, PublishOutcome,
    SelectionOutcome,
};
use super::merge::{merge_keyed_jsonl, MergeOutcome, MergePolicy, MergeRule, Sides};
use super::plan::{
    builder_gate_reuse, derive_reversible, derive_speculative_depth, plan_delta, DoorSettings,
    PlannedSelectionStatus, SelectionClosure, TreeEntry as PlanTreeEntry,
};
use super::state::{ComposeStatus, DoorState, PublishReconciliation, TicketPriority, TicketStatus};

/// Execute a `land-door` subcommand using standard I/O.
pub fn run(args: &[String]) -> i32 {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let stderr = io::stderr();
    let mut in_lock = stdin.lock();
    let mut out_lock = stdout.lock();
    let mut err_lock = stderr.lock();
    run_with_io(args, &mut in_lock, &mut out_lock, &mut err_lock)
}

const LAND_DOOR_USAGE: &str = "\
usage: fleetd land-door <reconcile|enqueue|compose-start|merge-file|plan-delta|record-verdict|andon-check|publish-cas|record-ejection|shadow-train|train|verdict|status> [args...]
  train: manual scratch-only rehearsal (NOT an isolated live shadow; no live --apply, no resident wiring, no proof from caller JSON).
         Run only against a disposable clone + copied queue/journal with a trusted --gate-cmd running without live write authority;
         --gate-cmd executes via `sh -c` with the caller's inherited authority before receipt-shape checking.";

/// Execute a `land-door` subcommand with explicit I/O streams.
pub fn run_with_io(
    args: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let Some((sub, rest)) = args.split_first() else {
        let _ = writeln!(stderr, "{LAND_DOOR_USAGE}");
        return 2;
    };
    let result = match sub.as_str() {
        "--help" | "-h" => writeln!(stdout, "{LAND_DOOR_USAGE}")
            .map(|()| 0)
            .map_err(|e| CliErr::runtime(format!("stdout write failed: {e}"))),
        "reconcile" => cmd_reconcile(rest, stdout),
        "enqueue" => cmd_enqueue(rest, stdout),
        "compose-start" => cmd_compose_start(rest, stdout),
        "merge-file" => cmd_merge_file(rest, stdout, stderr),
        "plan-delta" => cmd_plan_delta(rest, stdin, stdout),
        "record-verdict" => cmd_record_verdict(rest, stdout),
        "andon-check" => cmd_andon_check(rest, stdout),
        "publish-cas" => cmd_publish_cas(rest, stdout),
        "record-ejection" => cmd_record_ejection(rest, stdout),
        "shadow-train" => super::shadow::cli_run(rest, stdout)
            .map_err(|(code, msg)| CliErr { code, msg }),
        "train" => super::train::cli_run(rest, stdout)
            .map_err(|(code, msg)| CliErr { code, msg }),
        "verdict" => super::super::pushtests::tree_verdict::cli_run(rest, stdout)
            .map_err(|(code, msg)| CliErr { code, msg }),
        "status" => cmd_status(rest, stdout),
        "report-fab-home" => cmd_report_fab_home(rest, stdout),
        "rung" => super::super::rung::cli_run(rest, stdin, stdout).map_err(CliErr::usage),
        "push-hook" => crate::pushhook::cli_dispatch(rest, stdin, stdout).map_err(CliErr::runtime),
        other => Err(CliErr::usage(format!("unknown subcommand {other:?}"))),
    };
    match result {
        Ok(code) => code,
        Err(err) => {
            let _ = writeln!(stderr, "land-door: {}", err.msg);
            err.code
        }
    }
}

struct CliErr {
    code: i32,
    msg: String,
}

impl CliErr {
    fn usage(msg: impl Into<String>) -> Self {
        Self {
            code: 2,
            msg: msg.into(),
        }
    }

    /// The door refused this ticket on its own rule (never-ship): exit 3, distinct from a usage error (2) or a
    /// runtime fault (1), so the land script answers the ticket and drives the rest.
    fn refused(msg: impl Into<String>) -> Self {
        Self {
            code: 3,
            msg: msg.into(),
        }
    }

    fn runtime(msg: impl Into<String>) -> Self {
        Self {
            code: 1,
            msg: msg.into(),
        }
    }
}

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, CliErr> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| CliErr::usage(format!("missing value for {flag}")))
}

fn parse_u64_flag(raw: &str, flag: &str) -> Result<u64, CliErr> {
    raw.parse::<u64>()
        .map_err(|_| CliErr::usage(format!("invalid integer for {flag}: {raw:?}")))
}

fn now_unix_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn write_json(out: &mut dyn Write, val: &Value) -> Result<(), CliErr> {
    let encoded = serde_json::to_string(val)
        .map_err(|e| CliErr::runtime(format!("json encode failed: {e}")))?;
    writeln!(out, "{encoded}").map_err(|e| CliErr::runtime(format!("stdout write failed: {e}")))
}

fn cmd_report_fab_home(args: &[String], out: &mut dyn Write) -> Result<i32, CliErr> {
    if !args.is_empty() {
        return Err(CliErr::usage("report-fab-home takes no arguments"));
    }
    let home = fleetd_infra::fabhome::fab_home()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| CliErr::runtime("cannot resolve an absolute Fab home"))?;
    let text = home.to_str().ok_or_else(|| CliErr::runtime("Fab home is not UTF-8"))?;
    write_json(out, &json!(text))?;
    Ok(0)
}

fn read_optional_utf8(path: &Path) -> Result<Option<String>, CliErr> {
    match read_regular(path) {
        Ok(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| CliErr::runtime(format!("{} is not valid UTF-8: {e}", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(CliErr::runtime(format!(
            "failed reading {}: {e}",
            path.display()
        ))),
    }
}

fn read_required_utf8(path: &Path) -> Result<String, CliErr> {
    let bytes = read_regular(path)
        .map_err(|e| CliErr::runtime(format!("failed reading {}: {e}", path.display())))?;
    String::from_utf8(bytes)
        .map_err(|e| CliErr::runtime(format!("{} is not valid UTF-8: {e}", path.display())))
}

fn load_settings(explicit: Option<&Path>, now_s: u64) -> Result<DoorSettings, CliErr> {
    if let Some(p) = explicit {
        let Some(raw) = read_optional_utf8(p)? else {
            return Ok(DoorSettings::default());
        };
        return DoorSettings::from_settings_json_at(&raw, now_s as f64)
            .map_err(|e| CliErr::runtime(format!("settings {}: {e}", p.display())));
    }
    if let Some(home) = fleetd_infra::fabhome::fab_home() {
        let p = home.join("_global").join("settings.json");
        if let Some(raw) = read_optional_utf8(&p)? {
            return DoorSettings::from_settings_json_at(&raw, now_s as f64)
                .map_err(|e| CliErr::runtime(format!("settings {}: {e}", p.display())));
        }
    }
    Ok(DoorSettings::default())
}

fn load_journal(path: &Path, settings: DoorSettings) -> Result<(DoorState, bool), CliErr> {
    let Some(raw) = read_optional_utf8(path)? else {
        return Ok((DoorState::new(settings), false));
    };
    let parsed = parse_jsonl(&raw)
        .map_err(|e| CliErr::runtime(format!("journal {}: {e}", path.display())))?;
    let truncated = parsed.truncated_trailing_line.is_some();
    Ok((DoorState::replay(settings, &parsed.events), truncated))
}

fn append_events(path: &Path, events: &[DoorEvent]) -> Result<(), CliErr> {
    if events.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| {
                CliErr::runtime(format!("failed creating {}: {e}", parent.display()))
            })?;
        }
    }
    let payload = encode_events(events);
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    let mut file = open_no_follow(path, &mut opts, true)
        .map_err(|e| CliErr::runtime(format!("failed opening {}: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| CliErr::runtime(format!("failed stating {}: {e}", path.display())))?;
    if !meta.is_file() {
        return Err(CliErr::runtime(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    file.write_all(payload.as_bytes())
        .map_err(|e| CliErr::runtime(format!("failed appending {}: {e}", path.display())))?;
    file.sync_all()
        .map_err(|e| CliErr::runtime(format!("failed syncing {}: {e}", path.display())))
}

fn write_output_file(path: &Path, content: &str) -> Result<(), CliErr> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| {
                CliErr::runtime(format!("failed creating {}: {e}", parent.display()))
            })?;
        }
    }
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    let mut file = open_no_follow(path, &mut opts, true)
        .map_err(|e| CliErr::runtime(format!("failed opening {}: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| CliErr::runtime(format!("failed stating {}: {e}", path.display())))?;
    if !meta.is_file() {
        return Err(CliErr::runtime(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    file.write_all(content.as_bytes())
        .map_err(|e| CliErr::runtime(format!("failed writing {}: {e}", path.display())))?;
    file.sync_all()
        .map_err(|e| CliErr::runtime(format!("failed syncing {}: {e}", path.display())))
}

fn contains_unanswered_marker(s: &str) -> bool {
    s.contains("NOT CHECKED") || s.contains("SELECT_JOB_UNANSWERED")
}

fn req_flag<T>(v: Option<T>, cmd: &str, flag: &str) -> Result<T, CliErr> {
    v.ok_or_else(|| CliErr::usage(format!("{cmd}: {flag} is required")))
}

fn cmd_reconcile(args: &[String], stdout: &mut dyn Write) -> Result<i32, CliErr> {
    let (mut journal, mut dest_repo, mut work_repo, mut settings_path) = (None, None, None, None);
    let (mut target_ref, mut now) = ("refs/heads/main".to_owned(), now_unix_s());
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--journal" => journal = Some(PathBuf::from(next_val(args, &mut i, "--journal")?)),
            "--dest-repo" => dest_repo = Some(PathBuf::from(next_val(args, &mut i, "--dest-repo")?)),
            "--work-repo" => work_repo = Some(PathBuf::from(next_val(args, &mut i, "--work-repo")?)),
            "--target-ref" => target_ref = next_val(args, &mut i, "--target-ref")?.to_owned(),
            "--settings" => settings_path = Some(PathBuf::from(next_val(args, &mut i, "--settings")?)),
            "--now" => now = parse_u64_flag(next_val(args, &mut i, "--now")?, "--now")?,
            other => return Err(CliErr::usage(format!("reconcile: unknown arg {other:?}"))),
        }
        i += 1;
    }
    let journal = req_flag(journal, "reconcile", "--journal")?;
    let dest_repo = req_flag(dest_repo, "reconcile", "--dest-repo")?;
    let (state, truncated) = load_journal(&journal, load_settings(settings_path.as_deref(), now)?)?;
    let Some(intent) = state.pending_publish_intent.as_ref() else {
        write_json(stdout, &json!({"status": "clean", "pending": false, "appended_events": 0, "truncated_trailing_line": truncated}))?;
        return Ok(0);
    };
    let outcome = reconcile_post_crash_with_work(&dest_repo, work_repo.as_deref(), &target_ref, &intent.expected_base, &intent.composed_commit).map_err(CliErr::runtime)?;
    match outcome {
        ReconcileOutcome::AlreadyPublished { live_oid } => {
            let events = match state.reconcile_publish_intent(&live_oid, true, now) {
                Some(PublishReconciliation::AlreadyPublished { events }) => events,
                _ => Vec::new(),
            };
            append_events(&journal, &events)?;
            write_json(stdout, &json!({"status": "already_published", "compose_id": intent.compose_id, "ticket_ids": intent.ticket_ids, "composed_commit": intent.composed_commit, "live_oid": live_oid, "appended_events": events.len()}))?;
        }
        ReconcileOutcome::Moved { live_oid } => {
            let events = match state.reconcile_publish_intent(&live_oid, false, now) {
                Some(PublishReconciliation::CasMoved { events }) => events,
                _ => Vec::new(),
            };
            append_events(&journal, &events)?;
            write_json(stdout, &json!({"status": "cas_moved", "compose_id": intent.compose_id, "ticket_ids": intent.ticket_ids, "expected_base": intent.expected_base, "live_oid": live_oid, "appended_events": events.len()}))?;
        }
        ReconcileOutcome::PendingSafeToRetry => {
            write_json(stdout, &json!({"status": "pending_safe_to_retry", "compose_id": intent.compose_id, "ticket_ids": intent.ticket_ids, "expected_base": intent.expected_base, "composed_commit": intent.composed_commit, "appended_events": 0}))?;
        }
    }
    Ok(0)
}

fn cmd_enqueue(args: &[String], stdout: &mut dyn Write) -> Result<i32, CliErr> {
    let mut journal: Option<PathBuf> = None;
    let mut ticket_id: Option<String> = None;
    let mut tip: Option<String> = None;
    let mut priority = "normal".to_owned();
    let mut queued_at = now_unix_s();
    let mut touched_paths: Vec<String> = Vec::new();
    let mut touches_manifest_pin = false;
    let mut caller_declared_irreversible = false;
    let mut agreement_id: Option<String> = None;
    let mut agreement_family: Option<String> = None;
    let mut agreement_digest: Option<String> = None;
    let mut builder_gate: Option<String> = None;
    let mut settings_path: Option<PathBuf> = None;
    let mut task_row: Option<String> = None;
    let mut checkout: Option<PathBuf> = None;
    // The lane the ticket was queued from and the repository it lives in: the row is resolved from the lane's own
    // binding (land::lanetask, the resolver the after-land attach reads), so the land script passes what the ticket
    // records and never a row of its own. The manifest is trusted main's, read at --manifest-rev in that repository.
    let mut lane: Option<String> = None;
    let mut repo: Option<PathBuf> = None;
    let mut manifest_rev: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--journal" => journal = Some(PathBuf::from(next_val(args, &mut i, "--journal")?)),
            "--ticket-id" => ticket_id = Some(next_val(args, &mut i, "--ticket-id")?.to_owned()),
            "--tip" => tip = Some(next_val(args, &mut i, "--tip")?.to_owned()),
            "--priority" => priority = next_val(args, &mut i, "--priority")?.to_owned(),
            "--builder-gate-job" => {
                builder_gate = Some(next_val(args, &mut i, "--builder-gate-job")?.to_owned())
            }
            "--queued-at" | "--now" => {
                queued_at = parse_u64_flag(next_val(args, &mut i, "--queued-at")?, "--queued-at")?
            }
            "--touched-path" => {
                touched_paths.push(next_val(args, &mut i, "--touched-path")?.to_owned())
            }
            "--touches-manifest-pin" | "--touches-prior-commit-pin" => touches_manifest_pin = true,
            "--caller-declared-irreversible" => caller_declared_irreversible = true,
            "--agreement-id" => {
                agreement_id = Some(next_val(args, &mut i, "--agreement-id")?.to_owned())
            }
            "--agreement-family" => {
                agreement_family = Some(next_val(args, &mut i, "--agreement-family")?.to_owned())
            }
            "--agreement-digest" => {
                agreement_digest = Some(next_val(args, &mut i, "--agreement-digest")?.to_owned())
            }
            "--settings" => {
                settings_path = Some(PathBuf::from(next_val(args, &mut i, "--settings")?))
            }
            "--task-row" => task_row = Some(next_val(args, &mut i, "--task-row")?.to_owned()),
            "--checkout" => checkout = Some(PathBuf::from(next_val(args, &mut i, "--checkout")?)),
            "--lane" => lane = Some(next_val(args, &mut i, "--lane")?.to_owned()),
            "--repo" => repo = Some(PathBuf::from(next_val(args, &mut i, "--repo")?)),
            "--manifest-rev" => manifest_rev = Some(next_val(args, &mut i, "--manifest-rev")?.to_owned()),
            other => return Err(CliErr::usage(format!("enqueue: unknown arg {other:?}"))),
        }
        i += 1;
    }

    let journal = journal.ok_or_else(|| CliErr::usage("enqueue: --journal is required"))?;
    let ticket_id = ticket_id
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| CliErr::usage("enqueue: --ticket-id is required"))?;
    let tip = tip
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| CliErr::usage("enqueue: --tip is required"))?;
    let settings = load_settings(settings_path.as_deref(), queued_at)?;

    if !priority.eq_ignore_ascii_case("normal")
        && !priority.eq_ignore_ascii_case(&settings.p0_priority)
    {
        return Err(CliErr::usage(format!(
            "enqueue: priority must be 'normal' or '{}', got {priority:?}",
            settings.p0_priority
        )));
    }

    let agreement = match (agreement_id, agreement_family, agreement_digest) {
        (None, None, None) => None,
        (Some(id), Some(reviewer_family), digest) => Some(AgreementRef {
            id,
            reviewer_family,
            digest: digest.unwrap_or_default(),
        }),
        _ => {
            return Err(CliErr::usage(
                "enqueue: --agreement-id and --agreement-family must be provided together",
            ));
        }
    };

    let reversible = derive_reversible(
        &touched_paths,
        touches_manifest_pin,
        caller_declared_irreversible,
        &settings,
    );
    let normalized_priority = if priority.eq_ignore_ascii_case(&settings.p0_priority) {
        settings.p0_priority.clone()
    } else {
        "normal".to_owned()
    };

    // Mirrors the Bash door's LAND_BUILDER_GATE_JOB guard (scripts/land:1636): a ticket's builder
    // gate is a fab job id and nothing else. Rejected before any ticket is queued (exit 2).
    if let Some(j) = builder_gate.as_deref() {
        if builder_gate_reuse(Some(j)).is_none() {
            return Err(CliErr::usage(format!(
                "enqueue: --builder-gate-job must be a fab job id (job_ and letters or digits), not {j:?}"
            )));
        }
    }

    let work_row_event = DoorEvent::TicketSubmitted {
        ticket_id: ticket_id.clone(),
        tip: tip.clone(),
        priority: priority.clone(),
        queued_at,
        touched_paths: touched_paths.clone(),
        touches_manifest_pin,
        caller_declared_irreversible,
        agreement: agreement.clone(),
        builder_gate: builder_gate.clone(),
    };
    // The waiter and the driver can run in different clones. Neither clone's binding
    // may mask the other, or the row the lane name cites.
    let mut rows = match lane.as_deref().map(str::trim) {
        Some(l) if !l.is_empty() => {
            crate::land::lanetask::lane_task(repo.as_deref().unwrap_or(Path::new(".")), l).rows()
        }
        _ => Vec::new(),
    };
    if let Some(r) = task_row.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
        if !rows.iter().any(|row| row == r) {
            rows.push(r.to_owned());
        }
    }
    // A refusal is this ticket's (exit 3), never a usage error: the land script answers the ticket refused with these
    // words and drives the rest of its train.
    let refuse = |e: String| CliErr::refused(format!("enqueue: never-ship: {e}"));
    // Read once, and only for a row that reads as a work row: a manifest that cannot be read is UNKNOWN for a work row
    // (refused), and has no subject for any other tip.
    let mut manifest: Option<Option<String>> = None;
    for row in &rows {
        // The row's own intent, read from the task record. A record that cannot be read is UNKNOWN, and UNKNOWN
        // refuses: the error is carried into the refusal rather than swallowed into a clearance.
        let row_intent = super::never_ship::row_intent_result(Some(row)).map_err(refuse)?;
        if row_intent.as_deref() != Some("work") {
            continue;
        }
        if manifest.is_none() {
            // A manifest that exists but cannot be read is UNKNOWN and refuses; one that is absent states no selectors,
            // which `check` refuses on by name.
            let read = match (checkout.as_deref(), manifest_rev.as_deref()) {
                (Some(c), _) => super::never_ship::manifest_in(c),
                (None, Some(rev)) => super::never_ship::manifest_at(repo.as_deref().unwrap_or(Path::new(".")), rev),
                (None, None) => Ok(None),
            };
            manifest = Some(read.map_err(refuse)?);
        }
        let manifest_text = manifest.as_ref().and_then(|m| m.as_deref());
        if let Err(refusals) =
            super::never_ship::check(manifest_text, Some(row), row_intent.as_deref(), &work_row_event)
        {
            return Err(refuse(super::never_ship::words(&refusals)));
        }
    }

    let event = DoorEvent::TicketSubmitted {
        ticket_id: ticket_id.clone(),
        tip: tip.clone(),
        priority: normalized_priority.clone(),
        queued_at,
        touched_paths,
        touches_manifest_pin,
        caller_declared_irreversible,
        agreement: agreement.clone(),
        builder_gate: builder_gate.clone(),
    };
    append_events(&journal, &[event])?;

    let has_valid_agreement = agreement
        .as_ref()
        .is_some_and(|a| !a.id.trim().is_empty() && !a.reviewer_family.trim().is_empty());
    let ticket_status = if reversible || has_valid_agreement {
        "ready"
    } else {
        "awaiting_agreement"
    };

    write_json(
        stdout,
        &json!({
            "status": "enqueued",
            "ticket_id": ticket_id,
            "tip": tip,
            "priority": normalized_priority,
            "reversible": reversible,
            "ticket_status": ticket_status,
            "queued_at": queued_at,
            "builder_gate": builder_gate,
        }),
    )?;
    Ok(0)
}

fn cmd_compose_start(args: &[String], stdout: &mut dyn Write) -> Result<i32, CliErr> {
    let (mut journal, mut compose_id, mut base_commit, mut composed_commit, mut composed_first_parent, mut composed_tree) = (None, None, None, None, None, None);
    let (mut ticket_ids, mut required_selections, mut selection_digests, mut now) = (Vec::new(), Vec::new(), BTreeMap::new(), now_unix_s());
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--journal" => journal = Some(PathBuf::from(next_val(args, &mut i, "--journal")?)),
            "--compose-id" => compose_id = Some(next_val(args, &mut i, "--compose-id")?.to_owned()),
            "--ticket-id" => ticket_ids.push(next_val(args, &mut i, "--ticket-id")?.to_owned()),
            "--base-commit" => base_commit = Some(next_val(args, &mut i, "--base-commit")?.to_owned()),
            "--composed-commit" => composed_commit = Some(next_val(args, &mut i, "--composed-commit")?.to_owned()),
            "--composed-first-parent" => composed_first_parent = Some(next_val(args, &mut i, "--composed-first-parent")?.to_owned()),
            "--composed-tree" => composed_tree = Some(next_val(args, &mut i, "--composed-tree")?.to_owned()),
            "--selection" => {
                let spec = next_val(args, &mut i, "--selection")?;
                let bad = || CliErr::usage(format!("compose-start: --selection must be <id>=<input_digest>:<gate_env_digest>, got {spec:?}"));
                let (sel_id, rest) = spec.split_once('=').ok_or_else(bad)?;
                let (in_dig, env_dig) = rest.split_once(':').ok_or_else(bad)?;
                if !required_selections.iter().any(|s| s == sel_id) { required_selections.push(sel_id.to_owned()); }
                selection_digests.insert(sel_id.to_owned(), (in_dig.to_owned(), env_dig.to_owned()));
            }
            "--now" => now = parse_u64_flag(next_val(args, &mut i, "--now")?, "--now")?,
            "--settings" => { let _ = next_val(args, &mut i, "--settings")?; }
            other => return Err(CliErr::usage(format!("compose-start: unknown arg {other:?}"))),
        }
        i += 1;
    }
    let journal = req_flag(journal, "compose-start", "--journal")?;
    let compose_id = req_flag(compose_id, "compose-start", "--compose-id")?;
    let base_commit = req_flag(base_commit, "compose-start", "--base-commit")?;
    let composed_commit = req_flag(composed_commit, "compose-start", "--composed-commit")?;
    let composed_commit_first_parent = composed_first_parent.unwrap_or_else(|| base_commit.clone());
    let composed_tree = req_flag(composed_tree, "compose-start", "--composed-tree")?;
    append_events(&journal, &[DoorEvent::ComposeStarted {
        compose_id: compose_id.clone(), ticket_ids: ticket_ids.clone(), base_commit, composed_commit,
        composed_commit_first_parent, composed_tree, required_selections: required_selections.clone(), selection_digests, at: now,
    }])?;
    write_json(stdout, &json!({"status": "started", "compose_id": compose_id, "ticket_ids": ticket_ids, "required_selections": required_selections}))?;
    Ok(0)
}

fn cmd_merge_file(
    args: &[String],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<i32, CliErr> {
    let mut path: Option<String> = None;
    let mut base_path: Option<PathBuf> = None;
    let mut ours_path: Option<PathBuf> = None;
    let mut theirs_path: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut policy_path: Option<PathBuf> = None;
    let mut key_field: Option<String> = None;
    let mut admissions = [None, None, None];

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--path" => path = Some(next_val(args, &mut i, "--path")?.to_owned()),
            "--base" => base_path = Some(PathBuf::from(next_val(args, &mut i, "--base")?)),
            "--ours" => ours_path = Some(PathBuf::from(next_val(args, &mut i, "--ours")?)),
            "--theirs" => theirs_path = Some(PathBuf::from(next_val(args, &mut i, "--theirs")?)),
            "--out" => out_path = Some(PathBuf::from(next_val(args, &mut i, "--out")?)),
            "--policy" => policy_path = Some(PathBuf::from(next_val(args, &mut i, "--policy")?)),
            "--key-field" => key_field = Some(next_val(args, &mut i, "--key-field")?.to_owned()),
            flag @ ("--admissions-base" | "--admissions-ours" | "--admissions-theirs") => {
                let index = match flag {
                    "--admissions-base" => 0,
                    "--admissions-ours" => 1,
                    _ => 2,
                };
                let file = PathBuf::from(next_val(args, &mut i, flag)?);
                if file.as_os_str().is_empty() || admissions[index].replace(file).is_some() {
                    return Err(CliErr::usage(format!("merge-file: {flag} needs one explicit side file")));
                }
            }
            other => return Err(CliErr::usage(format!("merge-file: unknown arg {other:?}"))),
        }
        i += 1;
    }

    let path = path.ok_or_else(|| CliErr::usage("merge-file: --path is required"))?;
    let base_path = base_path.ok_or_else(|| CliErr::usage("merge-file: --base is required"))?;
    let ours_path = ours_path.ok_or_else(|| CliErr::usage("merge-file: --ours is required"))?;
    let theirs_path =
        theirs_path.ok_or_else(|| CliErr::usage("merge-file: --theirs is required"))?;

    let base = if base_path.as_os_str().is_empty() {
        String::new()
    } else {
        read_required_utf8(&base_path)?
    };
    let ours = read_required_utf8(&ours_path)?;
    let theirs = read_required_utf8(&theirs_path)?;

    let policy = match policy_path {
        Some(p) => {
            let raw = read_required_utf8(&p)?;
            MergePolicy::from_json(&raw).map_err(CliErr::runtime)?
        }
        None => MergePolicy::default_policy(),
    };

    let rule = policy.rule_for(&path);
    let outcome = match (rule, admissions) {
        (Some(MergeRule::DutyBudgets { admissions_path }), [Some(b), Some(o), Some(t)]) => {
            let (b, o, t) = (read_required_utf8(&b)?, read_required_utf8(&o)?, read_required_utf8(&t)?);
            policy.merge_in_tree(&path, |p| {
                if p == path {
                    Some(Sides { base: &base, ours: &ours, theirs: &theirs })
                } else if p == admissions_path {
                    Some(Sides { base: &b, ours: &o, theirs: &t })
                } else {
                    None
                }
            })
        }
        (None, [None, None, None]) if key_field.is_some() => {
            merge_keyed_jsonl(key_field.as_deref().unwrap_or_default(), &base, &ours, &theirs)
        }
        (_, [None, None, None]) => policy.merge(&path, &base, &ours, &theirs),
        _ => return Err(CliErr::usage("merge-file: --admissions-base, --admissions-ours, and --admissions-theirs must be supplied together for a duty budget rule")),
    };

    match outcome {
        MergeOutcome::Merged(content) => {
            if let Some(out_file) = out_path.as_deref() {
                write_output_file(out_file, &content)?;
                write_json(
                    stdout,
                    &json!({
                        "status": "merged",
                        "path": path,
                        "bytes": content.len(),
                    }),
                )?;
            } else {
                write_json(
                    stdout,
                    &json!({
                        "status": "merged",
                        "path": path,
                        "bytes": content.len(),
                        "content": content,
                    }),
                )?;
            }
            Ok(0)
        }
        MergeOutcome::Pinned(sha) => {
            write_json(
                stdout,
                &json!({
                    "status": "pinned",
                    "path": path,
                    "prior_commit": sha,
                }),
            )?;
            Ok(0)
        }
        MergeOutcome::Refused(reason) => {
            let _ = writeln!(stderr, "land-door merge-file refused ({path}): {reason}");
            write_json(
                stdout,
                &json!({
                    "status": "refused",
                    "path": path,
                    "reason": reason,
                }),
            )?;
            Ok(1)
        }
    }
}

struct SelectionSpec {
    selection_id: String,
    selection_paths: Vec<String>,
    toolchain_paths: Vec<String>,
}

fn parse_mode_octal(octal: &str) -> Result<u32, CliErr> {
    u32::from_str_radix(octal, 8)
        .map_err(|e| CliErr::runtime(format!("invalid octal mode {octal:?}: {e}")))
}

#[allow(clippy::too_many_arguments)]
fn verdict_store_reuse_job(
    repo: &Path,
    fleet_home: &Path,
    fab_home: &Path,
    tree: &str,
    base: &str,
    gate_id: &str,
    req_cone: &str,
    required_parts: &[String],
    max_age_s: u64,
    now: f64,
    ancestor_base: bool,
) -> Option<String> {
    use super::super::pushtests::tree_verdict::{
        canonicalize_cone, cone_covers, get_tree_verdict, log_tree_verdict_read, TreeVerdictQuery,
        TreeVerdictRead, VerdictStatus,
    };

    let canonical_req = canonicalize_cone(req_cone).ok()?;
    let query_cone = |cone: &str| {
        let query = TreeVerdictQuery {
            tree,
            base,
            cone,
            gate_id,
            max_age_s,
            now,
            ancestor_base,
        };
        let res = get_tree_verdict(repo, fleet_home, fab_home, &query);
        log_tree_verdict_read(repo, fleet_home, "plan-delta", &query, &res);
        res
    };

    let entry = match query_cone(&canonical_req) {
        TreeVerdictRead::Found(e) => e,
        TreeVerdictRead::Rejected(_) => return None,
        TreeVerdictRead::Absent if canonical_req != "*" => match query_cone("*") {
            TreeVerdictRead::Found(e) => e,
            TreeVerdictRead::Absent | TreeVerdictRead::Rejected(_) => return None,
        },
        TreeVerdictRead::Absent => return None,
    };

    if entry.verdict != VerdictStatus::Pass {
        return None;
    }
    if entry.job_id.trim().is_empty()
        || entry.expected_parts.is_empty()
        || entry.parts.is_empty()
        || !cone_covers(&entry.cone, &canonical_req)
    {
        return None;
    }
    if !entry.parts.values().all(|p| p.status == VerdictStatus::Pass) {
        return None;
    }
    if !entry
        .expected_parts
        .iter()
        .all(|name| entry.parts.get(name).is_some_and(|p| p.status == VerdictStatus::Pass))
    {
        return None;
    }
    if !required_parts
        .iter()
        .all(|name| entry.parts.get(name).is_some_and(|p| p.status == VerdictStatus::Pass))
    {
        return None;
    }
    Some(entry.job_id)
}

fn cmd_plan_delta(
    args: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
) -> Result<i32, CliErr> {
    let mut journal: Option<PathBuf> = None;
    let mut input_json: Option<String> = None;
    let mut repo: Option<PathBuf> = None;
    let mut tree: Option<String> = None;
    let mut base: Option<String> = None;
    let mut gate_id: Option<String> = None;
    let mut cone = "*".to_owned();
    let mut required_parts: Vec<String> = Vec::new();
    let mut fleet_home: Option<PathBuf> = None;
    let mut fab_home: Option<PathBuf> = None;
    let mut max_age_s = super::super::pushtests::tree_verdict::DEFAULT_MAX_AGE_S;
    let mut now = now_unix_s();
    let mut ancestor_base = false;
    let mut gate_env_digest: Option<String> = None;
    let mut manifest_commit_pin: Option<String> = None;
    let mut raw_selections: Vec<(String, Vec<String>)> = Vec::new();
    let mut toolchain_paths: Vec<String> = Vec::new();
    let mut changed_paths: Vec<String> = Vec::new();
    let mut modeled_paths: BTreeSet<String> = BTreeSet::new();
    let mut settings_path: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--journal" => journal = Some(PathBuf::from(next_val(args, &mut i, "--journal")?)),
            "--input-json" => input_json = Some(next_val(args, &mut i, "--input-json")?.to_owned()),
            "--repo" => repo = Some(PathBuf::from(next_val(args, &mut i, "--repo")?)),
            "--tree" => tree = Some(next_val(args, &mut i, "--tree")?.to_owned()),
            "--base" => base = Some(next_val(args, &mut i, "--base")?.to_owned()),
            "--gate-id" => gate_id = Some(next_val(args, &mut i, "--gate-id")?.to_owned()),
            "--cone" => cone = next_val(args, &mut i, "--cone")?.to_owned(),
            "--expected-part" => {
                required_parts.push(next_val(args, &mut i, "--expected-part")?.to_owned())
            }
            "--expected-parts" => {
                for piece in next_val(args, &mut i, "--expected-parts")?.split(',') {
                    let trimmed = piece.trim();
                    if !trimmed.is_empty() {
                        required_parts.push(trimmed.to_owned());
                    }
                }
            }
            "--fleet-home" => {
                fleet_home = Some(PathBuf::from(next_val(args, &mut i, "--fleet-home")?))
            }
            "--fab-home" => fab_home = Some(PathBuf::from(next_val(args, &mut i, "--fab-home")?)),
            "--max-age-s" => {
                max_age_s = parse_u64_flag(next_val(args, &mut i, "--max-age-s")?, "--max-age-s")?
            }
            "--now" => now = parse_u64_flag(next_val(args, &mut i, "--now")?, "--now")?,
            "--ancestor-base" => ancestor_base = true,
            "--gate-env-digest" => {
                gate_env_digest = Some(next_val(args, &mut i, "--gate-env-digest")?.to_owned())
            }
            "--manifest-commit-pin" | "--prior-commit-pin" => {
                let flag = args[i].as_str();
                manifest_commit_pin = Some(next_val(args, &mut i, flag)?.to_owned())
            }
            "--selection" => {
                let spec = next_val(args, &mut i, "--selection")?;
                let (sel_id, paths_csv) = spec.split_once(':').ok_or_else(|| {
                    CliErr::usage(format!(
                        "plan-delta: --selection must be <id>:<path1,path2>, got {spec:?}"
                    ))
                })?;
                let paths: Vec<String> = paths_csv
                    .split(',')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(str::to_owned)
                    .collect();
                raw_selections.push((sel_id.to_owned(), paths));
            }
            "--toolchain-path" => {
                toolchain_paths.push(next_val(args, &mut i, "--toolchain-path")?.to_owned())
            }
            "--changed-path" => {
                changed_paths.push(next_val(args, &mut i, "--changed-path")?.to_owned())
            }
            "--modeled-path" => {
                modeled_paths.insert(next_val(args, &mut i, "--modeled-path")?.to_owned());
            }
            "--settings" => {
                settings_path = Some(PathBuf::from(next_val(args, &mut i, "--settings")?))
            }
            other => return Err(CliErr::usage(format!("plan-delta: unknown arg {other:?}"))),
        }
        i += 1;
    }

    let journal = journal.ok_or_else(|| CliErr::usage("plan-delta: --journal is required"))?;
    let mut specs: Vec<SelectionSpec> = Vec::new();

    if let Some(src) = input_json {
        let raw = if src == "-" {
            let mut buf = String::new();
            stdin
                .read_to_string(&mut buf)
                .map_err(|e| CliErr::runtime(format!("plan-delta stdin read failed: {e}")))?;
            buf
        } else {
            read_required_utf8(Path::new(&src))?
        };
        let doc: Value = serde_json::from_str(&raw)
            .map_err(|e| CliErr::usage(format!("plan-delta: invalid input JSON: {e}")))?;
        if let Some(r) = doc.get("repo").and_then(Value::as_str) {
            repo = Some(PathBuf::from(r));
        }
        if let Some(t) = doc.get("tree").and_then(Value::as_str) {
            tree = Some(t.to_owned());
        }
        if let Some(b) = doc.get("base").and_then(Value::as_str) {
            base = Some(b.to_owned());
        }
        if let Some(gid) = doc.get("gate_id").and_then(Value::as_str) {
            gate_id = Some(gid.to_owned());
        }
        if let Some(c) = doc.get("cone").and_then(Value::as_str) {
            cone = c.to_owned();
        }
        if let Some(arr) = doc.get("expected_parts").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    required_parts.push(s.to_owned());
                }
            }
        }
        if let Some(fh) = doc.get("fleet_home").and_then(Value::as_str) {
            fleet_home = Some(PathBuf::from(fh));
        }
        if let Some(fb) = doc.get("fab_home").and_then(Value::as_str) {
            fab_home = Some(PathBuf::from(fb));
        }
        if let Some(ma) = doc.get("max_age_s").and_then(Value::as_u64) {
            max_age_s = ma;
        }
        if let Some(n) = doc.get("now").and_then(Value::as_u64) {
            now = n;
        }
        if let Some(ab) = doc.get("ancestor_base").and_then(Value::as_bool) {
            ancestor_base = ab;
        }
        if let Some(g) = doc.get("gate_env_digest").and_then(Value::as_str) {
            gate_env_digest = Some(g.to_owned());
        }
        if let Some(p) = doc
            .get("manifest_commit_pin")
            .or_else(|| doc.get("prior_commit_pin"))
            .and_then(Value::as_str)
        {
            manifest_commit_pin = Some(p.to_owned());
        }
        if let Some(arr) = doc.get("changed_paths").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    changed_paths.push(s.to_owned());
                }
            }
        }
        if let Some(arr) = doc.get("modeled_paths").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    modeled_paths.insert(s.to_owned());
                }
            }
        }
        if let Some(arr) = doc.get("selections").and_then(Value::as_array) {
            for item in arr {
                let sel_id = item
                    .get("selection_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| CliErr::usage("plan-delta: selection missing selection_id"))?
                    .to_owned();
                let sp: Vec<String> = item
                    .get("selection_paths")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let tp: Vec<String> = item
                    .get("toolchain_paths")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_else(|| toolchain_paths.clone());
                specs.push(SelectionSpec {
                    selection_id: sel_id,
                    selection_paths: sp,
                    toolchain_paths: tp,
                });
            }
        }
    }

    for (sel_id, sp) in raw_selections {
        specs.push(SelectionSpec {
            selection_id: sel_id,
            selection_paths: sp,
            toolchain_paths: toolchain_paths.clone(),
        });
    }

    let repo = repo.ok_or_else(|| CliErr::usage("plan-delta: --repo is required"))?;
    let tree = tree.ok_or_else(|| CliErr::usage("plan-delta: --tree is required"))?;
    let gate_env_digest = gate_env_digest
        .ok_or_else(|| CliErr::usage("plan-delta: --gate-env-digest is required"))?;
    let manifest_commit_pin = manifest_commit_pin
        .ok_or_else(|| CliErr::usage("plan-delta: --manifest-commit-pin is required"))?;
    if specs.is_empty() {
        return Err(CliErr::usage(
            "plan-delta: at least one --selection is required",
        ));
    }

    let settings = load_settings(settings_path.as_deref(), now)?;
    let (state, _) = load_journal(&journal, settings)?;

    let mut closures = Vec::with_capacity(specs.len());
    let mut driver_digests: BTreeMap<String, String> = BTreeMap::new();

    for spec in &specs {
        let sel_refs: Vec<&str> = spec.selection_paths.iter().map(String::as_str).collect();
        let tc_refs: Vec<&str> = spec.toolchain_paths.iter().map(String::as_str).collect();
        let driver_digest = compute_selection_digest(
            &repo,
            &tree,
            &sel_refs,
            &tc_refs,
            &gate_env_digest,
            &manifest_commit_pin,
        )
        .map_err(CliErr::runtime)?;
        driver_digests.insert(spec.selection_id.clone(), driver_digest);

        let sel_entries = inspect_tree_entries(&repo, &tree, &sel_refs)
            .map_err(CliErr::runtime)?
            .into_iter()
            .map(|e| {
                Ok(PlanTreeEntry {
                    path: e.path,
                    mode: parse_mode_octal(&e.mode_octal)?,
                    blob_oid: e.blob_oid,
                })
            })
            .collect::<Result<Vec<_>, CliErr>>()?;

        let tc_entries = inspect_tree_entries(&repo, &tree, &tc_refs)
            .map_err(CliErr::runtime)?
            .into_iter()
            .map(|e| {
                Ok(PlanTreeEntry {
                    path: e.path,
                    mode: parse_mode_octal(&e.mode_octal)?,
                    blob_oid: e.blob_oid,
                })
            })
            .collect::<Result<Vec<_>, CliErr>>()?;

        closures.push(SelectionClosure {
            selection_id: spec.selection_id.clone(),
            entries: sel_entries,
            toolchain_inputs: tc_entries,
            gate_env_digest: gate_env_digest.clone(),
            pinned_manifest_commit: Some(manifest_commit_pin.clone()),
        });
    }

    let delta = plan_delta(&closures, &changed_paths, &modeled_paths, &state.kept_verdicts)
        .map_err(|e| CliErr::runtime(format!("plan_delta: {e}")))?;

    let vs_job = if delta.widened_by_unmodelled.is_empty() {
        match (base.as_deref(), gate_id.as_deref()) {
            (Some(b), Some(gid)) => {
                let resolved_fleet = fleet_home
                    .unwrap_or_else(|| super::super::pushtests::env_home("FLEET_HOME", ".fleet"));
                let resolved_fab = fab_home
                    .or_else(|| {
                        settings_path
                            .as_deref()
                            .and_then(Path::parent)
                            .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("_global"))
                            .and_then(Path::parent)
                            .map(Path::to_path_buf)
                    })
                    .or_else(fleetd_infra::fabhome::fab_home)
                    .unwrap_or_else(|| super::super::pushtests::env_home("FAB_HOME", ".fab"));
                verdict_store_reuse_job(
                    &repo,
                    &resolved_fleet,
                    &resolved_fab,
                    &tree,
                    b,
                    gid,
                    &cone,
                    &required_parts,
                    max_age_s,
                    now as f64,
                    ancestor_base,
                )
            }
            _ => None,
        }
    } else {
        None
    };

    let mut reused = Vec::new();
    let mut needed = Vec::new();
    for sel in delta.selections {
        let drv = driver_digests
            .get(&sel.selection_id)
            .cloned()
            .unwrap_or_default();
        match sel.status {
            PlannedSelectionStatus::Reused { original_job_id } => {
                reused.push(json!({
                    "selection_id": sel.selection_id,
                    "input_digest": sel.input_digest,
                    "driver_digest": drv,
                    "gate_env_digest": sel.gate_env_digest,
                    "original_job_id": original_job_id,
                }));
            }
            PlannedSelectionStatus::Needed => {
                if let Some(ref original_job_id) = vs_job {
                    reused.push(json!({
                        "selection_id": sel.selection_id,
                        "input_digest": sel.input_digest,
                        "driver_digest": drv,
                        "gate_env_digest": sel.gate_env_digest,
                        "original_job_id": original_job_id,
                    }));
                } else {
                    needed.push(json!({
                        "selection_id": sel.selection_id,
                        "input_digest": sel.input_digest,
                        "driver_digest": drv,
                        "gate_env_digest": sel.gate_env_digest,
                    }));
                }
            }
        }
    }

    write_json(
        stdout,
        &json!({
            "widened_by_unmodelled": delta.widened_by_unmodelled,
            "reused": reused,
            "needed": needed,
        }),
    )?;
    Ok(0)
}

fn cmd_record_verdict(args: &[String], stdout: &mut dyn Write) -> Result<i32, CliErr> {
    let mut journal: Option<PathBuf> = None;
    let mut compose_id: Option<String> = None;
    let mut selection_id: Option<String> = None;
    let mut status: Option<String> = None;
    let mut job_id = String::new();
    let mut detail = String::new();
    let mut reason = String::new();
    let mut input_digest: Option<String> = None;
    let mut gate_env_digest: Option<String> = None;
    let mut ticket_ids: Vec<String> = Vec::new();
    let mut base_commit = String::new();
    let mut composed_commit = String::new();
    let mut composed_tree = String::new();
    let mut evidence_log: Option<PathBuf> = None;
    let mut settings_path: Option<PathBuf> = None;
    let mut now = now_unix_s();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--journal" => journal = Some(PathBuf::from(next_val(args, &mut i, "--journal")?)),
            "--compose-id" => compose_id = Some(next_val(args, &mut i, "--compose-id")?.to_owned()),
            "--selection-id" => {
                selection_id = Some(next_val(args, &mut i, "--selection-id")?.to_owned())
            }
            "--status" => status = Some(next_val(args, &mut i, "--status")?.to_owned()),
            "--job-id" => job_id = next_val(args, &mut i, "--job-id")?.to_owned(),
            "--detail" => detail = next_val(args, &mut i, "--detail")?.to_owned(),
            "--reason" => reason = next_val(args, &mut i, "--reason")?.to_owned(),
            "--input-digest" => {
                input_digest = Some(next_val(args, &mut i, "--input-digest")?.to_owned())
            }
            "--gate-env-digest" => {
                gate_env_digest = Some(next_val(args, &mut i, "--gate-env-digest")?.to_owned())
            }
            "--ticket-id" => ticket_ids.push(next_val(args, &mut i, "--ticket-id")?.to_owned()),
            "--base-commit" => base_commit = next_val(args, &mut i, "--base-commit")?.to_owned(),
            "--composed-commit" => {
                composed_commit = next_val(args, &mut i, "--composed-commit")?.to_owned()
            }
            "--composed-tree" => {
                composed_tree = next_val(args, &mut i, "--composed-tree")?.to_owned()
            }
            "--evidence-log" => {
                evidence_log = Some(PathBuf::from(next_val(args, &mut i, "--evidence-log")?))
            }
            "--settings" => {
                settings_path = Some(PathBuf::from(next_val(args, &mut i, "--settings")?))
            }
            "--now" => now = parse_u64_flag(next_val(args, &mut i, "--now")?, "--now")?,
            other => {
                return Err(CliErr::usage(format!(
                    "record-verdict: unknown arg {other:?}"
                )));
            }
        }
        i += 1;
    }

    let journal = journal.ok_or_else(|| CliErr::usage("record-verdict: --journal is required"))?;
    let compose_id =
        compose_id.ok_or_else(|| CliErr::usage("record-verdict: --compose-id is required"))?;
    let selection_id =
        selection_id.ok_or_else(|| CliErr::usage("record-verdict: --selection-id is required"))?;
    let status = status.ok_or_else(|| CliErr::usage("record-verdict: --status is required"))?;

    let settings = load_settings(settings_path.as_deref(), now)?;
    let (mut state, _) = load_journal(&journal, settings)?;

    let mut events_to_append: Vec<DoorEvent> = Vec::new();
    if !state.composes.contains_key(&compose_id) {
        let (Some(in_d), Some(env_d)) = (input_digest, gate_env_digest) else {
            return Err(CliErr::usage(format!(
                "record-verdict: compose {compose_id:?} not in journal and --input-digest/--gate-env-digest not provided"
            )));
        };
        let mut digests = BTreeMap::new();
        digests.insert(selection_id.clone(), (in_d, env_d));
        let start_ev = DoorEvent::ComposeStarted {
            compose_id: compose_id.clone(),
            ticket_ids,
            base_commit: base_commit.clone(),
            composed_commit,
            composed_commit_first_parent: base_commit,
            composed_tree,
            required_selections: vec![selection_id.clone()],
            selection_digests: digests,
            at: now,
        };
        state.apply(&start_ev);
        events_to_append.push(start_ev);
    }

    let mut refused_unanswered = false;
    let (outcome, recorded_label) = match status.as_str() {
        "green" => {
            if job_id.trim().is_empty() {
                return Err(CliErr::usage(
                    "record-verdict: --status green requires non-empty --job-id",
                ));
            }
            let log_text = match evidence_log.as_deref() {
                Some(p) => read_required_utf8(p)?,
                None => String::new(),
            };
            if contains_unanswered_marker(&detail)
                || contains_unanswered_marker(&reason)
                || contains_unanswered_marker(&job_id)
                || contains_unanswered_marker(&log_text)
            {
                refused_unanswered = true;
                let why = if !detail.is_empty() {
                    detail.clone()
                } else if !reason.is_empty() {
                    reason.clone()
                } else {
                    "unanswered marker in evidence log".to_owned()
                };
                (SelectionOutcome::Unanswered { reason: why }, "unanswered")
            } else {
                (SelectionOutcome::Green { job_id }, "green")
            }
        }
        "red" => (
            SelectionOutcome::Red {
                job_id,
                detail: if detail.is_empty() {
                    "red".to_owned()
                } else {
                    detail
                },
            },
            "red",
        ),
        "unanswered" => (
            SelectionOutcome::Unanswered {
                reason: if !reason.is_empty() {
                    reason
                } else if !detail.is_empty() {
                    detail
                } else {
                    "unanswered".to_owned()
                },
            },
            "unanswered",
        ),
        "reused" => {
            if job_id.trim().is_empty() {
                return Err(CliErr::usage(
                    "record-verdict: --status reused requires non-empty --job-id",
                ));
            }
            (
                SelectionOutcome::Reused {
                    original_job_id: job_id,
                },
                "reused",
            )
        }
        other => {
            return Err(CliErr::usage(format!(
                "record-verdict: --status must be green|red|unanswered|reused, got {other:?}"
            )));
        }
    };

    let finish_ev = DoorEvent::SelectionFinished {
        compose_id: compose_id.clone(),
        selection_id: selection_id.clone(),
        outcome,
        at: now,
    };
    state.apply(&finish_ev);
    events_to_append.push(finish_ev);
    append_events(&journal, &events_to_append)?;

    let compose_verified = state
        .composes
        .get(&compose_id)
        .is_some_and(|c| c.status == ComposeStatus::Verified);

    write_json(
        stdout,
        &json!({
            "status": if refused_unanswered { "refused_unanswered" } else { "recorded" },
            "recorded": recorded_label,
            "compose_id": compose_id,
            "selection_id": selection_id,
            "kept_verdicts_count": state.kept_verdicts.len(),
            "compose_verified": compose_verified,
        }),
    )?;
    Ok(if refused_unanswered { 1 } else { 0 })
}

fn andon<'a>(tips: impl IntoIterator<Item = &'a str>) -> Result<(), (String, Vec<&'a str>)> {
    let home = super::super::pushtests::env_home("FLEET_HOME", ".fleet");
    super::super::custody::andon_check(&home, tips)
}

// The queue driver filters paused tickets before composing, including when the CAS engine is off.
fn cmd_andon_check(args: &[String], out: &mut dyn Write) -> Result<i32, CliErr> {
    if args.is_empty() { return Err(CliErr::usage("andon-check requires at least one original tip")); }
    match andon(args.iter().map(String::as_str)) {
        Ok(()) => write_json(out, &json!({"status":"clear"}))?,
        Err((reason, paused)) => {
            write_json(out, &json!({"status":"halted", "reason":reason, "paused":paused}))?;
            return Ok(1);
        }
    }
    Ok(0)
}

fn cmd_publish_cas(args: &[String], stdout: &mut dyn Write) -> Result<i32, CliErr> {
    let mut journal: Option<PathBuf> = None;
    let mut compose_id: Option<String> = None;
    let mut dest_repo: Option<PathBuf> = None;
    let mut door_url: Option<PathBuf> = None;
    let mut work_repo: Option<PathBuf> = None;
    let mut expected_base: Option<String> = None;
    let mut composed_commit: Option<String> = None;
    let mut expected_tree: Option<String> = None;
    let mut target_ref = "refs/heads/main".to_owned();
    let mut allow_chain = false;
    let mut ticket_ids: Vec<String> = Vec::new();
    let mut explicit_lock_ms: Option<u64> = None;
    let mut parked_by: Option<String> = None;
    let mut settings_path: Option<PathBuf> = None;
    let mut now = now_unix_s();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--journal" => journal = Some(PathBuf::from(next_val(args, &mut i, "--journal")?)),
            "--compose-id" => compose_id = Some(next_val(args, &mut i, "--compose-id")?.to_owned()),
            "--dest-repo" => dest_repo = Some(PathBuf::from(next_val(args, &mut i, "--dest-repo")?)),
            "--door-url" => door_url = Some(PathBuf::from(next_val(args, &mut i, "--door-url")?)),
            "--work-repo" => work_repo = Some(PathBuf::from(next_val(args, &mut i, "--work-repo")?)),
            "--expected-base" => {
                expected_base = Some(next_val(args, &mut i, "--expected-base")?.to_owned())
            }
            "--composed-commit" => {
                composed_commit = Some(next_val(args, &mut i, "--composed-commit")?.to_owned())
            }
            "--expected-tree" => {
                expected_tree = Some(next_val(args, &mut i, "--expected-tree")?.to_owned())
            }
            "--target-ref" => target_ref = next_val(args, &mut i, "--target-ref")?.to_owned(),
            "--allow-first-parent-chain" => allow_chain = true,
            "--ticket-id" => ticket_ids.push(next_val(args, &mut i, "--ticket-id")?.to_owned()),
            "--lock-ms" => {
                explicit_lock_ms = Some(parse_u64_flag(
                    next_val(args, &mut i, "--lock-ms")?,
                    "--lock-ms",
                )?)
            }
            "--parked-by" => {
                let v = next_val(args, &mut i, "--parked-by")?;
                if !v.is_empty() && v != "none" {
                    parked_by = Some(v.to_owned());
                }
            }
            "--settings" => {
                settings_path = Some(PathBuf::from(next_val(args, &mut i, "--settings")?))
            }
            "--now" => now = parse_u64_flag(next_val(args, &mut i, "--now")?, "--now")?,
            other => return Err(CliErr::usage(format!("publish-cas: unknown arg {other:?}"))),
        }
        i += 1;
    }

    let journal = journal.ok_or_else(|| CliErr::usage("publish-cas: --journal is required"))?;
    let compose_id =
        compose_id.ok_or_else(|| CliErr::usage("publish-cas: --compose-id is required"))?;
    let dest_repo =
        dest_repo.ok_or_else(|| CliErr::usage("publish-cas: --dest-repo is required"))?;
    let work_repo =
        work_repo.ok_or_else(|| CliErr::usage("publish-cas: --work-repo is required"))?;
    let expected_base =
        expected_base.ok_or_else(|| CliErr::usage("publish-cas: --expected-base is required"))?;
    let composed_commit = composed_commit
        .ok_or_else(|| CliErr::usage("publish-cas: --composed-commit is required"))?;
    let expected_tree =
        expected_tree.ok_or_else(|| CliErr::usage("publish-cas: --expected-tree is required"))?;

    let settings = load_settings(settings_path.as_deref(), now)?;
    let (state, _) = load_journal(&journal, settings)?;

    if let Some(reason) = &state.settings.halted_reason {
        write_json(
            stdout,
            &json!({
                "status": "halted",
                "compose_id": compose_id,
                "reason": reason,
            }),
        )?;
        return Ok(1);
    }

    if ticket_ids.is_empty() {
        if let Some(c) = state.composes.get(&compose_id) {
            ticket_ids = c.ticket_ids.clone();
        }
    }

    let intent = PublishIntent {
        compose_id: compose_id.clone(),
        ticket_ids: ticket_ids.clone(),
        expected_base: expected_base.clone(),
        composed_commit: composed_commit.clone(),
        composed_tree: expected_tree.clone(),
        written_at: now,
    };

    let first_parent_for_validation = if allow_chain {
        expected_base.as_str()
    } else {
        state
            .composes
            .get(&compose_id)
            .map(|c| c.composed_commit_first_parent.as_str())
            .unwrap_or(expected_base.as_str())
    };
    if let Err(err) = state.validate_publish(&intent, first_parent_for_validation) {
        write_json(
            stdout,
            &json!({
                "status": "validation_refused",
                "compose_id": compose_id,
                "reason": err.to_string(),
            }),
        )?;
        return Ok(1);
    }

    // An incident can open after the gate. Check the same union validate_publish just bound,
    // so a partial --ticket-id list cannot leave a feature riding with a named fix.
    let members = state.composes[&compose_id].ticket_ids.iter().chain(&intent.ticket_ids);
    if let Err((reason, _)) = andon(members.map(|id| state.tickets[id].tip.as_str())) {
        write_json(stdout, &json!({"status":"halted", "compose_id":compose_id, "reason":reason}))?;
        return Ok(1);
    }

    // Write PublishIntentWritten durably BEFORE touching the destination ref!
    append_events(
        &journal,
        &[DoorEvent::PublishIntentWritten {
            intent: intent.clone(),
        }],
    )?;

    let start = Instant::now();
    let outcome = if let Some(door) = door_url.as_deref() {
        publish_via_door_url(
            &dest_repo,
            door,
            &work_repo,
            &expected_base,
            &composed_commit,
            &expected_tree,
            &target_ref,
            allow_chain,
        )
    } else {
        let res = if allow_chain {
            publish_fast_forward_cas_chain(
                &dest_repo,
                &work_repo,
                &expected_base,
                &composed_commit,
                &expected_tree,
                &target_ref,
            )
        } else {
            publish_fast_forward_cas(
                &dest_repo,
                &work_repo,
                &expected_base,
                &composed_commit,
                &expected_tree,
                &target_ref,
            )
        };
        match res {
            PublishResult::Published { commit, tree, base } => {
                DoorPublishResult::Published { commit, tree, base }
            }
            PublishResult::CasMoved {
                expected_base,
                observed_base,
            } => DoorPublishResult::CasMoved {
                expected_base,
                observed_base,
            },
            PublishResult::DescendantMismatch => DoorPublishResult::DescendantMismatch,
            PublishResult::TreeMismatch => DoorPublishResult::TreeMismatch,
            PublishResult::Unconfirmed { accepted, reason } => DoorPublishResult::Unconfirmed { accepted, reason },
            PublishResult::Error(msg) => DoorPublishResult::Error(msg),
        }
    };
    let lock_ms = explicit_lock_ms.unwrap_or_else(|| start.elapsed().as_millis() as u64);

    match outcome {
        DoorPublishResult::Published { commit, tree, base } => {
            let mut post_events = Vec::with_capacity(1 + ticket_ids.len() * 2);
            post_events.push(DoorEvent::PublishAttempted {
                compose_id: compose_id.clone(),
                result: PublishOutcome::Published {
                    new_main: commit.clone(),
                },
                at: now,
            });
            let mut max_wait_s = 0u64;
            for tid in &ticket_ids {
                let wait_s = state
                    .tickets
                    .get(tid)
                    .map(|t| now.saturating_sub(t.queued_at))
                    .unwrap_or(0);
                max_wait_s = max_wait_s.max(wait_s);
                let pby = parked_by
                    .clone()
                    .or_else(|| state.tickets.get(tid).and_then(|t| t.parked_by.clone()));
                post_events.push(DoorEvent::LandMeasured {
                    ticket_id: tid.clone(),
                    compose_id: compose_id.clone(),
                    door_wait_s: wait_s,
                    published_at: now,
                    parked_by: pby,
                });
                if state.tickets.get(tid).is_some_and(|t| t.reversible) {
                    post_events.push(DoorEvent::ReviewOwed {
                        ticket_id: tid.clone(),
                        compose_id: compose_id.clone(),
                        commit: commit.clone(),
                        owed_at: now,
                    });
                }
            }
            append_events(&journal, &post_events)?;
            let notary_receipt = write_publish_notary_receipt(
                &work_repo,
                settings_path.as_deref(),
                &base,
                &commit,
                &tree,
                &target_ref,
                state.composes.get(&compose_id),
                now as f64,
            );
            // A landed main does not wait for the follower's next timer tick: kick the
            // release-follow unit now; the timer stays the net if the kick cannot run.
            let follow_kick = match kick_release_follow() {
                Ok(()) => "started".to_owned(),
                Err(e) => format!("failed: {e}"),
            };
            write_json(
                stdout,
                &json!({
                    "status": "published",
                    "compose_id": compose_id,
                    "commit": commit,
                    "tree": tree,
                    "base": base,
                    "lock_ms": lock_ms,
                    "door_wait_s": max_wait_s,
                    "parked_by": parked_by.as_deref().unwrap_or("none"),
                    "follow_kick": follow_kick,
                    "notary_receipt": notary_receipt,
                }),
            )?;
            Ok(0)
        }
        DoorPublishResult::CasMoved {
            expected_base,
            observed_base,
        } => {
            append_events(
                &journal,
                &[DoorEvent::PublishAttempted {
                    compose_id: compose_id.clone(),
                    result: PublishOutcome::CasMoved {
                        observed_base: observed_base.clone(),
                    },
                    at: now,
                }],
            )?;
            write_json(
                stdout,
                &json!({
                    "status": "cas_moved",
                    "compose_id": compose_id,
                    "expected_base": expected_base,
                    "observed_base": observed_base,
                }),
            )?;
            Ok(4)
        }
        DoorPublishResult::DoorMismatch { observed_base } => {
            append_events(
                &journal,
                &[DoorEvent::PublishAttempted {
                    compose_id: compose_id.clone(),
                    result: PublishOutcome::Failed {
                        reason: format!("door_mismatch: main is {observed_base}"),
                    },
                    at: now,
                }],
            )?;
            write_json(
                stdout,
                &json!({
                    "status": "door_mismatch",
                    "compose_id": compose_id,
                    "observed_base": observed_base,
                }),
            )?;
            Ok(5)
        }
        DoorPublishResult::DescendantMismatch => {
            append_events(
                &journal,
                &[DoorEvent::PublishAttempted {
                    compose_id: compose_id.clone(),
                    result: PublishOutcome::Failed {
                        reason: "descendant_mismatch".to_owned(),
                    },
                    at: now,
                }],
            )?;
            write_json(
                stdout,
                &json!({
                    "status": "descendant_mismatch",
                    "compose_id": compose_id,
                }),
            )?;
            Ok(1)
        }
        DoorPublishResult::TreeMismatch => {
            append_events(
                &journal,
                &[DoorEvent::PublishAttempted {
                    compose_id: compose_id.clone(),
                    result: PublishOutcome::Failed {
                        reason: "tree_mismatch".to_owned(),
                    },
                    at: now,
                }],
            )?;
            write_json(
                stdout,
                &json!({
                    "status": "tree_mismatch",
                    "compose_id": compose_id,
                }),
            )?;
            Ok(1)
        }
        DoorPublishResult::Unconfirmed { accepted, reason } => {
            // Every PublishAttempted clears the pending intent, even Failed. Leave
            // PublishIntentWritten last so reconcile owns the next canonical read
            // and only proven publication creates measurements and review debt.
            write_json(
                stdout,
                &json!({
                    "status": "unconfirmed",
                    "accepted": accepted,
                    "lock_ms": lock_ms,
                    "compose_id": compose_id,
                    "reason": reason,
                }),
            )?;
            Ok(1)
        }
        DoorPublishResult::Error(reason) => {
            append_events(
                &journal,
                &[DoorEvent::PublishAttempted {
                    compose_id: compose_id.clone(),
                    result: PublishOutcome::Failed {
                        reason: reason.clone(),
                    },
                    at: now,
                }],
            )?;
            write_json(
                stdout,
                &json!({
                    "status": "error",
                    "compose_id": compose_id,
                    "reason": reason,
                }),
            )?;
            Ok(1)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn write_publish_notary_receipt(
    work_repo: &Path,
    settings_path: Option<&Path>,
    base: &str,
    commit: &str,
    tree: &str,
    target_ref: &str,
    compose: Option<&super::state::Compose>,
    at: f64,
) -> String {
    let fleet_home = super::super::pushtests::env_home("FLEET_HOME", ".fleet");
    // Fail-open only on non-repo test fixtures without a git common dir.
    if super::super::pushtests::retry::verdict_store(work_repo, &fleet_home).is_none() {
        return "skipped: no git common dir".to_owned();
    }
    let fab_home = settings_path
        .and_then(Path::parent)
        .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("_global"))
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .or_else(fleetd_infra::fabhome::fab_home);
    let Some(fab_home) = fab_home else {
        let msg = "cannot resolve fab home for push-verdict.key";
        eprintln!("land-door: notary receipt write failed for {commit}: {msg}");
        return format!("failed: {msg}");
    };
    let (mut modules, mut ran) = match compose {
        Some(c) => {
            let modules = c.required_selections.clone();
            let ran = c
                .outcomes
                .iter()
                .filter(|&(_, out)| matches!(out, SelectionOutcome::Green { .. } | SelectionOutcome::Reused { .. })).map(|(sel, _)| sel.clone())
                .collect();
            (modules, ran)
        }
        None => (Vec::new(), Vec::new()),
    };
    let tree_pass = super::super::pushtests::tree_verdict::latest_verified_pass_for_tree(
        work_repo,
        &fleet_home,
        &fab_home,
        tree,
        base,
    );
    let enriched_parts = tree_pass.as_ref().map(|entry| {
        if modules.is_empty() || (modules.len() == 1 && modules[0] == "train-gate") {
            modules = entry.parts.keys().cloned().collect();
            ran = entry
                .parts
                .iter()
                .filter(|(_, p)| p.status == super::super::pushtests::tree_verdict::VerdictStatus::Pass)
                .map(|(k, _)| k.clone())
                .collect();
        }
        &entry.parts
    });
    let receipt = LandReceipt {
        base,
        head: commit,
        expected_tree: Some(tree),
        trunk_ref: target_ref,
        destination: "origin",
        entry: "land-door",
        policy: "land-door",
        verdict: "PASS",
        modules,
        ran,
        at,
    };
    match write_land_receipt_with_parts(work_repo, &fleet_home, &fab_home, &receipt, enriched_parts) {
        Ok(_) => "written".to_owned(),
        Err(why) => {
            eprintln!("land-door: notary receipt write failed for {commit}: {why}");
            format!("failed: {why}")
        }
    }
}

fn cmd_record_ejection(args: &[String], stdout: &mut dyn Write) -> Result<i32, CliErr> {
    let (mut journal, mut ticket_id, mut compose_id, mut selection_id, mut reason, mut settings_path) = (None, None, None, None, None, None);
    let mut now = now_unix_s();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--journal" => journal = Some(PathBuf::from(next_val(args, &mut i, "--journal")?)),
            "--ticket-id" => ticket_id = Some(next_val(args, &mut i, "--ticket-id")?.to_owned()),
            "--compose-id" => compose_id = Some(next_val(args, &mut i, "--compose-id")?.to_owned()),
            "--selection-id" => selection_id = Some(next_val(args, &mut i, "--selection-id")?.to_owned()),
            "--reason" => reason = Some(next_val(args, &mut i, "--reason")?.to_owned()),
            "--settings" => settings_path = Some(PathBuf::from(next_val(args, &mut i, "--settings")?)),
            "--now" => now = parse_u64_flag(next_val(args, &mut i, "--now")?, "--now")?,
            other => return Err(CliErr::usage(format!("record-ejection: unknown arg {other:?}"))),
        }
        i += 1;
    }
    let journal = req_flag(journal, "record-ejection", "--journal")?;
    let ticket_id = req_flag(ticket_id, "record-ejection", "--ticket-id")?;
    let compose_id = req_flag(compose_id, "record-ejection", "--compose-id")?;
    let selection_id = req_flag(selection_id, "record-ejection", "--selection-id")?;
    let reason = reason.unwrap_or_else(|| "ejected".to_owned());
    append_events(&journal, &[DoorEvent::TicketEjected {
        ticket_id: ticket_id.clone(), compose_id: compose_id.clone(), selection_id: selection_id.clone(), reason: reason.clone(), at: now,
    }])?;
    let (state, _) = load_journal(&journal, load_settings(settings_path.as_deref(), now)?)?;
    write_json(stdout, &json!({"status": "ejected", "ticket_id": ticket_id, "compose_id": compose_id, "selection_id": selection_id, "reason": reason, "kept_verdicts_count": state.kept_verdicts.len()}))?;
    Ok(0)
}

fn cmd_status(args: &[String], stdout: &mut dyn Write) -> Result<i32, CliErr> {
    let (mut journal, mut settings_path, mut now) = (None, None, now_unix_s());
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--journal" => journal = Some(PathBuf::from(next_val(args, &mut i, "--journal")?)),
            "--settings" => settings_path = Some(PathBuf::from(next_val(args, &mut i, "--settings")?)),
            "--now" => now = parse_u64_flag(next_val(args, &mut i, "--now")?, "--now")?,
            other => return Err(CliErr::usage(format!("status: unknown arg {other:?}"))),
        }
        i += 1;
    }
    let journal = req_flag(journal, "status", "--journal")?;
    let (state, truncated) = load_journal(&journal, load_settings(settings_path.as_deref(), now)?)?;
    let ready = state.ready_queue();
    let depth = derive_speculative_depth(ready.len(), state.recent_red_rate(), &state.settings);
    let (batch, metrics) = (state.next_speculative_batch(), state.metrics_summary());
    let queue_order: Vec<Value> = ready.iter().map(|t| json!({
        "ticket_id": t.ticket_id, "tip": t.tip,
        "priority": match t.priority { TicketPriority::P0 => "p0", TicketPriority::Normal => "normal" },
        "reversible": t.reversible, "queued_at": t.queued_at,
        "builder_gate": t.builder_gate,
        "status": match &t.status {
            TicketStatus::Ready => "ready", TicketStatus::AwaitingAgreement => "awaiting_agreement",
            TicketStatus::Published { .. } => "published", TicketStatus::Ejected { .. } => "ejected", TicketStatus::Withdrawn { .. } => "withdrawn",
        },
    })).collect();
    let pending_intent = state.pending_publish_intent.as_ref().map(|intent| json!({
        "compose_id": intent.compose_id, "ticket_ids": intent.ticket_ids, "expected_base": intent.expected_base,
        "composed_commit": intent.composed_commit, "composed_tree": intent.composed_tree, "written_at": intent.written_at,
    }));
    write_json(stdout, &json!({
        "engine_enabled": state.settings.engine_enabled, "halted_reason": state.settings.halted_reason,
        "truncated_trailing_line": truncated, "queue_order": queue_order, "speculative_depth": depth,
        "next_speculative_batch": batch, "kept_verdicts_count": state.kept_verdicts.len(),
        "pending_publish_intent": pending_intent,
        "metrics": {
            "published_count": metrics.published_count, "ejected_count": metrics.ejected_count,
            "recent_red_rate": metrics.recent_red_rate, "wait_p50_s": metrics.wait_p50_s,
            "wait_p90_s": metrics.wait_p90_s, "within_wait_targets": metrics.within_wait_targets,
            "parked_tickets": metrics.parked_tickets,
        },
    }))?;
    Ok(0)
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn write_output_file_refuses_fifo_without_writing_or_hanging() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-gates-cli-fifo-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");
        let fifo = dir.join("out.fifo");
        let status = Command::new("mkfifo").arg(&fifo).status().expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");

        let mut reader = open_no_follow(&fifo, OpenOptions::new().read(true), true)
            .expect("open fifo reader nonblocking");
        let res = write_output_file(&fifo, "sentinel-payload");
        let mut buf = [0u8; 64];
        let read_bytes = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => 0,
            Err(e) => panic!("unexpected fifo read error: {e}"),
        };
        drop(reader);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "write_output_file must refuse non-regular FIFO");
        assert_eq!(
            read_bytes, 0,
            "write_output_file wrote {read_bytes} bytes into a FIFO before rejecting it"
        );
    }
}
