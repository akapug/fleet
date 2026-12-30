//! * the session is ONE claude seat's own (its record's `session`) and that seat runs nowhere: the words that start THAT
//!   seat in THIS pane, `/bin/sh -c "cd <its folder> && <line>"`, where the line is exactly the start
//!   `fleet seat relaunch <seat> --dry-run` plans (its config home, name, key, carry, `seat.env` words, settings, model,
//!   its own binary, its restart first turn), with no pane made, since the pane already exists;
//! * no seat's session, none named (`claude -r` alone opens the picker), a print run or a fork: nothing, rc 0, and the shim
//!   runs the words as typed;
//! * the session is a seat's that runs now (the census names its seat or its session, or a claude's own argv resumes it,
//!   as a bare pane Orca restored does), or whether it runs did not read, two seats name it, its rest does not read,
//!   or its start cannot be built or carried: rc [`REFUSED`] and one line why; the shim starts nothing, so a session is
//!   never open twice and never comes up bare on the wrong account.
//!
//! A RESTING seat starts QUIET: no first turn, and its rest is left standing (`fleet seat rest <seat> --end` ends it).
//!
//! Who may ask: `cli.run` answers a keyed caller (its key proves this fleetd's user); the op `seat.restore` answers, with
//! no key, only a caller the front proved is this fleetd's own user by the kernel's peer uid. That proof is the front's
//! one keyless door for a caller's environment (`Duty::caller_env`: it reads the asking process's environment only for a
//! same-uid peer it could read, and a client can never send `env` itself, since the route's fields hold only `words`), so
//! an op that arrives without `env` is refused. The answer names a seat, its session and its folder, which that user
//! reads from the register already; no credential value leaves here (the start names the seat's key FILE by its path).
//!
//! Read-only: the register's own records, one census walk, the rest record and the settings the start reads.

use super::{build_relaunch_start, account_at_start, isolated_seat_refusal, paid_start_refusal, project_mcp, SeatsDuty, StartAsker};
use crate::wake::relaunch::{process_gone, unknown_why, ProcessGone};
use fleetd_infra::duty::{Call, CliAnswer, Refusal};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub(super) const OP: &str = "seat.restore";

const USAGE: &str = "usage: fleet seat restore-launch [--nul] [--entered] [--cli PROGRAM] -- <argv>\n  the entry shim's question for a `claude --resume SID` (or, with --cli, a vendor CLI's own resume of SID) no fleet\n  start made: prints the start of the seat that owns SID, in this pane (one word per line; each NUL-terminated with\n  --nul), or nothing when the words run as typed. Read-only.";

pub(super) const REFUSED: i32 = 3;

/// What holds a seat put down on purpose: `$0` is its name in the process list, `$1` the line, the rest the question as it
/// was asked. Only an empty line starts (words typed into the tab, by hand or by a program, start nothing), and the start
/// is asked for then, so it is built from what is true at Enter. One line, so newline framing can carry it.
const HOLD: &str = r#"printf "%s\n" "$1"; shift; [ -t 0 ] || exit 0; while IFS= read -r typed; do [ -z "$typed" ] || { printf "%s\n" "only a bare Enter starts it"; continue; }; start=(); mapfile -d "" -t start < <(fleet seat restore-launch --nul --entered "$@"); [ ${#start[@]} -eq 0 ] || exec "${start[@]}"; printf "%s\n" "nothing started; Enter asks again"; done"#;

/// The one caller-environment name the answer reads: the asking shell's config home, compared with the record's.
pub(super) const CALLER_ENV: [&str; 1] = ["CLAUDE_CONFIG_DIR"];

/// The claude harness words a seat's record may carry; only these seats' sessions are the shim's question.
const CLAUDE_HARNESSES: [&str; 3] = ["claude", crate::recipe::CLAUDE_NATIVE, crate::recipe::CLAUDE_PROXY];

/// Whether a request is one this module answers, so the duty asks the front for [`CALLER_ENV`]: the op, or the words
/// `seat restore-launch ...`.
pub(super) fn reads_caller_env(request: &Map<String, Value>) -> bool {
    if request.get("op").and_then(Value::as_str) == Some(OP) {
        return true;
    }
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    words.first().map(String::as_str) == Some("seat") && words.get(1).map(String::as_str) == Some("restore-launch")
}

/// The keyed door: `cli.run`'s words after `seat restore-launch`.
pub(super) fn serve_words(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    answer(duty, rest, call.request.get("env").and_then(Value::as_object), Some(call.caller_text("name").unwrap_or("caller")))
}

