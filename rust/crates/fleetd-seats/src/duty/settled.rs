//! `fleet seat settled`: what the seat has settled with the owner (or its realm's certainties), on its record
//! (crate::settled). It writes only the caller's own list. A helper runs as its seat, so this door cannot tell the two
//! apart: rules/legacy_fence.ts refuses a helper's add, set or drop.

use super::*;
use crate::settled::{block, budget, entries, DEFAULT_BYTES, FIELD, SETTING};

const USAGE: &str = "usage: fleet seat settled [<seat>] [--json]
       fleet seat settled add TEXT [--date YYYY-MM-DD]
       fleet seat settled set N TEXT [--date YYYY-MM-DD]
       fleet seat settled drop N
What you settled with the owner (one line each with the day), carried word for word through every compaction and fold.
--date defaults to today's UTC date (YYYY-MM-DD). Change a line in place with `set N` when he corrects it.";

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_date(s: &str) -> bool {
    s.len() == 10 && UtcTimestamp::parse_rfc3339(&format!("{s}T00:00:00Z")).is_some()
}

fn today_utc() -> String {
    UtcTimestamp::now().map(UtcTimestamp::format_utc_date).unwrap_or_default()
}

pub(super) fn writes(rest: &[String]) -> bool {
    matches!(rest.first().map(String::as_str), Some("add" | "set" | "drop")) && !asks_help(rest)
}

fn parse_text_and_date(args: &[String]) -> Option<(String, String)> {
    let (mut words, mut date) = (Vec::new(), None);
    let mut it = args.iter();
    while let Some(w) = it.next() {
        match w.as_str() {
            "--date" => {
                let v = it.next()?;
                date = Some(one_line(v));
            }
            w if w.starts_with("--") => return None,
            w => words.push(w.to_owned()),
        }
    }
    let text = one_line(&words.join(" "));
    let date = date.unwrap_or_else(today_utc);
    if text.is_empty() || !is_date(&date) {
        return None;
    }
    Some((text, date))
}

fn refresh_settled(duty: &SeatsDuty, raw: &Option<Map<String, Value>>, seat: &str, session: Option<&str>) {
    let Some(refresh) = &duty.settled_refresh else {
        return;
    };
    let loaded;
    let src = match raw {
        Some(m) => m,
        None => {
            loaded = read_settings_map(&duty.global_dir).unwrap_or_default();
            &loaded
        }
    };
    let map: BTreeMap<String, Value> = src.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    refresh(&duty.global_dir, &map, seat, session);
}

