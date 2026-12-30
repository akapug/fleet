
use crate::clock::{iso, now, parse_duration, parse_stamp};
use crate::settings::Settings;
use crate::text::{cut, repr};
use crate::verbs::said;
use crate::Tasks;
use fleetd_infra::duty::{Call, CliAnswer, Refusal};
use serde_json::{Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};

/// `fleet pause` usage line.
const USAGE: &str = "usage: fleet pause list [--json] | add ITEM --reason TEXT --resume-when TEXT --owner SEAT [--due WHEN] | resume ITEM [--note TEXT]   (WHEN: +8h, 90m, 2d or an ISO time; default 24h; never past 336h)\n\
Keeps on record what is paused, why, by whom and when it goes on. It stops nothing by itself; list shows what is past its time.\n\
example: fleet pause add nightly-build --reason 'disk is full' --resume-when '20 GB free' --owner my-agent --due +8h";
const GREEN: &str = "GREEN";
const RED: &str = "RED";
const UNKNOWN: &str = "UNKNOWN";
/// The duty the timer half of the census belongs to, and its rows: what this door does not read, said by name.
const TIMER_SEAM: &str = "the user timer half of this census is not read by this command in fleet 0.1 yet, so no timer's verdict is judged here";

struct At {
    registry: PathBuf,
    read_max: u64,
    default_due_h: u64,
    max_due_h: u64,
}

impl At {
    fn of(st: &Settings, root: &Path) -> At {
        At {
            registry: root.join(".state").join(&st.pause_registry_file),
            read_max: st.health_read_max_bytes,
            default_due_h: st.pause_default_due_h,
            max_due_h: st.pause_max_due_h,
        }
    }
}

struct Entry {
    key: String,
    due: String,
    owner: String,
    reason: String,
    resume_when: String,
}

/// `pause.cmd`: one call over the registry. `by` is the proved caller's name; a write with none refuses before it runs.
pub fn command(tasks: &Tasks, call: &Call<'_>) -> Result<Value, Refusal> {
    let st = Settings::load(tasks.root()).map_err(|why| {
        Refusal::with(
            "tasks_unavailable",
            format!("duty 8's settings could not be read safely ({})", cut(&why, 300)),
        )
    })?;
    let args = crate::owner::string_args(call.request.get("args"), false, "args must be a list of strings")?;
    let at = At::of(&st, tasks.root());
    let verb = args.first().map(String::as_str).unwrap_or("list");
    let by = call.caller_text("name").unwrap_or("");
    let resume_own = verb == "resume"
        && args.get(1).is_some_and(|item| {
            let key = key_of(item);
            let (open, _bad, err) = read(&at);
            err.is_none() && !by.trim().is_empty() && open.iter().any(|e| e.key == key && e.owner == by)
        });
    if matches!(verb, "add" | "resume") && !capable(call, "pause.write") && !resume_own {
        return Err(Refusal::with("capability_denied", "pause.write required"));
    }
    Ok(run(&at, &args, by).to_value())
}

fn capable(call: &Call<'_>, cap: &str) -> bool {
    call.caller
        .and_then(|c| c.get("capabilities"))
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(cap)))
}

fn run(at: &At, args: &[String], by: &str) -> CliAnswer {
    let (verb, rest) = match args.split_first() {
        Some((v, r)) => (v.as_str(), r),
        None => ("list", &[][..]),
    };
    if matches!(verb, "-h" | "--help" | "help") {
        return CliAnswer::out(0, vec![USAGE.into()]);
    }
    if verb == "list" {
        return list(at, rest);
    }
    if !matches!(verb, "add" | "resume") || rest.is_empty() || rest[0].starts_with('-') {
        return CliAnswer::refuse(2, format!("fleet pause: {USAGE}"));
    }
    let (item, tail) = (&rest[0], &rest[1..]);
    match verb {
        "resume" => resume(at, item, tail, by),
        _ => add(at, item, tail, by),
    }
}

fn guard(prog: &str, tail: &[String], flags: &[&str], valued: &[&str]) -> Option<CliAnswer> {
    let (code, msg) = fleetd_infra::argv::guard_tail(prog, tail, flags, valued, USAGE)?;
    Some(if code == 0 { CliAnswer::out(0, vec![msg]) } else { CliAnswer::refuse(code, msg) })
}

fn opt<'a>(tail: &'a [String], name: &str) -> Option<&'a str> {
    let i = tail.iter().position(|w| w == name)?;
    tail.get(i + 1).map(String::as_str)
}