/// The keyless door: op [`OP`] with `words` (`--nul -- <claude argv>`). The front hands `env` only to a peer it proved
/// is this fleetd's own user; with none, nothing is answered.
pub(super) fn serve_op(duty: &SeatsDuty, request: &Map<String, Value>) -> Result<Value, Refusal> {
    let Some(env) = request.get("env").and_then(Value::as_object) else {
        return Err(Refusal::with("authentication_required", "seat.restore answers only this fleetd's own user"));
    };
    let words: Option<Vec<String>> = request.get("words").and_then(Value::as_array)
        .and_then(|a| a.iter().map(|w| w.as_str().map(str::to_owned)).collect());
    let Some(words) = words else {
        return Err(Refusal::with("invalid_request", "seat.restore needs the claude words after --"));
    };
    Ok(answer(duty, &words, Some(env), None).to_value())
}

fn refused(text: String) -> CliAnswer {
    CliAnswer::refuse(REFUSED, text)
}

fn answer(duty: &SeatsDuty, args: &[String], env: Option<&Map<String, Value>>, asker: Option<&str>) -> CliAnswer {
    let (nul, args) = match args.split_first() {
        Some((first, rest)) if first == "--nul" => (true, rest),
        _ => (false, args),
    };
    // Set by [`HOLD`] alone: a person pressed Enter.
    let (entered, args) = match args.split_first() {
        Some((first, rest)) if first == "--entered" => (true, rest),
        _ => (false, args),
    };
    let asked_words = args;
    // A vendor entry shim names its program (`--cli agy`); the claude shim names none, so a claude question never reaches a
    // vendor seat and a vendor question never reaches a claude one.
    let (cli, args) = match args.split_first() {
        Some((first, rest)) if first == "--cli" => match rest.split_first() {
            Some((program, rest)) if program != "--" && !program.is_empty() => (Some(program.rsplit('/').next().unwrap_or(program)), rest),
            _ => return CliAnswer::refuse(2, USAGE.into()),
        },
        _ => (None, args),
    };
    let Some(words) = args.split_first().filter(|(sep, _)| sep.as_str() == "--").map(|(_, words)| words) else {
        return CliAnswer::refuse(2, USAGE.into());
    };
    let question = match cli { Some(_) => vendor_session_of(words), None => crate::lifecycle::session_of(words) };
    let Some(asked) = question.session else { return CliAnswer::out(0, Vec::new()) };
    let register = duty.register();
    let names = match register.own_names() {
        Ok(names) => names,
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat restore-launch: the register did not read: {err}")),
    };
    let records = names.into_iter().filter_map(|seat| register.get_map(&seat).ok().flatten().map(|record| (seat, record)));
    let found: Vec<(String, Map<String, Value>)> = match cli {
        Some(program) => vendor_holders(records, program, &asked),
        None => records.filter(|(_, record)| {
            let claude = record.get("harness").and_then(Value::as_str).is_some_and(|h| CLAUDE_HARNESSES.contains(&h));
            claude && record.get("session").and_then(Value::as_str) == Some(asked.as_str())
        }).collect(),
    };
    // The session the seat's record names (a vendor's question may name it by its transcript's path).
    let session = found.first().and_then(|(_, r)| r.get("session").and_then(Value::as_str)).unwrap_or(&asked).to_owned();
    let say = format!("[fleet restore-launch] session {session}");
    let (seat, record) = match found.as_slice() {
        [] => return CliAnswer::out(0, Vec::new()),
        [one] => one,
        many => return refused(format!("{say} is named by {} seats ({}); nothing started: `fleet seat where <seat>` reads each",
            many.len(), many.iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>().join(", "))),
    };
    if let Some(mark) = crate::record::test_mark(record) {
        if mark.until <= crate::record::now_epoch() {
            let ended = crate::record::epoch_ts(mark.until).unwrap_or_else(|| mark.until.to_string());
            return refused(format!("{say} is seat {seat}'s, whose test ended at {ended}; a test seat does not start past its end, so nothing starts here and a shell is left. To bring it back: `fleet seat start {seat} --test --test-until T` (runs it as a test again), or `fleet seat set {seat} --test none --because WHY` takes the mark off an agent that stays"));
        }
    }
    if let Ok((Some(_), None)) = crate::record::archive_live(&duty.global_dir, seat) {
        return refused(format!("{say} is seat {seat}, which is archived; nothing starts here and a shell is left. To bring it back: `fleet seat archive {seat} --unarchive`, then `fleet seat start {seat}` or `fleet seat relaunch {seat}`"));
    }
    if let Some(end) = super::expertwake::ended(record, crate::record::now_epoch()) {
        return refused(format!("{say} is seat {seat}, an expert whose goal's time ended at {end}; nothing starts here and a shell is left. `fleet expert open TOPIC --goal TEXT --apply` wakes it again"));
    }
    if let Err(why) = isolated_seat_refusal(duty, seat, "fleet seat restore-launch") {
        return refused(format!("{say}: {why}"));
    }
    if let Some(why) = running(duty, seat, record, &session) {
        return refused(format!("{say} is seat {seat}'s, and it runs now ({why}); nothing started, so the session is never open twice: `fleet seat relaunch {seat}` restarts it"));
    }
    if let Some(node) = crate::census::remote_node(&Value::Object(record.clone())) {
        return refused(format!("{say} is seat {seat}'s, which runs on node {node}; nothing started here: that node's `fleet seat relaunch {seat}` restarts it"));
    }
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let rested = match crate::wake::read::rest_record(&duty.global_dir, seat) {
        crate::wake::Reader::Unknown(why) => return refused(format!("{say} is seat {seat}'s, and its rest does not read ({why}); nothing started, since the owner may have rested it: `fleet seat where {seat}` reads it")),
        crate::wake::Reader::Read(r) if !crate::wake::rest::over(&r, now) => Some(r),
        _ => None,
    };
    // Before anything a start does (account, MCP projection, the helper door): a held tab has started nothing.
    if !entered {
        if let Some((since, why)) = put_down(record, rested.as_ref(), now) {
            let line: String = format!("{seat} is stopped since {since}, because {why}. Enter starts it").chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
            let mut argv: Vec<String> = ["/bin/bash", "-c", HOLD, "fleet-held"].map(str::to_owned).into();
            argv.push(line);
            argv.extend(asked_words.iter().cloned());
            if argv.iter().any(|w| w.contains('\0') || (!nul && w.contains('\n'))) {
                return refused(format!("{say}: seat {seat} is stopped and these words cannot be carried; nothing started"));
            }
            return CliAnswer::out(0, argv);
        }
    }
    let Some(cwd) = ["worktree", "repo"].iter().find_map(|k| record.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty())).map(PathBuf::from) else {
        return refused(format!("{say} is seat {seat}'s, and its record names no folder (worktree or repo) to start it in; nothing started: `fleet seat relaunch {seat} --cwd DIR` starts it"));
    };
    let mut turn = BTreeMap::new();
    if rested.is_some() { turn.insert("--no-first-turn", ""); }
    if let Err(why) = paid_start_refusal(duty, record, "fleet seat restore-launch") {
        return refused(format!("{say}: {why}"));
    }
    let mut record = record.clone();
    let account = match account_at_start(duty, seat, &mut record, "fleet seat restore-launch", StartAsker::Restore, false) {
        Ok(said) => said,
        Err(why) => return refused(format!("{say}: {why}")),
    };
    let record = &record;
    // Orca opened a window for this start: the seat's program runs in it as in any window, also where its record names none.
    turn.insert(super::start::IN_A_WINDOW, "");
    let start = match build_relaunch_start(duty, seat, record, &cwd, Some(&session), None, &turn, false, true) {
        Ok(start) => start,
        Err(err) => return refused(format!("{say} is seat {seat}'s, and its start did not build ({err}); nothing started, so it never comes up bare: `fleet seat relaunch {seat}` names why")),
    };
    let start = match project_mcp(duty, seat, record, start, true) {
        Ok(start) => start,
        Err(err) => return refused(format!("{say} is seat {seat}'s, and its MCP preparation refused ({err}); nothing started, so it never comes up bare: `fleet seat relaunch {seat}` names why")),
    };
    // claude finds a session only under the project folder of the cwd it starts in: the seat's own folder, not the pane's.
    let line = start.line();
    let argv = vec!["/bin/sh".to_owned(), "-c".to_owned(), format!("cd {} && {}", crate::recipe::quote(&start.cwd), line)];
    if argv.iter().any(|w| w.contains('\0') || (!nul && w.contains('\n'))) {
        return refused(format!("{say}: seat {seat}'s start has an unrepresentable character; nothing started"));
    }
    // Its last process ended with the pane it is restored into: its helpers are listed and counted as after any restart.
    super::relaunch::door_stopped(duty, seat, record, Some(&session));
    super::relaunch::door_started(duty, seat, crate::record::now_epoch());
    let asker_label = match asker {
        Some(who) => who.to_owned(),
        None => {
            let shim = cli.map_or_else(|| "claude-shim".to_owned(), |p| format!("{p}-shim"));
            if entered { format!("seat.restore ({shim}, after Enter)") } else { format!("seat.restore ({shim})") }
        }
    };
    crate::wake::relaunch::append_log(
        &duty.state_root.join("seats"),
        seat,
        &format!("fleet seat restore-launch by {asker_label}: started session={session} in {}{}", start.cwd, start.mode_note()),
    );
    let mut out = CliAnswer::out(0, argv);
    out.notes.push(format!("{say} is seat {seat}'s; it starts as that seat (the start `fleet seat relaunch {seat}` plans)"));
    out.notes.extend(account.into_iter().chain(start.mode_said.clone()).map(|said| format!("{say}: {said}")));
    if let Some(r) = &rested {
        out.notes.push(format!("{say}: seat {seat} is {}; it starts QUIET: the rest stands, so nothing wakes it, no work is offered and no delivery rings; `fleet seat rest {seat} --end` ends the rest", crate::wake::rest::phrase_named(r, &crate::wake::rest::owner_names(&duty.global_dir))));
    }
    let asked = env.and_then(|e| e.get("CLAUDE_CONFIG_DIR")).and_then(Value::as_str).filter(|s| !s.is_empty());
    let own = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty());
    if let (Some(asked), Some(own)) = (asked, own) {
        let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
        if real(asked) != real(own) {
            out.notes.push(format!("{say}: the asking shell names config home {asked}; seat {seat}'s record names {own}, and the record's home wins (the seat's transcript, login and settings live there)"));
        }
    }
    if !question.other.is_empty() {
        out.notes.push(format!("{say}: the seat's start carries its own words; these typed ones are not carried: {}", question.other.join(" ")));
    }
    out
}

