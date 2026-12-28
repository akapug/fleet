
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::pyjson::dumps_value;
use fleetd_infra::regex::Regex;
use fleetd_tasks::Tasks;
use serde_json::{json, Value};

use crate::friction::{autopilot, FrictionSeams};
use crate::settle::friction::token;

use autopilot::Bar;

const USAGE: &str = "usage: fleet friction outcome REFUSAL-ID wrong-guard|prevented-mistake --proof TASK-NUMBER
       fleet friction outcome last|REFUSAL-ID wrong-guard --why TEXT
       fleet friction outcome - wrong-tool --call CMD --said ANSWER --why TEXT";
const REQUIRED: &str = "fleet friction outcome: refusal and closed proof row for its cause are required";
const MISMATCH: &str = "fleet friction outcome: proof row needs a matching guard-correct: or guard-wrong: closure";
const UNKNOWN: &str = "fleet friction outcome: the row's closure does not independently prove this refusal's outcome; disposition stays UNKNOWN";
const NO_SEAT: &str = "fleet friction outcome: no admitted seat";
const NO_ROW: &str = "fleet friction outcome: no friction row for this seat; use the wrong-tool form";
const MARK: &str = "[fleet/friction-outcome:";

/// The context the second form's two callers and `land_on_task` share: the resident's root, its
/// native task fold, the effective settings, the admitted seat, and the composition seams.
struct Outcome<'a> {
    global_dir: &'a Path,
    tasks: &'a Tasks,
    map: &'a BTreeMap<String, Value>,
    seat: &'a str,
    seams: Option<&'a FrictionSeams>,
}

pub(super) fn serve(
    global_dir: &Path,
    tasks: &Tasks,
    map: &BTreeMap<String, Value>,
    args: &[String],
    seat: Option<&str>,
    seams: Option<&FrictionSeams>,
    now: f64,
) -> CliAnswer {
    // Form 3 leads with "-"; form 2 leads with "last" or a refusal ID and puts the claim
    // "wrong-guard" at args[1]; form 1 (--proof) carries the flag "--proof".
    let claim = args.get(1).map(String::as_str);
    let is_proof = args.iter().any(|a| a == "--proof");
    match args.first().map(String::as_str) {
        Some("-") => {
            if seat.is_none_or(str::is_empty) {
                return CliAnswer::refuse(1, NO_SEAT.into());
            }
            let ctx = Outcome { global_dir, tasks, map, seat: seat.unwrap_or_default(), seams };
            wrong_tool(&ctx, args)
        }
        _ if !is_proof && claim == Some("wrong-guard") => {
            if seat.is_none_or(str::is_empty) {
                return CliAnswer::refuse(1, NO_SEAT.into());
            }
            let ctx = Outcome { global_dir, tasks, map, seat: seat.unwrap_or_default(), seams };
            second_form(&ctx, args, now)
        }
        _ => proof_form(tasks, map, args, seat, now),
    }
}

/// Form 1: the --proof form, unchanged.
fn proof_form(tasks: &Tasks, map: &BTreeMap<String, Value>, args: &[String], seat: Option<&str>, now: f64) -> CliAnswer {
    let [id, claim, flag, number] = args else { return super::refused(USAGE) };
    if flag != "--proof" || !fleetd_infra::shell::py_isdigit(number) || !matches!(claim.as_str(), "wrong-guard" | "prevented-mistake") {
        return super::refused(USAGE);
    }
    if seat.is_none_or(str::is_empty) {
        return CliAnswer::refuse(1, NO_SEAT.into());
    }
    let Some(reason) = proof(tasks, map, id, number, now) else {
        return CliAnswer::refuse(1, REQUIRED.into());
    };
    let matches = match claim.as_str() {
        "prevented-mistake" => reason.starts_with("guard-correct"),
        _ => reason.starts_with("guard-wrong:"),
    };
    CliAnswer::refuse(1, if matches { UNKNOWN } else { MISMATCH }.into())
}

/// Form 2: `outcome last|REFUSAL-ID wrong-guard --why TEXT`.
fn second_form(ctx: &Outcome<'_>, args: &[String], now: f64) -> CliAnswer {
    // args[0] is "last" or a refusal ID; args[1] is "wrong-guard" (the dispatch checked this).
    let id = if args[0] == "last" {
        None
    } else {
        let id = &args[0];
        if !token(id) {
            return super::refused(USAGE);
        }
        Some(id.as_str())
    };
    // --why TEXT required (starts at args[2]).
    let mut why = None;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--why" if i + 1 < args.len() => { why = Some(args[i + 1].clone()); i += 2; }
            _ => return super::refused(USAGE),
        }
    }
    let why = why.unwrap_or_default();
    // Find the caller's newest friction row (or the named one).
    let Some(row) = find_row(ctx.global_dir, ctx.map, id, ctx.seat, now) else {
        return CliAnswer::refuse(1, format!("{NO_ROW}; use `fleet friction outcome - wrong-tool --call CMD --said ANSWER --why TEXT`"));
    };
    let cause_ref = cause_ref(&row);
    land_on_task(ctx, cause_ref, None, &why)
}