fn read(at: &At) -> (Vec<Entry>, Vec<(usize, String)>, Option<String>) {
    let bytes = match fleetd_infra::fs::read_no_follow(&at.registry, at.read_max, false) {
        Ok((bytes, _)) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), Vec::new(), None),
        Err(e) => {
            return (
                Vec::new(),
                Vec::new(),
                Some(format!(
                    "pause registry UNMEASURED ({}): {}",
                    at.registry.display(),
                    crate::text::strerror(&e)
                )),
            )
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    let (mut open, mut malformed): (Vec<Entry>, Vec<(usize, String)>) = (Vec::new(), Vec::new());
    for (n, line) in text.split('\n').enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(row) = fleetd_infra::json::decode_strict(line.as_bytes()) else {
            malformed.push((n + 1, "not JSON".to_owned()));
            continue;
        };
        let op = row.get("op").and_then(Value::as_str).unwrap_or("");
        if !matches!(op, "add" | "resume") {
            malformed.push((n + 1, "op is neither add nor resume".to_owned()));
            continue;
        }
        let key = key_of(row.get("item").and_then(Value::as_str).unwrap_or(""));
        if key.is_empty() {
            malformed.push((n + 1, "no item".to_owned()));
            continue;
        }
        if op == "resume" {
            open.retain(|e| e.key != key);
            continue;
        }
        let member = |f: &str| row.get(f).and_then(Value::as_str).unwrap_or("").trim().to_owned();
        let mut missing: Vec<&str> = ["item", "reason", "resume_when", "owner"]
            .into_iter()
            .filter(|f| member(f).is_empty())
            .collect();
        match row.get("due").map(due_epoch) {
            None => missing.push("due"),
            Some(None) => {
                malformed.push((
                    n + 1,
                    format!("{key} due {} is not a time", row.get("due").map(Value::to_string).unwrap_or_default()),
                ));
                continue;
            }
            Some(Some(_)) => {}
        }
        if !missing.is_empty() {
            malformed.push((n + 1, format!("{key} lacks {}", missing.join(", "))));
            continue;
        }
        open.retain(|e| e.key != key);
        open.push(Entry {
            key,
            due: member("due"),
            owner: member("owner"),
            reason: member("reason"),
            resume_when: member("resume_when"),
        });
    }
    open.sort_by(|a, b| a.key.cmp(&b.key));
    (open, malformed, None)
}

fn key_of(item: &str) -> String {
    let item = item.trim();
    item.strip_suffix(".timer").unwrap_or(item).to_owned()
}

fn due_epoch(value: &Value) -> Option<Option<f64>> {
    match value {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()).map(Some),
        Value::String(s) if !s.trim().is_empty() => Some(parse_stamp(s.trim())),
        _ => Some(None),
    }
}

fn append(at: &At, row: &Value) -> Result<(), String> {
    let mut line = fleetd_infra::json::encode(row).map_err(|e| e.to_string())?;
    line.push(b'\n');
    let locked = fleetd_infra::fs::LockGuard::try_exclusive(&at.registry)
        .map_err(|e| format!("pause registry lock was not had ({})", crate::text::strerror(&e)))?;
    let file = fleetd_infra::fs::open_no_follow(
        &at.registry,
        std::fs::OpenOptions::new().write(true).append(true),
        false,
    )
    .map_err(|e| format!("{}: {}", at.registry.display(), crate::text::strerror(&e)))?;
    let size = file.metadata().map_err(|e| crate::text::strerror(&e))?.len();
    if size + line.len() as u64 > at.read_max {
        return Err("pause registry exceeds read bound".into());
    }
    (&file)
        .write_all(&line)
        .map_err(|e| format!("incomplete pause registry append: {}", crate::text::strerror(&e)))?;
    drop(locked);
    Ok(())
}

fn due_of(at: &At, text: Option<&str>, now: f64) -> Result<f64, String> {
    let text = text.unwrap_or("").trim();
    let due = if text.is_empty() {
        now + at.default_due_h as f64 * 3600.0
    } else {
        when_of(text, now)?
    };
    if due <= now {
        return Err("--due is not in the future".into());
    }
    let ahead = due - now;
    if ahead > at.max_due_h as f64 * 3600.0 {
        return Err(format!(
            "--due is {:.0}h ahead; the most is {}h",
            ahead / 3600.0,
            at.max_due_h
        ));
    }
    Ok(due)
}

fn when_of(text: &str, now: f64) -> Result<f64, String> {
    let span = text.strip_prefix('+').unwrap_or(text);
    let digits = span.len() >= 2 && span.as_bytes()[..span.len() - 1].iter().all(u8::is_ascii_digit);
    if digits {
        if let Some(rel) = parse_duration(span) {
            return Ok(now + rel as f64);
        }
    }
    parse_stamp(text).ok_or_else(|| {
        format!("--due {} is neither a span (+8h, 90m, 2d) nor an ISO time", repr(text))
    })
}