pub(super) fn seat_settled(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let usage = || CliAnswer::refuse(2, USAGE.to_owned());
    if asks_help(rest) {
        return usage();
    }
    let own = helpers::seat_of(call.caller_text("name").unwrap_or("")).to_owned();
    let raw = if duty.fact_settings.is_some() { None } else { read_settings_map(&duty.global_dir).ok() };
    let cap = budget(Some(&helpers::setting(duty, &raw, SETTING, json!(DEFAULT_BYTES))));
    match rest.first().map(String::as_str) {
        Some("add") => {
            let Some((text, date)) = parse_text_and_date(&rest[1..]) else {
                return usage();
            };
            let mut refused = None;
            let mut size = 0;
            let mut session = None;
            let wrote = helpers::fenced_update(duty, "settled", &own, |rec| {
                let mut list = entries(rec);
                let mut entry = Map::new();
                entry.insert("text".into(), json!(text));
                entry.insert("date".into(), json!(date));
                entry.insert("at".into(), json!(UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64)));
                list.push(Value::Object(entry));
                size = block(&list, usize::MAX).len();
                if size > cap {
                    refused = Some(format!(
                        "fleet seat settled add: refused - the list would take {size} bytes, over {SETTING}={cap}; shorten it or drop one first (fleet seat settled drop N); nothing was written"
                    ));
                    return;
                }
                session = rec.get("session").and_then(Value::as_str).map(str::to_owned);
                rec.insert(FIELD.into(), Value::Array(list));
            });
            match (wrote, refused) {
                (Err(a), _) => a,
                (_, Some(why)) => CliAnswer::refuse(1, why),
                _ => {
                    refresh_settled(duty, &raw, &own, session.as_deref());
                    CliAnswer::out(0, vec![format!("fleet seat settled: written; {size} of {cap} bytes, carried at every compaction and fold of {own}")])
                }
            }
        }
        Some("set") => {
            let Some(n) = rest.get(1) else {
                return usage();
            };
            let Some(at) = n.parse::<usize>().ok().and_then(|n| n.checked_sub(1)) else {
                return usage();
            };
            let Some((text, date)) = parse_text_and_date(&rest[2..]) else {
                return usage();
            };
            let mut refused = None;
            let mut missing = false;
            let mut size = 0;
            let mut session = None;
            let wrote = helpers::fenced_update(duty, "settled", &own, |rec| {
                let mut list = entries(rec);
                if at >= list.len() {
                    missing = true;
                    return;
                }
                let mut entry = Map::new();
                entry.insert("text".into(), json!(text));
                entry.insert("date".into(), json!(date));
                entry.insert("at".into(), json!(UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64)));
                list[at] = Value::Object(entry);
                size = block(&list, usize::MAX).len();
                if size > cap {
                    refused = Some(format!(
                        "fleet seat settled set: refused - the list would take {size} bytes, over {SETTING}={cap}; shorten it or drop one first (fleet seat settled drop N); nothing was written"
                    ));
                    return;
                }
                session = rec.get("session").and_then(Value::as_str).map(str::to_owned);
                rec.insert(FIELD.into(), Value::Array(list));
            });
            match (wrote, missing, refused) {
                (Err(a), _, _) => a,
                (_, true, _) => CliAnswer::refuse(1, format!("fleet seat settled set: {own} has no entry {n}; nothing was written")),
                (_, _, Some(why)) => CliAnswer::refuse(1, why),
                _ => {
                    refresh_settled(duty, &raw, &own, session.as_deref());
                    CliAnswer::out(0, vec![format!("fleet seat settled: updated {n}; {size} of {cap} bytes, carried at every compaction and fold of {own}")])
                }
            }
        }
        Some("drop") => {
            let [_, n] = rest else {
                return usage();
            };
            let Some(at) = n.parse::<usize>().ok().and_then(|n| n.checked_sub(1)) else {
                return usage();
            };
            let mut gone = None;
            let mut session = None;
            let wrote = helpers::fenced_update(duty, "settled", &own, |rec| {
                let mut list = entries(rec);
                if at < list.len() {
                    gone = Some(list.remove(at));
                    session = rec.get("session").and_then(Value::as_str).map(str::to_owned);
                    rec.insert(FIELD.into(), Value::Array(list));
                }
            });
            match (wrote, gone) {
                (Err(a), _) => a,
                (_, None) => CliAnswer::refuse(1, format!("fleet seat settled drop: {own} has no entry {n}; nothing was written")),
                (_, Some(e)) => {
                    refresh_settled(duty, &raw, &own, session.as_deref());
                    CliAnswer::out(0, vec![format!("fleet seat settled: dropped {}", block(&[e], usize::MAX).lines().nth(1).unwrap_or_default())])
                }
            }
        }
        _ => {
            let as_json = rest.iter().any(|w| w == "--json");
            let names: Vec<&String> = rest.iter().filter(|w| *w != "--json").collect();
            if names.len() > 1 || names.iter().any(|w| w.starts_with("--")) {
                return usage();
            }
            let seat = names.first().map_or(own.as_str(), |s| s.as_str());
            let list = match duty.register().get_map(seat) {
                Ok(Some(rec)) if rec.get("error").is_none() => entries(&rec),
                Ok(None) => return CliAnswer::refuse(1, format!("fleet seat settled: unknown seat {}", crate::pytext::py_repr(seat))),
                Ok(Some(_)) | Err(_) => return CliAnswer::refuse(1, format!("fleet seat settled: {seat}'s record does not read")),
            };
            if as_json {
                return CliAnswer::out(0, vec![Value::Array(list).to_string()]);
            }
            let text = block(&list, usize::MAX);
            if text.is_empty() {
                return CliAnswer::out(0, vec![format!("{seat} has written no settled items (fleet seat settled --help)")]);
            }
            let mut lines: Vec<String> = text.lines().enumerate().map(|(i, l)| if i == 0 { l.to_owned() } else { format!("{i}{}", &l[1..]) }).collect();
            lines.push(format!("{} of {cap} bytes ({SETTING})", text.len()));
            CliAnswer::out(0, lines)
        }
    }
}