/// Form 3: `outcome - wrong-tool --call CMD --said ANSWER --why TEXT`.
fn wrong_tool(ctx: &Outcome<'_>, args: &[String]) -> CliAnswer {
    // args[0] == "-"; args[1] must be wrong-tool.
    if args.get(1).map(String::as_str) != Some("wrong-tool") {
        return super::refused(USAGE);
    }
    let mut call = None;
    let mut said = None;
    let mut why = None;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--call" if i + 1 < args.len() => { call = Some(args[i + 1].clone()); i += 2; }
            "--said" if i + 1 < args.len() => { said = Some(args[i + 1].clone()); i += 2; }
            "--why" if i + 1 < args.len() => { why = Some(args[i + 1].clone()); i += 2; }
            _ => return super::refused(USAGE),
        }
    }
    let (Some(call), Some(said)) = (call, said) else { return super::refused(USAGE) };
    let why = why.unwrap_or_default();
    // Cause key: friction-cause:tool|PROGRAM VERB (first two words of CMD).
    let cause_ref = format!("friction-cause:tool|{}", tool_key(&call));
    land_on_task(ctx, cause_ref, Some((&call, &said)), &why)
}

/// The first two words of CMD, lowercased, for the tool cause key (e.g. "fab task").
fn tool_key(call: &str) -> String {
    let words: Vec<&str> = call.split_whitespace().take(2).collect();
    words.join(" ").to_lowercase()
}

/// Land the refusal on the task that cures it: comment the open task with that cause ref, or file one.
/// Returns the one-line answer "on task/N (owner X), Mth agent with it".
fn land_on_task(ctx: &Outcome<'_>, cause_ref: String, call_and_answer: Option<(&str, &str)>, why: &str) -> CliAnswer {
    let bar = Bar::of(ctx.map);
    let project = bar.project.clone();
    // Load the task rows and find the open task with this cause ref.
    let rows = match autopilot::load_follow_tasks(ctx.global_dir, Some(ctx.tasks)) {
        Ok(rows) => rows,
        Err(e) => return CliAnswer::refuse(1, format!("fleet friction outcome: the task record would not read ({e})")),
    };
    let open = autopilot::open_refs(&rows, &project);
    // open_refs maps cause-key -> task id. cause_ref is "friction-cause:KEY", so the key is after the prefix.
    let key = cause_ref.strip_prefix("friction-cause:").unwrap_or(&cause_ref);
    let found = open.get(key).cloned();
    let task_op = ctx.seams.and_then(|s| s.task_op.as_ref());
    let Some(task_op) = task_op else {
        return CliAnswer::refuse(1, "fleet friction outcome: no native task port is bound".into());
    };
    if let Some(tid) = found {
        // Comment the open task. The same agent with the same refusal id twice: one comment.
        let comment_text = format!("{MARK} {}] {}", ctx.seat, comment_body(call_and_answer, why));
        // Dedup: check existing comments for this seat+id marker.
        let already = rows.get(&tid).and_then(|r| r.get("comments")).and_then(Value::as_array).is_some_and(|comments| {
            comments.iter().any(|c| c.get("text").and_then(Value::as_str).is_some_and(|t| t.contains(&format!("{MARK} {}]", ctx.seat))))
        });
        if !already {
            if let Err(e) = task_op("comment", vec![tid.clone(), comment_text]) {
                return CliAnswer::refuse(1, format!("fleet friction outcome: the comment door refused ({e})"));
            }
        }
        return answer_line(&rows, &tid);
    }
    // Not found: file one for the guard owner (the keeper from steward()).
    let owner = autopilot::steward(ctx.global_dir, &bar, key, None);
    let owner = if owner.is_empty() { None } else { Some(owner) };
    let title = format!("friction outcome: {} said wrong", ctx.seat);
    let note = format!("{MARK} {}] {}", ctx.seat, comment_body(call_and_answer, why));
    let payload = json!({
        "cause": cause_ref,
        "note": note,
        "owner": owner,
        "project": project,
        "title": title,
        "seat": ctx.seat,
    });
    let digest = sha256_hex(dumps_value(&payload, None, true).as_bytes());
    let event_id = format!("friction-outcome:{}:{}", ctx.seat, digest);
    let mut args = vec![
        "--producer".to_owned(),
        "--cause".to_owned(),
        cause_ref.clone(),
        "--event-id".to_owned(),
        event_id,
        "--note".to_owned(),
        note,
        "--priority".to_owned(),
        "P1".to_owned(),
        "--project".to_owned(),
        project.clone(),
        "--act".to_owned(),
        "fix the cause this row names, then close the row with what changed".to_owned(),
        "--recheck".to_owned(),
        format!("{}s", bar.bump_every_s),
        "--ref".to_owned(),
        cause_ref.clone(),
    ];
    if let Some(o) = owner {
        args.push("--owner".to_owned());
        args.push(o);
    }
    args.push("--".to_owned());
    args.push(title);
    let out = match task_op("report", args) {
        Ok(out) => out,
        Err(e) => return CliAnswer::refuse(1, format!("fleet friction outcome: the report door refused ({e})")),
    };
    let tid = autopilot::extract_row_id(&out)
        .ok_or_else(|| "the report door named no row".to_owned())
        .unwrap_or_else(|e| format!("fleet friction outcome: {e}"));
    answer_line(&rows, &tid)
}

