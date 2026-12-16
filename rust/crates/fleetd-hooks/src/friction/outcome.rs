//! gen3 frictionloop.py:3437-3515. This is a proof check, not a label writer. The task's author
//! controls both its refs and its close reason; even their agreement cannot classify one refusal.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use fleetd_infra::duty::CliAnswer;
use fleetd_infra::regex::Regex;
use fleetd_tasks::Tasks;
use serde_json::Value;

use crate::settle::friction::token;

const USAGE: &str = "usage: fleet friction outcome REFUSAL-ID wrong-guard|prevented-mistake --proof TASK-NUMBER";
const REQUIRED: &str = "fleet friction outcome: refusal and closed proof row for its cause are required";
const MISMATCH: &str = "fleet friction outcome: proof row needs a matching guard-correct: or guard-wrong: closure";
const UNKNOWN: &str = "fleet friction outcome: the row's closure does not independently prove this refusal's outcome; disposition stays UNKNOWN";

pub(super) fn serve(
    tasks: &Tasks,
    map: &BTreeMap<String, Value>,
    args: &[String],
    seat: Option<&str>,
    now: f64,
) -> CliAnswer {
    let [id, claim, flag, number] = args else { return super::refused(USAGE) };
    if flag != "--proof" || !fleetd_infra::shell::py_isdigit(number) || !matches!(claim.as_str(), "wrong-guard" | "prevented-mistake") {
        return super::refused(USAGE);
    }
    if seat.is_none_or(str::is_empty) {
        return CliAnswer::refuse(1, "fleet friction outcome: no admitted seat".into());
    }
    let Some(reason) = proof(tasks, map, id, number, now) else {
        return CliAnswer::refuse(1, REQUIRED.into());
    };
    // Gen3's CLI uses GUARD_CORRECT (no colon); the stricter record_outcome leaf still
    // refuses *every* candidate, including a malformed token or an existing outcome.
    let matches = match claim.as_str() {
        "prevented-mistake" => reason.starts_with("guard-correct"),
        _ => reason.starts_with("guard-wrong:"),
    };
    CliAnswer::refuse(1, if matches { UNKNOWN } else { MISMATCH }.into())
}

fn proof(tasks: &Tasks, map: &BTreeMap<String, Value>, id: &str, number: &str, now: f64) -> Option<String> {
    // Follow.ledger_rows(include_closed=True), not the routed union or a second Record::open.
    let key = format!("task/{number}");
    let mut rows = tasks.rows_where(|r| r.get("id").and_then(Value::as_str) == Some(key.as_str())).ok()?;
    let task = fleetd_tasks::union::task_row(rows.pop()?.as_object()?);
    if task.get("status")?.as_str()? != "closed" {
        return None;
    }
    let ledger = tasks.root().join(".state/friction.jsonl");
    let mut refusal = None;
    for file in super::ledger_generations(&ledger, None, now, super::Settings::of(map).retain_days) {
        let bytes = match fleetd_infra::fs::read_regular(&file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        // Oldest match wins, but even a later unreadable generation invalidates the read.
        if refusal.is_none() {
            refusal = super::committed_rows(&bytes).find(|row| {
                row.get("id").and_then(Value::as_str) == Some(id)
                    && row.get("guard").and_then(Value::as_str).is_some_and(token)
            });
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

/// `cause_key` / `_norm` (frictionloop.py:1344): substitutions run in order. The seat and
/// session are literal strings, never regexes, and SHA boundaries are ASCII alphanumerics.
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
        0x111d0, 0x112f0, 0x11450, 0x114d0, 0x11650, 0x116c0, 0x116d0, 0x116da, 0x11730, 0x118e0, 0x11950, 0x11bf0, 0x11c50,
        0x11d50, 0x11da0, 0x11f50, 0x16130, 0x16a60, 0x16ac0, 0x16b50, 0x16d70, 0x1ccf0, 0x1d7ce, 0x1d7d8, 0x1d7e2, 0x1d7ec,
        0x1d7f6, 0x1e140, 0x1e2f0, 0x1e4f0, 0x1e5f1, 0x1e950, 0x1fbf0,
    ];
    let mut ranges = String::new();
    for &zero in ZEROES {
        ranges.push(char::from_u32(zero).expect("decimal zero"));
        ranges.push('-');
        ranges.push(char::from_u32(zero + 9).expect("decimal nine"));
    }
    Regex::new(&pattern.replace(r"\d", &format!("[{ranges}]"))).expect("friction decimal pattern")
}
