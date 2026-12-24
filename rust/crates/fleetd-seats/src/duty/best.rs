//! `fleet seat best`: the seat's own measured bests on its record (crate::best). It writes only the caller's own list. A helper
//! runs as its seat, so this door cannot tell the two apart: rules/legacy_fence.ts refuses a helper's add or drop.

use super::*;
use crate::best::{block, budget, entries, DEFAULT_BYTES, FIELD, SETTING};

const USAGE: &str = "usage: fleet seat best [<seat>] [--json]
       fleet seat best add VALUE --date YYYY-MM-DD --source ID --reached TEXT --killed TEXT
       fleet seat best drop N
Your measured bests, carried word for word through every compaction and fold. ID is a task (task/N), a job (job_...) or a row
or commit id (8 or more hex). --killed says what ended it, or \"still stands\".";

fn one_line(s: &str) -> String { s.split_whitespace().collect::<Vec<_>>().join(" ") }

/// A task, job, row or commit id: what a reader can open.
fn is_source(s: &str) -> bool {
    let hex = |s: &str| s.len() >= 8 && s.bytes().all(|b| b.is_ascii_hexdigit());
    s.strip_prefix("task/").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) || hex(s.strip_prefix("job_").unwrap_or(s))
}

fn is_date(s: &str) -> bool {
    s.len() == 10 && UtcTimestamp::parse_rfc3339(&format!("{s}T00:00:00Z")).is_some()
}

pub(super) fn writes(rest: &[String]) -> bool {
    matches!(rest.first().map(String::as_str), Some("add" | "drop")) && !asks_help(rest)
}

pub(super) fn seat_best(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let usage = || CliAnswer::refuse(2, USAGE.to_owned());
    if asks_help(rest) { return usage(); }
    let own = helpers::seat_of(call.caller_text("name").unwrap_or("")).to_owned();
    let raw = if duty.fact_settings.is_some() { None } else { read_settings_map(&duty.global_dir).ok() };
    let cap = budget(Some(&helpers::setting(duty, &raw, SETTING, json!(DEFAULT_BYTES))));
    match rest.first().map(String::as_str) {
        Some("add") => {
            let (mut words, mut parts) = (Vec::new(), Map::new());
            let mut it = rest[1..].iter();
            while let Some(w) = it.next() {
                match w.as_str() {
                    "--date" | "--source" | "--reached" | "--killed" => {
                        let Some(v) = it.next() else { return usage() };
                        parts.insert(w[2..].to_owned(), json!(one_line(v)));
                    }
                    w if w.starts_with("--") => return usage(),
                    w => words.push(w.to_owned()),
                }
            }
            parts.insert("value".into(), json!(one_line(&words.join(" "))));
            let part = |k: &str| parts.get(k).and_then(Value::as_str).unwrap_or("");
            if !is_source(part("source")) {
                return CliAnswer::refuse(2, format!("fleet seat best add: refused - no source a reader can open (--source task/N, job_... or a row or commit id); nothing was written\n{USAGE}"));
            }
            if !is_date(part("date")) || ["value", "reached", "killed"].iter().any(|k| part(k).is_empty()) { return usage(); }
            let mut refused = None;
            let mut size = 0;
            let wrote = helpers::fenced_update(duty, "best", &own, |rec| {
                let mut list = entries(rec);
                // When it was written: a compaction before that could not carry it (fleetd-hooks powercompact/check.rs).
                parts.insert("at".into(), json!(UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64)));
                list.push(Value::Object(parts.clone()));
                size = block(&list, usize::MAX).len();
                if size > cap {
                    refused = Some(format!("fleet seat best add: refused - the list would take {size} bytes, over {SETTING}={cap}; shorten it or drop one first (fleet seat best drop N); nothing was written"));
                    return;
                }
                rec.insert(FIELD.into(), Value::Array(list));
            });
            match (wrote, refused) {
                (Err(a), _) => a,
                (_, Some(why)) => CliAnswer::refuse(1, why),
                _ => CliAnswer::out(0, vec![format!("fleet seat best: written; {size} of {cap} bytes, carried at every compaction and fold of {own}")]),
            }
        }
        Some("drop") => {
            let [_, n] = rest else { return usage() };
            let Some(at) = n.parse::<usize>().ok().and_then(|n| n.checked_sub(1)) else { return usage() };
            let mut gone = None;
            let wrote = helpers::fenced_update(duty, "best", &own, |rec| {
                let mut list = entries(rec);
                if at < list.len() {
                    gone = Some(list.remove(at));
                    rec.insert(FIELD.into(), Value::Array(list));
                }
            });
            match (wrote, gone) {
                (Err(a), _) => a,
                (_, None) => CliAnswer::refuse(1, format!("fleet seat best drop: {own} has no entry {n}; nothing was written")),
                (_, Some(e)) => CliAnswer::out(0, vec![format!("fleet seat best: dropped {}", block(&[e], usize::MAX).lines().nth(1).unwrap_or_default())]),
            }
        }
        _ => {
            let as_json = rest.iter().any(|w| w == "--json");
            let names: Vec<&String> = rest.iter().filter(|w| *w != "--json").collect();
            if names.len() > 1 || names.iter().any(|w| w.starts_with("--")) { return usage(); }
            let seat = names.first().map_or(own.as_str(), |s| s.as_str());
            let list = match duty.register().get_map(seat) {
                Ok(Some(rec)) if rec.get("error").is_none() => entries(&rec),
                Ok(None) => return CliAnswer::refuse(1, format!("fleet seat best: unknown seat {}", crate::pytext::py_repr(seat))),
                Ok(Some(_)) | Err(_) => return CliAnswer::refuse(1, format!("fleet seat best: {seat}'s record does not read")),
            };
            if as_json { return CliAnswer::out(0, vec![Value::Array(list).to_string()]); }
            let text = block(&list, usize::MAX);
            if text.is_empty() { return CliAnswer::out(0, vec![format!("{seat} has written no measured best (fleet seat best --help)")]); }
            let mut lines: Vec<String> = text.lines().enumerate().map(|(i, l)| if i == 0 { l.to_owned() } else { format!("{i}{}", &l[1..]) }).collect();
            lines.push(format!("{} of {cap} bytes ({SETTING})", text.len()));
            CliAnswer::out(0, lines)
        }
    }
}