/// The comment body: who, call, answer, why.
fn comment_body(call_and_answer: Option<(&str, &str)>, why: &str) -> String {
    let mut body = String::new();
    if let Some((call, said)) = call_and_answer {
        body.push_str(&format!("call: {call}\nanswer: {said}\n"));
    }
    if !why.is_empty() {
        body.push_str(&format!("why: {why}"));
    }
    body
}

/// The one-line answer: "on task/N (owner X), Mth agent with it".
fn answer_line(rows: &BTreeMap<String, Value>, tid: &str) -> CliAnswer {
    let owner = rows.get(tid).and_then(|r| r.get("owner")).and_then(Value::as_str).unwrap_or("?");
    // Count how many distinct seats have commented on this task (the "Mth agent with it").
    let agents: usize = rows.get(tid).and_then(|r| r.get("comments")).and_then(Value::as_array).map_or(1, |comments| {
        let seats: std::collections::BTreeSet<&str> = comments.iter().filter_map(|c| c.get("by").and_then(Value::as_str)).collect();
        seats.len().max(1)
    });
    let ordinal = ordinal(agents);
    CliAnswer::out(0, vec![format!("on {tid} (owner {owner}), {ordinal} agent with it")])
}

fn ordinal(num: usize) -> String {
    let suffix = match num % 100 {
        11..=13 => "th",
        _ => match num % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        },
    };
    format!("{num}{suffix}")
}

/// Find the caller's newest friction row, by refusal id when one is named (None: any row of this seat).
fn find_row(global_dir: &Path, map: &BTreeMap<String, Value>, id: Option<&str>, seat: &str, now: f64) -> Option<Value> {
    let ledger = global_dir.join(".state/friction.jsonl");
    let retain_days = super::Settings::of(map).retain_days;
    let mut newest: Option<(f64, Value)> = None;
    for file in super::ledger_generations(&ledger, None, now, retain_days) {
        if super::stream_friction_file(&file, |raw, terminated| {
            if !terminated {
                return;
            }
            if let Ok(row) = fleetd_infra::json::decode::<Value>(raw) {
                let seat_matches = row.get("seat").and_then(Value::as_str) == Some(seat);
                let id_matches = id.is_none_or(|id| row.get("id").and_then(Value::as_str) == Some(id));
                if seat_matches && id_matches {
                    let ts = row.get("ts").and_then(Value::as_str).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                    if newest.as_ref().is_none_or(|(best, _)| ts >= *best) {
                        newest = Some((ts, row));
                    }
                }
            }
        })
        .is_err()
        {
            return None;
        }
    }
    newest.map(|(_, row)| row)
}