/// Since when and why somebody put this seat down on purpose, or None: the mark `fleet seat stop` leaves, a rest a
/// person ordered that still stands ([`crate::wake::rest::ordered`]: not a wall, not a derived rest, not a node drain),
/// or the desired-down mark of `fleet seat down`.
fn put_down(record: &Map<String, Value>, rest: Option<&crate::wake::rest::RestRecord>, now: f64) -> Option<(String, String)> {
    use crate::wake::rest;
    let said = |mark: &Value, key: &str| mark.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_owned);
    let marked = |mark: &Value| {
        let since = said(mark, "at").unwrap_or_else(|| "an unrecorded time".to_owned());
        let why = said(mark, "reason").unwrap_or_else(|| said(mark, "by").map_or_else(|| "nobody said why".to_owned(), |by| format!("{by} stopped it")));
        (since, why)
    };
    if rest::stop_words(record).is_some() {
        return record.get(rest::STOPPED).map(marked);
    }
    if let Some(r) = rest.filter(|r| rest::ordered(r, now)) {
        return Some((rest::epoch_ts(r.at), r.because.clone()));
    }
    rest::down_of(record).map(|down| marked(&down))
}

/// A vendor CLI's own resume words: the value its resume flag names, whatever the family, since the seat it must
/// name is matched by its family and its record's session in [`vendor_holders`]. A print run is no pane's session
/// (devin, grok and agy take `-p`/`--print`), so it names none. Vendor ids are not claude's UUIDs (devin's are
/// words, `rainy-juice`), so any value that is not a flag is read.
pub(crate) fn vendor_session_of(words: &[String]) -> crate::lifecycle::ShimQuestion {
    const FLAGS: [&str; 4] = ["--conversation", "--session", "--resume", "-r"];
    let (mut session, mut other, mut at) = (None, Vec::new(), 0);
    while at < words.len() {
        let word = words[at].as_str();
        at += 1;
        if matches!(word, "-p" | "--print") {
            return crate::lifecycle::ShimQuestion { session: None, other: Vec::new() };
        }
        if FLAGS.contains(&word) || (word == "resume" && session.is_none()) {
            if let Some(value) = words.get(at).filter(|v| !v.starts_with('-') && !v.trim().is_empty()) {
                session = Some(value.clone());
                at += 1;
            }
            continue;
        }
        if let Some(value) = FLAGS.iter().find_map(|f| word.strip_prefix(f).and_then(|r| r.strip_prefix('='))) {
            if !value.trim().is_empty() { session = Some(value.to_owned()); }
            continue;
        }
        other.push(word.to_owned());
    }
    crate::lifecycle::ShimQuestion { session, other }
}