fn add(at: &At, item: &str, tail: &[String], by: &str) -> CliAnswer {
    if let Some(help) = guard("fleet pause add", tail, &[], &["--reason", "--resume-when", "--owner", "--due"]) {
        return help;
    }
    let at_now = now();
    let due = match due_of(at, opt(tail, "--due"), at_now) {
        Ok(due) => due,
        Err(why) => return CliAnswer::refuse(2, format!("fleet pause add: {why}")),
    };
    let value = |name: &str| opt(tail, name).unwrap_or("").trim().to_owned();
    let (reason, resume_when, owner) = (value("--reason"), value("--resume-when"), value("--owner"));
    let key = key_of(item);
    let (open, _bad, err) = read(at);
    if err.is_none() {
        let held = open.iter().find(|e| e.key == key);
        if let Some(held) = held.filter(|h| {
            h.reason == reason
                && h.resume_when == resume_when
                && h.owner == owner
                && (opt(tail, "--due").is_none() || h.due == iso(due))
        }) {
            return CliAnswer::out(
                0,
                vec![said(
                    &format!("fleet pause add {}", held.key),
                    &format!("paused until {}, owner {}", held.due, held.owner),
                )],
            );
        }
    }
    if key.is_empty() || reason.is_empty() || resume_when.is_empty() || owner.is_empty() {
        let mut missing: Vec<String> = [("item", &key), ("reason", &reason), ("resume_when", &resume_when), ("owner", &owner)]
            .into_iter()
            .filter(|(_, v)| v.is_empty())
            .map(|(f, _)| format!("--{}", f.replace('_', "-")))
            .collect();
        missing.sort();
        return CliAnswer::refuse(2, format!("fleet pause add: name {}", missing.join(", ")));
    }
    let row = serde_json::json!({
        "op": "add", "item": key, "reason": reason, "resume_when": resume_when, "owner": owner,
        "due": iso(due), "by": by, "at": iso(at_now),
    });
    if let Err(why) = append(at, &row) {
        return CliAnswer::refuse(2, format!("fleet pause add: {why}"));
    }
    CliAnswer::out(
        0,
        vec![format!(
            "fleet pause: {key} paused until {}, owner {owner}, resume when: {resume_when}",
            iso(due)
        )],
    )
}

fn resume(at: &At, item: &str, tail: &[String], by: &str) -> CliAnswer {
    if let Some(help) = guard("fleet pause resume", tail, &[], &["--note"]) {
        return help;
    }
    let (open, _bad, err) = read(at);
    if let Some(why) = err {
        return CliAnswer::refuse(1, format!("fleet pause resume: {why}"));
    }
    let key = key_of(item);
    let Some(held) = open.iter().find(|e| e.key == key) else {
        return CliAnswer::out(
            0,
            vec![said(&format!("fleet pause resume {key}"), "not paused (no open pause entry)")],
        );
    };
    let row = serde_json::json!({
        "op": "resume", "item": key, "note": opt(tail, "--note").unwrap_or("").trim(),
        "by": by, "at": iso(now()),
    });
    if let Err(why) = append(at, &row) {
        return CliAnswer::refuse(1, format!("fleet pause resume: {why}"));
    }
    let unit = if held.key.contains('.') { held.key.clone() } else { format!("{}.timer", held.key) };
    CliAnswer::out(
        0,
        vec![format!(
            "fleet pause: {} resumed (was due {}, owner {}). Start it yourself if it is a unit: systemctl --user enable --now {unit}",
            held.key, held.due, held.owner
        )],
    )
}

struct Finding {
    kind: &'static str,
    item: String,
    detail: String,
}

struct Census {
    state: &'static str,
    findings: Vec<Finding>,
    detail: String,
    open: Option<Vec<Entry>>,
}