/// native-only: NativeOnly::FrictionOutcome
fn proof(tasks: &Tasks, map: &BTreeMap<String, Value>, id: &str, number: &str, now: f64) -> Option<String> {
    // Follow.ledger_rows(include_closed=True), not the routed union or a second Record::open.
    let key = format!("task/{number}");
    let mut rows = tasks.native_rows_where(fleetd_tasks::NativeOnly::FrictionOutcome, |r| r.get("id").and_then(Value::as_str) == Some(key.as_str())).ok()?;
    let task = fleetd_tasks::union::task_row(rows.pop()?.as_object()?);
    if task.get("status")?.as_str()? != "closed" {
        return None;
    }
    let ledger = tasks.root().join(".state/friction.jsonl");
    let mut refusal = None;
    for file in super::ledger_generations(&ledger, None, now, super::Settings::of(map).retain_days) {
        // Oldest match wins, but even a later unreadable generation invalidates the read.
        if super::stream_friction_file(&file, |raw, terminated| {
            if !terminated || refusal.is_some() {
                return;
            }
            if let Ok(row) = fleetd_infra::json::decode::<Value>(raw) {
                if row.get("id").and_then(Value::as_str) == Some(id)
                    && row.get("guard").and_then(Value::as_str).is_some_and(token)
                {
                    refusal = Some(row);
                }
            }
        })
        .is_err()
        {
            return None;
        }
    }
    let cause = cause_ref(&refusal?);
    if !task.get("refs")?.as_array()?.iter().any(|r| r.as_str() == Some(cause.as_str())) {
        return None;
    }
    // closed_of: older rows spell this flat, native Follow keeps the close under closed.why.
    let reason = task
        .get("closed_reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| task.get("closed")?.get("why")?.as_str())
        .unwrap_or_default();
    Some(reason.to_lowercase())
}

pub(super) fn cause_ref(row: &Value) -> String {
    static TIME: LazyLock<Regex> =
        LazyLock::new(|| decimal_pattern(r"\d{4}-\d\d-\d\d(?:t\d\d:\d\d(?::\d\d)?(?:\.\d+)?z?)?|\d\d:\d\d(?::\d\d)?"));
    static PATH: LazyLock<Regex> = LazyLock::new(|| {
        let segment = "[^|\t-\r\u{1c}- \u{85}\u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}]*";
        Regex::new(&format!("{segment}/{segment}")).expect("friction path pattern")
    });
    static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new("[a-z0-9]+").expect("friction word pattern"));
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| decimal_pattern(r"\d+"));
    let text = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_lowercase();
    let guard = text("guard");
    let mut reason = text("reason");
    for who in [text("seat"), text("session")] {
        if who.chars().count() < 3 {
            continue;
        }
        let mut replaced = String::new();
        let mut last = 0;
        for (at, _) in reason.match_indices(who.as_str()) {
            let end = at + who.len();
            if reason.as_bytes()[..at].last().is_some_and(u8::is_ascii_alphanumeric)
                || reason.as_bytes().get(end).is_some_and(u8::is_ascii_alphanumeric)
            {
                continue;
            }
            replaced.push_str(&reason[last..at]);
            replaced.push_str("seat");
            last = end;
        }
        replaced.push_str(&reason[last..]);
        reason = replaced;
    }
    let dated = TIME.replace_all(&reason, "time");
    let paths = PATH.replace_all(&dated, "path");
    let mut folded = String::new();
    let mut last = 0;
    for word in WORD.find_iter(&paths) {
        let s = word.as_str();
        if (7..=64).contains(&s.len())
            && s.bytes().all(|b| b.is_ascii_hexdigit())
            && s.bytes().any(|b| b.is_ascii_digit())
            && s.bytes().any(|b| b.is_ascii_alphabetic())
        {
            folded.push_str(&paths[last..word.start()]);
            folded.push_str("sha");
            last = word.end();
        }
    }
    folded.push_str(&paths[last..]);
    let normalized = NUMBER.replace_all(&folded, "n");
    format!("friction-cause:{guard}|{}", if normalized.is_empty() { "-" } else { normalized.as_ref() })
}

// regex-lite's \d is ASCII. Python's \d means Decimal, while str.isdigit() also accepts
// Numeric_Type=Digit. Same Unicode ranges as infra's private shell/model.rs:421, in blocks of ten.
fn decimal_pattern(pattern: &str) -> Regex {
    const ZEROES: &[u32] = &[
        0x30, 0x660, 0x6f0, 0x7c0, 0x966, 0x9e6, 0xa66, 0xae6, 0xb66, 0xbe6, 0xc66, 0xce6, 0xd66, 0xde6, 0xe50, 0xed0,
        0xf20, 0x1040, 0x1090, 0x17e0, 0x1810, 0x1946, 0x19d0, 0x1a80, 0x1a90, 0x1b50, 0x1bb0, 0x1c40, 0x1c50, 0xa620,
        0xa8d0, 0xa900, 0xa9d0, 0xa9f0, 0xaa50, 0xabf0, 0xff10, 0x104a0, 0x10d30, 0x10d40, 0x11066, 0x110f0, 0x11136,
        0x111d0, 0x112f0, 0x11450, 0x114d0, 0x11650, 0x116c0, 0x116da, 0x11730, 0x118e0, 0x11950, 0x11bf0, 0x11c50,
        0x11d50, 0x11da0, 0x11f50, 0x16130, 0x16a60, 0x16ac0, 0x16b50, 0x16d70, 0x1ccf0, 0x1d7ce, 0x1d7d8, 0x1d7e2,
        0x1d7ec, 0x1d7f6, 0x1e140, 0x1e2f0, 0x1e4f0, 0x1e5f1, 0x1e950, 0x1fbf0,
    ];
    let mut ranges = String::new();
    for &zero in ZEROES {
        ranges.push(char::from_u32(zero).expect("decimal zero"));
        ranges.push('-');
        ranges.push(char::from_u32(zero + 9).expect("decimal nine"));
    }
    Regex::new(&pattern.replace(r"\d", &format!("[{ranges}]"))).expect("friction decimal pattern")
}