/// Every vendor-CLI seat of `program`'s family (its record's family row names that CLI, or is named it: `pi`, whose
/// process is its launcher) whose record names the asked session: the id itself, or the transcript the asked path is,
/// whose first line's `id` names its session (pi's session file: `{"type":"session",...,"id":"<id>"}`).
/// A program fleet has no family for answers nothing.
fn vendor_holders(records: impl Iterator<Item = (String, Map<String, Value>)>, program: &str, asked: &str) -> Vec<(String, Map<String, Value>)> {
    let mut ids = vec![asked.to_owned()];
    ids.extend(transcript_session(asked));
    records.filter(|(_, record)| {
        record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI)
            && crate::recipe::program_row(record).is_some_and(|f| f.cli == Some(program) || f.name == program)
            && record.get("session").and_then(Value::as_str).is_some_and(|s| ids.iter().any(|id| id == s))
    }).collect()
}

/// The session a transcript at absolute path `path` names on its first line (its `id`), read bounded (64 KiB) and
/// read-only; None for anything else (not a path, not a regular file, no such line).
fn transcript_session(path: &str) -> Option<String> {
    if !path.starts_with('/') { return None; }
    use std::io::Read;
    let file = fleetd_infra::fs::open_no_follow(std::path::Path::new(path), std::fs::OpenOptions::new().read(true), true).ok()?;
    if !file.metadata().is_ok_and(|m| m.is_file()) { return None; }
    let mut head = Vec::new();
    file.take(64 * 1024).read_to_end(&mut head).ok()?;
    let line = head.split(|b| *b == b'\n').next()?;
    let head: Value = serde_json::from_slice(line).ok()?;
    (head.get("type").and_then(Value::as_str) == Some("session"))
        .then(|| head.get("id").and_then(Value::as_str).filter(|id| !id.trim().is_empty()).map(str::to_owned))
        .flatten()
}