fn census(at: &At, at_now: f64) -> Census {
    let (open, malformed, read_err) = read(at);
    let mut findings: Vec<Finding> = Vec::new();
    for e in &open {
        if let Some(due) = parse_stamp(&e.due).filter(|d| *d <= at_now) {
            findings.push(Finding {
                kind: "past-due",
                item: e.key.clone(),
                detail: format!(
                    "due {}, {:.0}h over; owner {}; resume when: {}",
                    e.due,
                    (at_now - due) / 3600.0,
                    e.owner,
                    e.resume_when
                ),
            });
        }
    }
    for (n, why) in &malformed {
        findings.push(Finding {
            kind: "malformed",
            item: format!("line {n}"),
            detail: why.clone(),
        });
    }
    let unread = read_err.is_some();
    let state = if !findings.is_empty() {
        RED
    } else if unread {
        UNKNOWN
    } else {
        GREEN
    };
    let mut detail = if findings.is_empty() {
        format!(
            "{} open pause entr{}, none past due",
            open.len(),
            if open.len() == 1 { "y" } else { "ies" }
        )
    } else {
        let words: Vec<String> = findings.iter().map(|f| format!("{} {}", f.kind.to_uppercase(), f.item)).collect();
        format!(
            "paused: {} finding{}: {}",
            words.len(),
            if words.len() == 1 { "" } else { "s" },
            words.join(", ")
        )
    };
    if let Some(err) = &read_err {
        if findings.is_empty() {
            detail = "pause coverage UNKNOWN".to_owned();
        }
        detail.push_str("; ");
        detail.push_str(err);
    }
    detail.push_str("; ");
    detail.push_str(TIMER_SEAM);
    Census {
        state,
        findings,
        detail,
        open: if unread { None } else { Some(open) },
    }
}

fn list(at: &At, rest: &[String]) -> CliAnswer {
    if let Some(help) = guard("fleet pause list", rest, &["--json"], &[]) {
        return help;
    }
    let got = census(at, now());
    if rest.iter().any(|w| w == "--json") {
        let findings: Vec<Value> = got
            .findings
            .iter()
            .map(|f| serde_json::json!([f.kind, f.item, f.detail]))
            .collect();
        let open = got.open.as_ref().map_or(Value::Null, |rows| {
            let mut doc = Map::new();
            for e in rows {
                doc.insert(
                    e.key.clone(),
                    serde_json::json!({"due": e.due, "owner": e.owner, "reason": e.reason, "resume_when": e.resume_when}),
                );
            }
            Value::Object(doc)
        });
        let doc = serde_json::json!({"state": got.state, "detail": got.detail, "open": open, "findings": findings});
        let text = fleetd_infra::json::encode(&doc)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        return CliAnswer::out(rc_of(got.state), vec![text]);
    }
    let mut lines = Vec::new();
    match &got.open {
        Some(rows) if rows.is_empty() => {
            lines.push(format!("fleet pause: no open pause entries ({})", at.registry.display()))
        }
        Some(rows) => {
            for e in rows {
                lines.push(format!(
                    "{:<34} due {} owner {}: {} | resume when: {}",
                    e.key, e.due, e.owner, e.reason, e.resume_when
                ));
            }
        }
        None => lines.push("fleet pause: registry UNMEASURED".to_owned()),
    }
    for f in &got.findings {
        lines.push(format!("{:<7} {:<12} {}: {}", RED, f.kind.to_uppercase(), f.item, f.detail));
    }
    lines.push(format!("{} {}", got.state, got.detail));
    CliAnswer::out(rc_of(got.state), lines)
}

fn rc_of(state: &str) -> i32 {
    match state {
        GREEN => 0,
        RED => 1,
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn over_cap_pause_registry_reports_unknown_file_and_size() {
        let dir = std::env::temp_dir().join(format!("g5-pause-overcap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let registry = dir.join(".state/pauses.jsonl");
        std::fs::write(&registry, vec![b'x'; 2048]).unwrap();
        let at = At { registry: registry.clone(), read_max: 1024, default_due_h: 8, max_due_h: 72 };
        let got = census(&at, 1_796_500_000.0);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got.state, UNKNOWN, "{}: {}", got.state, got.detail);
        assert!(
            got.detail.contains(&registry.display().to_string()),
            "detail must name file path {}: {}",
            registry.display(),
            got.detail
        );
        assert!(got.detail.contains("2048"), "detail must name actual byte size: {}", got.detail);
    }
}

#[cfg(test)]
mod help {
    use super::*;

    /// The help keeps its first line, says in a sentence what the call does and shows one that can be typed.
    #[test]
    fn help_of_pause_says_what_a_pause_does() {
        for (page, first, example) in [
            (USAGE, "usage: fleet pause list [--json] | add ITEM --reason TEXT --resume-when TEXT --owner SEAT [--due WHEN] | resume ITEM [--note TEXT]   (WHEN: +8h, 90m, 2d or an ISO time; default 24h; never past 336h)", "example: fleet pause add "),
        ] {
            assert_eq!(page.lines().next(), Some(first));
            assert!(page.lines().any(|l| l.trim_start().starts_with(example)), "no line {example:?} in: {page}");
            assert!(page.lines().skip(1).any(|l| l.trim_end().ends_with('.') && l.split_whitespace().count() > 6), "no sentence in: {page}");
        }
    }
}