/// Why a claude process holds `session` by its own argv (`--resume SID`, `--resume=SID` or `-r SID`, anywhere among its words), or None.
fn resumes_by_argv(proc_root: &std::path::Path, census: &crate::census::Census, session: &str) -> Option<String> {
    census.rows.iter().filter(|r| r.kind == crate::census::Kind::Anthropic && !r.headless).find_map(|row| {
        // A hook-backed current session supersedes the launch-time argv: an in-pane /resume keeps the process.
        if row.session.as_deref().is_some_and(|current| current != session) { return None; }
        let dir = proc_root.join(row.pid.to_string());
        if let Ok(exe) = std::fs::read_link(dir.join("exe")) {
            let program = exe.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if crate::census::SHELL_COMMS.contains(&program.trim_end_matches(crate::harnessver::DELETED)) { return None; }
        }
        let raw = match fleetd_infra::fs::read_no_follow(&dir.join("cmdline"), 1024 * 1024, false) {
            Ok((raw, _)) => raw,
            // The process ended between the census and this read: it holds nothing now.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc_esrch()) => return None,
            Err(e) => return Some(format!("process {}'s argv does not read ({e}), so whether it resumes the session is UNKNOWN", row.pid)),
        };
        let words: Vec<String> = raw.split(|b| *b == 0).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect();
        let resumed = crate::lifecycle::session_of(words.get(1..).unwrap_or_default()).session;
        (resumed.as_deref() == Some(session)).then(|| format!("process {} resumes the session (its own argv names it)", row.pid))
    })
}

/// ESRCH: /proc answers it for a process that ended while its entry was read.
const fn libc_esrch() -> i32 { 3 }

fn running(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, session: &str) -> Option<String> {
    let census = duty.walk_census();
    if let Some(row) = census.rows.iter().find(|r| !r.child && !r.headless && r.session.as_deref() == Some(session)) {
        return Some(format!("process {} holds the session", row.pid));
    }
    if let Some(why) = resumes_by_argv(&duty.proc_root, &census, session) {
        return Some(why);
    }
    match process_gone(seat, record, &census, &duty.proc_root) {
        ProcessGone::Gone => None,
        ProcessGone::Live => Some(format!("the process census finds {seat} live")),
        ProcessGone::Unknown => Some(format!("whether it runs is UNKNOWN: {}", unknown_why(seat, record, &census, &duty.proc_root))),
    }
}

#[cfg(test)]
mod hardening_audit_tests {
    use super::*;

    #[test]
    fn transcript_session_rejects_blank_id_and_empty_equals_preserves_session() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("restorelaunch-hardening-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let blank = dir.join("blank.jsonl");
        for id in ["", "   "] {
            let line = serde_json::json!({"type": "session", "id": id}).to_string();
            std::fs::write(&blank, format!("{line}\n")).unwrap();
            assert_eq!(transcript_session(blank.to_str().unwrap()), None, "blank id {id:?} must not match");
        }
        let _ = std::fs::remove_dir_all(&dir);
        let q = vendor_session_of(&["--resume".into(), "sid-1".into(), "--resume=".into()]);
        assert_eq!(q.session.as_deref(), Some("sid-1"), "empty --resume= must not clear prior session");
    }
}
