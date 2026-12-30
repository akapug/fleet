
use super::{asks_help, json_answer, named_seat_facts, not_served_flag, parse, refuse_lines, Scan, SeatsDuty};
use crate::identity::{FaceRow, FacesRead};
use crate::pytext::{clip, epoch_ts, py_str, truthy};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;

const AVAILABILITY_USAGE: &str = "\
usage: fleet seat availability <seat> [--json]
Says whether the seat can take work now, and its rest if it has one.
example: fleet seat availability my-agent";
const FACES_USAGE: &str = "usage: fleet seat faces [--json]\nEvery claimed face: seat, face, when planted, and the session that planted it.";

pub(super) fn availability(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let (words, flags) = match parse(rest, &["--json"]) {
        Scan::Help => return CliAnswer::refuse(2, AVAILABILITY_USAGE.into()),
        Scan::Unknown(flag) => return not_served_flag(&flag),
        Scan::Words(words, flags) => (words, flags),
    };
    let [seat] = &words[..] else { return CliAnswer::refuse(2, AVAILABILITY_USAGE.into()) };
    let verdict = match duty.resolve_now(&duty.register(), seat) {
        Ok(Some((bound, record))) => named_seat_facts(duty, seat, &bound, &record).classify(),
        Ok(None) => return CliAnswer::refuse(1, format!("fleet seat availability: no seat named {seat}")),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat availability: the register did not read: {err}")),
    };
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let said_now = crate::seatwords::availability(&duty.global_dir, seat, verdict.state, now);
    let (availability, resting, why) = (said_now.word.as_str(), said_now.rest.as_deref(), said_now.rest_unreadable.as_deref());
    if flags.contains("--json") {
        return json_answer(&json!({"seat": seat, "availability": availability, "state": verdict.state, "reason": verdict.reason,
            "rest": resting, "rest_unreadable": why}));
    }
    let said = resting.unwrap_or(&verdict.reason);
    let mut lines = vec![if said_now.answers { format!("{seat}: {said}") } else { format!("{seat}: {availability} \u{2014} {said}") }];
    lines.extend(why.map(|why| format!("  rest record: UNKNOWN ({why})")));
    CliAnswer::out(0, lines)
}

pub(super) fn faces(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let flags = match parse(rest, &["--json"]) {
        Scan::Help => return refuse_lines(2, FACES_USAGE),
        Scan::Unknown(flag) => return not_served_flag(&flag),
        Scan::Words(words, _) if !words.is_empty() => return refuse_lines(2, FACES_USAGE),
        Scan::Words(_, flags) => flags,
    };
    let (read, unchecked) = duty.faces_now();
    let mut rows: Vec<FaceRow> = match read {
        FacesRead::Read(rows) => rows.into_values().filter(|row| row.face.as_deref().is_some_and(|f| !f.is_empty())).collect(),
        FacesRead::Absent => Vec::new(),
        FacesRead::Unreadable(why) => return CliAnswer::refuse(1, format!("fleet seat faces: the faces file did not read ({why})")),
    };
    rows.sort_by(|a, b| (a.set_at.as_deref().unwrap_or(""), a.name.as_deref().unwrap_or(""))
        .cmp(&(b.set_at.as_deref().unwrap_or(""), b.name.as_deref().unwrap_or(""))));
    let note = unchecked.map(|why| format!("names are as claimed, a seat renamed since shows its old one: {why}"));
    if flags.contains("--json") {
        let shown: Vec<Value> = rows.iter().map(|row| serde_json::to_value(row).unwrap_or(Value::Null)).collect();
        let mut answer = json_answer(&json!({"faces": shown}));
        answer.notes.extend(note);
        return answer;
    }
    if rows.is_empty() {
        return CliAnswer::out(0, vec!["no seat wears a face yet; a seat invents its own with `fleet seat face '<glyph>'`".into()]);
    }
    let or_q = |v: &Option<String>| v.as_deref().filter(|s| !s.is_empty()).unwrap_or("?").to_owned();
    let mut answer = CliAnswer::out(0, rows.iter().map(|row| {
        let session: String = or_q(&row.session).chars().take(8).collect();
        let rechosen = match row.rechosen_at.as_deref().filter(|s| !s.is_empty()) {
            Some(at) => format!("  re-chosen {at} from {}", or_q(&row.previous_face)),
            None => String::new(),
        };
        format!("{:<24} {:<20} planted {}  by {session}{rechosen}", or_q(&row.name), or_q(&row.face), or_q(&row.set_at))
    }).collect());
    answer.notes.extend(note);
    answer
}

const RESUME_TURN_USAGE: &str = "\
usage: fleet seat resume-turn --show TOKEN | --status [--json]
--show prints the words an agent was given to go on with, by their token; --status lists each agent's mode, last decision and count.
example: fleet seat resume-turn --status";
const RESUME_TURN_MOVED: [(&str, &str); 4] = [
    ("--nudge", "a seat is woken by a row addressed to it, through its beacon (`fab dispatch send` or `fleet chat post \
                 @<seat>`); a dead pane comes back with `fleet seat relaunch <seat>`"),
    ("--hook-json", "the SessionStart body fleetd binds answers a compaction (`fleet hooks status` names it)"),
    ("--deliver", "the typed resume after a compaction is cut: a seat that parks wakes on its beacon"),
    ("--alert", "the typed resume after a compaction is cut: a seat that parks wakes on its beacon"),
];

pub(super) fn resume_turn(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let usage = || CliAnswer::refuse(2, RESUME_TURN_USAGE.into());
    if asks_help(rest) {
        return usage();
    }
    if let Some((flag, text)) = RESUME_TURN_MOVED.iter().find(|(flag, _)| rest.iter().any(|w| w == flag)) {
        // A hook is fail-open: --hook-json says where its job went and never fails a session start.
        return CliAnswer::refuse(if *flag == "--hook-json" { 0 } else { 2 }, format!("fleet seat resume-turn {flag}: not in 0.1; {text}"));
    }
    let (mut show, mut status, mut as_json, mut i) = (None, false, false, 0);
    while i < rest.len() {
        match rest[i].as_str() {
            "--show" if show.is_none() && i + 1 < rest.len() => {
                show = Some(rest[i + 1].as_str());
                i += 1;
            }
            "--status" => status = true,
            "--json" => as_json = true,
            _ => return usage(),
        }
        i += 1;
    }
    let show = show.filter(|token| !token.is_empty());
    if show.is_some() == status {
        return usage();
    }
    let doc = match resume_state(&duty.global_dir) {
        Ok(doc) => doc,
        Err(why) => return CliAnswer::refuse(1, format!("fleet seat resume-turn: UNKNOWN: {why}")),
    };
    match show {
        Some(token) => show_directive(&doc, token),
        None => resume_status(&doc, as_json),
    }
}

fn resume_state(global_dir: &Path) -> Result<Map<String, Value>, String> {
    let path = global_dir.join(".state").join("resumeturn.json");
    let failed = |class: &str| format!("{} does not read ({class})", path.display());
    // The state reader fleetd's own files take: a final link or a non-regular file is refused, never followed.
    let bytes = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Map::new()),
        Err(err) => return Err(failed(match err.kind() {
            ErrorKind::IsADirectory => "IsADirectoryError",
            ErrorKind::InvalidInput if path.is_dir() => "IsADirectoryError",
            ErrorKind::NotADirectory => "NotADirectoryError",
            ErrorKind::PermissionDenied => "PermissionError",
            _ => "OSError",
        })),
    };
    let text = String::from_utf8(bytes).map_err(|_| failed("UnicodeDecodeError"))?;
    match serde_json::from_str(&text).map_err(|_| failed("JSONDecodeError"))? {
        Value::Object(doc) => Ok(doc),
        _ => Err(format!("{} is not a JSON object", path.display())),
    }
}

/// A JSON value as Python's `isinstance(v, (int, float))` reads it: a number, or a bool as 0 or 1.
fn py_number(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
        Value::Number(number) => number.as_f64(),
        _ => None,
    }
}

fn resume_status(doc: &Map<String, Value>, as_json: bool) -> CliAnswer {
    let mut rows: Vec<(&String, &Map<String, Value>)> = doc.iter().filter_map(|(key, entry)| Some((key, entry.as_object()?))).collect();
    rows.sort_by(|a, b| a.0.cmp(b.0));
    let field = |entry: &Map<String, Value>, name: &str| entry.get(name).cloned().unwrap_or(Value::Null);
    if as_json {
        let entries: Vec<Value> = rows.iter().map(|(key, entry)| json!({"key": key, "mode": field(entry, "mode"),
            "last_at": field(entry, "last_at"), "count": field(entry, "count")})).collect();
        return json_answer(&json!({"entries": entries}));
    }
    if rows.is_empty() {
        return CliAnswer::out(0, vec!["fleet seat resume-turn: no resume entries".into()]);
    }
    CliAnswer::out(0, rows.iter().map(|(key, entry)| {
        let mode = entry.get("mode").filter(|mode| truthy(mode)).map_or_else(|| "-".to_owned(), |mode| py_str(Some(mode)));
        let stamp = match entry.get("last_at").and_then(py_number) {
            Some(at) if (-62_135_596_800.0..253_402_300_800.0).contains(&at) => epoch_ts(at),
            Some(_) => "UNKNOWN".to_owned(),
            None => "-".to_owned(),
        };
        format!("{:<40} {mode:<12} {stamp}", clip(key, 40))
    }).collect())
}

fn show_directive(doc: &Map<String, Value>, token: &str) -> CliAnswer {
    let mut found: Vec<(&str, &Value)> = Vec::new();
    for entry in doc.values() {
        let Some(directive) = entry.get("directive").and_then(Value::as_object) else { continue };
        if directive.get("token").and_then(Value::as_str) != Some(token) {
            continue;
        }
        let text = match directive.get("text") {
            Some(Value::String(text)) => text.as_str(),
            Some(other) if truthy(other) => continue, // non-string truthy text cannot match a sha256 digest
            _ => "",
        };
        if directive.get("digest").and_then(Value::as_str) != Some(fleetd_infra::crypto::sha256_hex(text.as_bytes()).as_str()) {
            continue;
        }
        let expires = directive.get("expires_at").unwrap_or(&Value::Null);
        // Python's set: 4102444800 and 4102444800.0 (and True and 1) are one member.
        let same = |seen: &Value| match (py_number(seen), py_number(expires)) {
            (Some(a), Some(b)) => a == b,
            _ => seen == expires,
        };
        if !found.iter().any(|(seen_text, seen)| *seen_text == text && same(seen)) {
            found.push((text, expires));
        }
    }
    let [(text, expires)] = found[..] else {
        return CliAnswer::refuse(1, format!("fleet seat resume-turn: directive {token} is absent or ambiguous"));
    };
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let mut lines = Vec::new();
    let expiry = py_number(expires);
    if expiry.is_none_or(|at| now > at) {
        let age = match expiry {
            None => "an unknown time".to_owned(),
            Some(at) => match ((now - at) as i64).max(0) / 60 {
                minutes if minutes > 90 => format!("{}h{:02}m", minutes / 60, minutes % 60),
                minutes => format!("{minutes}m"),
            },
        };
        lines.push(format!("STALE: this directive expired {age} ago; it is history, so check the current state before acting on it"));
    }
    lines.push(text.to_owned());
    CliAnswer::out(0, lines)
}

const CHECK_USAGE: &str = "usage: fleet seat check [<seat>] [--json]   (with <seat>: each dot the /roster page draws for it; with no seat: one line per live seat showing only what is not green; exits 0 only when every dot is ok)";

pub(super) fn check(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let (words, flags) = match parse(rest, &["--json"]) {
        Scan::Help => return CliAnswer::refuse(2, CHECK_USAGE.into()),
        Scan::Unknown(flag) => return not_served_flag(&flag),
        Scan::Words(words, flags) => (words, flags),
    };
    if words.is_empty() {
        return check_all(duty, flags.contains("--json"));
    }
    let [seat] = &words[..] else { return CliAnswer::refuse(2, CHECK_USAGE.into()) };
    if seat.trim().is_empty() {
        return CliAnswer::refuse(2, CHECK_USAGE.into());
    }
    let Some(reader) = duty.seat_check_reader() else {
        return CliAnswer::refuse(1, "fleet seat check: no console roster reader is bound to this front's duty 2".into());
    };
    let mut doc = reader(seat);
    add_place(duty, &mut [&mut doc]);
    let green = doc.get("green").and_then(Value::as_bool) == Some(true)
        && doc.get("state").and_then(Value::as_str) == Some("ok");
    if flags.contains("--json") {
        let mut answer = json_answer(&doc);
        answer.rc = if green { 0 } else { 1 };
        return answer;
    }
    if doc.get("state").and_then(Value::as_str) != Some("ok") {
        let state = doc.get("state").and_then(Value::as_str).unwrap_or("unread");
        let why = doc.get("why").and_then(Value::as_str).unwrap_or("not read");
        return CliAnswer::refuse(3, format!("fleet seat check: {state}: {why}"));
    }
    let mut lines = Vec::new();
    let bad_n = doc.get("bad").and_then(Value::as_array).map_or(0, Vec::len);
    // Where it runs and since when it sleeps, for one on another computer.
    let row = &doc["row"];
    let away: Vec<String> = [row["machine"].as_str().map(|m| format!("on {m}")), row["asleep"].as_str().map(str::to_owned)].into_iter().flatten().collect();
    let seat_said = if away.is_empty() { seat.to_owned() } else { format!("{seat} ({})", away.join(", ")) };
    let dots = doc.get("dots").and_then(Value::as_array);
    let not_ok: Vec<(&str, &str)> = dots.map(|ds| ds.iter().filter_map(|d| {
        let key = d.get("key").and_then(Value::as_str).unwrap_or("");
        let color = d.get("dot").and_then(Value::as_str).unwrap_or("unknown");
        (color != "ok").then_some((key, color))
    }).collect()).unwrap_or_default();
    let head = if !green {
        format!("NOT ready - {bad_n} dot(s) not green")
    } else if not_ok.is_empty() {
        "green - every dot is ok".to_owned()
    } else {
        // The seat's own state, lowercased, is the reason a dot went uncounted: asleep, paused, walled.
        let reason = row.get("state").and_then(Value::as_str).map(|s| s.to_lowercase()).unwrap_or_else(|| "away".to_owned());
        let mut said = "green - nothing to do now".to_owned();
        let not_counted: Vec<&str> = not_ok.iter().filter(|(_, c)| *c != "unknown").map(|(k, _)| *k).collect();
        if !not_counted.is_empty() {
            let list = not_counted.iter().map(|k| format!("{k} ({reason})")).collect::<Vec<_>>().join(", ");
            said.push_str(&format!("; not counted: {list}"));
        }
        let not_known: Vec<&str> = not_ok.iter().filter(|(_, c)| *c == "unknown").map(|(k, _)| *k).collect();
        if !not_known.is_empty() {
            said.push_str(&format!("; not known: {}", not_known.join(", ")));
        }
        said
    };
    lines.push(format!("{seat_said}: {head}"));
    if let Some(dots) = doc.get("dots").and_then(Value::as_array) {
        for d in dots {
            lines.push(format!("  {:<14} {:<7} {}",
                d.get("key").and_then(Value::as_str).unwrap_or(""),
                d.get("dot").and_then(Value::as_str).unwrap_or("unknown"),
                d.get("reading").and_then(Value::as_str).unwrap_or("")));
        }
    }
    if let Some(bad) = doc.get("bad").and_then(Value::as_array) {
        for b in bad {
            let at = |i: usize| b.get(i).and_then(Value::as_str).unwrap_or("");
            lines.push(format!("  {:<14} {:<7} not green: {}", at(0), at(2), at(3)));
        }
    }
    CliAnswer::out(if green { 0 } else { 1 }, lines)
}

fn check_all(duty: &SeatsDuty, as_json: bool) -> CliAnswer {
    let Some(reader) = duty.seat_check_reader() else {
        return CliAnswer::refuse(1, "fleet seat check: no console roster reader is bound to this front's duty 2".into());
    };
    let all = reader("");
    let mut unread: Vec<(String, String, String)> = Vec::new();
    let docs: Vec<(Option<String>, Value)> = match all.get("state").and_then(Value::as_str) {
        Some("ok") if all.get("seats").and_then(Value::as_array).is_some() => all["seats"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|doc| {
                let name = doc.get("seat").and_then(Value::as_str).map(str::to_owned);
                (name, doc)
            })
            .collect(),
        Some("unknown") => {
            let names: Vec<String> = if let Some(dots_read) = duty.dots_reader() {
                match dots_read() {
                    Ok(rows) => rows
                        .into_iter()
                        .filter(|r| crate::seatdots::LIVE_SEAT_STATES.contains(&r.state.as_str()))
                        .map(|r| r.seat)
                        .collect(),
                    Err(why) => {
                        unread.push(("seats".to_owned(), "unread".to_owned(), why));
                        Vec::new()
                    }
                }
            } else {
                match duty.register().names() {
                    Ok(names) => names.into_iter().collect(),
                    Err(why) => {
                        unread.push(("seats".to_owned(), "unread".to_owned(), why.to_string()));
                        Vec::new()
                    }
                }
            };
            if names.is_empty() && unread.is_empty() {
                let why = all.get("why").and_then(Value::as_str).unwrap_or("not read");
                if !why.starts_with("no seat named") {
                    unread.push(("seats".to_owned(), "unknown".to_owned(), why.to_owned()));
                }
            }
            names
                .into_iter()
                .map(|name| {
                    let doc = reader(&name);
                    (Some(name), doc)
                })
                .collect()
        }
        other => {
            let state = other.unwrap_or("unread").to_owned();
            let why = all.get("why").and_then(Value::as_str).unwrap_or("not read").to_owned();
            unread.push(("seats".to_owned(), state, why));
            Vec::new()
        }
    };

    let mut docs = docs;
    add_place(duty, &mut docs.iter_mut().map(|(_, doc)| doc).collect::<Vec<_>>());
    let mut live: Vec<(String, String, bool, Vec<Value>)> = Vec::new();
    let mut moves: BTreeMap<String, String> = BTreeMap::new();
    for (asked, doc) in docs {
        if doc.get("state").and_then(Value::as_str) != Some("ok") {
            let name = asked
                .or_else(|| doc.get("seat").and_then(Value::as_str).map(str::to_owned))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "seats".to_owned());
            let state = doc.get("state").and_then(Value::as_str).unwrap_or("unread").to_owned();
            let why = doc.get("why").and_then(Value::as_str).unwrap_or("not read").to_owned();
            unread.push((name, state, why));
            continue;
        }
        let state = doc
            .get("row")
            .and_then(|r| r.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !state.is_empty() && !crate::seatdots::LIVE_SEAT_STATES.contains(&state) {
            continue;
        }
        let seat = doc
            .get("seat")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or(asked)
            .unwrap_or_default();
        if seat.is_empty() {
            unread.push(("seats".to_owned(), "unread".to_owned(), "missing seat name".to_owned()));
            continue;
        }
        let bad = doc.get("bad").and_then(Value::as_array).cloned().unwrap_or_default();
        let green = doc.get("green").and_then(Value::as_bool) == Some(true) && bad.is_empty();
        let place = doc["dots"].as_array().into_iter().flatten().find(|d| d["key"] == "place");
        if let Some(reading) = place.and_then(|d| d["reading"].as_str()) { moves.insert(seat.clone(), reading.to_owned()); }
        live.push((seat, state.to_owned(), green, bad));
    }
    live.sort_by(|a, b| a.0.cmp(&b.0));
    unread.sort_by(|a, b| a.0.cmp(&b.0));

    let not_green_seats = live.iter().filter(|(_, _, green, _)| !*green).count();
    let not_green_cells: usize = live.iter().map(|(_, _, _, bad)| bad.len()).sum();
    let has_unread = !unread.is_empty();
    let all_green = not_green_seats == 0 && !has_unread;
    let rc = if has_unread { 3 } else if all_green { 0 } else { 1 };

    if as_json {
        let seats: Vec<Value> = live
            .into_iter()
            .map(|(seat, state, green, bad)| {
                let mut row = json!({"seat": seat, "state": state, "green": green, "bad": bad});
                if let Some(place) = moves.get(&seat) { row["place"] = json!(place); }
                row
            })
            .collect();
        let unread_json: Vec<Value> = unread
            .into_iter()
            .map(|(seat, state, why)| json!({"seat": seat, "state": state, "why": why}))
            .collect();
        let doc = json!({
            "state": if has_unread && seats.is_empty() { "unread" } else { "ok" },
            "green": all_green,
            "live": seats.len(),
            "not_green_seats": not_green_seats,
            "not_green_cells": not_green_cells,
            "seats": seats,
            "unread": unread_json,
        });
        let mut answer = json_answer(&doc);
        answer.rc = rc;
        return answer;
    }

    if live.is_empty() && unread.is_empty() {
        return CliAnswer::out(0, vec!["no live seats".into()]);
    }
    let mut lines: Vec<String> = live
        .into_iter()
        .map(|(seat, _, green, bad)| {
            let note = moves.get(&seat).map(|n| format!(" | place: {n}")).unwrap_or_default();
            if green {
                format!("{seat:<24} green{note}")
            } else {
                let items: Vec<String> = bad
                    .iter()
                    .map(|b| {
                        let at = |i: usize| b.get(i).and_then(Value::as_str).unwrap_or("");
                        let (key, color, reading) = (at(0), at(2), at(3));
                        if reading.is_empty() {
                            format!("{key}({color})")
                        } else {
                            format!("{key}({color}): {reading}")
                        }
                    })
                    .collect();
                format!("{seat:<24} {}{note}", items.join(" | "))
            }
        })
        .collect();
    lines.extend(unread.into_iter().map(|(seat, _, why)| format!("{seat} unread: {why}")));
    CliAnswer::out(rc, lines)
}

fn add_place(duty: &SeatsDuty, docs: &mut [&mut Value]) {
    let mut listed: Option<Result<Vec<crate::host::Pane>, String>> = None;
    for doc in docs.iter_mut() {
        let at_work = doc["row"]["state"].as_str().is_some_and(|s| crate::seatdots::AT_WORK.contains(&s));
        let Some(seat) = doc["seat"].as_str().map(str::to_owned) else { continue };
        let Ok(Some(record)) = duty.register().get_map(&seat) else { continue };
        let Some(handle) = crate::healthtick::orca_handle(&record).filter(|_| !super::observations::is_remote_node(&record)) else { continue };
        let panes = listed.get_or_insert_with(|| super::resolve_host(duty, Some("orca"), "seat check").map_err(|e| e.to_string())
            .and_then(|host| host.list(None).map_err(|e| e.to_string())));
        let (color, reading) = match panes {
            Err(why) => ("unknown", format!("where its pane stands is not known: Orca's pane list did not answer ({why})")),
            Ok(panes) => {
                let stands = panes.iter().find(|p| p.handle == handle && p.alive && !p.orphaned).and_then(|p| p.cwd.as_deref());
                let Some((stands, belongs)) = stands.and_then(|s| Some((s, duty.pane_belongs_elsewhere(&seat, &record, s)?))) else { continue };
                let (color, when) = if at_work { ("warn", "restart") } else { ("ok", "start") };
                (color, format!("stands in {stands}, belongs in {belongs}; moves at its next {when}"))
            }
        };
        let Some(doc) = doc.as_object_mut() else { continue };
        if let Some(rows) = doc.entry("dots").or_insert_with(|| json!([])).as_array_mut() { rows.push(json!({"key": "place", "dot": color, "reading": reading})); }
    }
}

/// `fleet seat land-rate`'s usage.
const LAND_RATE_USAGE: &str = "usage: fleet seat land-rate <seat> [--json]   (the seat's land share over the last 12 hours; under land.seat_rate.read_first_below it asks for another family's read first; always exits 0)";

/// `fleet seat land-rate <seat> [--json]`: in one line the seat's land share over the window, and under the bar an
/// ask to have another model family read the tip first. The share is the console's (fleetd-console
/// land_share::seat_doc, the seat card's `lands`), reached through the front-bound reader as [`check`] reaches the
/// roster. It always exits 0: a nudge with a measure, never a block, so an unbound reader, an unread ledger or a
/// malformed call says why on stderr and still exits 0.
pub(super) fn land_rate(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let nudge = |note: String| CliAnswer { lines: Vec::new(), notes: vec![note], rc: 0 };
    let (words, flags) = match parse(rest, &["--json"]) {
        Scan::Help => return CliAnswer::refuse(2, LAND_RATE_USAGE.into()),
        Scan::Unknown(flag) => return nudge(format!("fleet seat land-rate: {flag} is not served here")),
        Scan::Words(words, flags) => (words, flags),
    };
    let [seat] = &words[..] else { return nudge(LAND_RATE_USAGE.into()) };
    let Some(reader) = duty.land_share_reader() else {
        return nudge("fleet seat land-rate: no console land share reader is bound to this front's duty 2".into());
    };
    let doc = reader(seat);
    if flags.contains("--json") {
        return json_answer(&doc);
    }
    let line = doc.get("line").and_then(Value::as_str).filter(|l| !l.is_empty());
    CliAnswer::out(0, line.map(str::to_owned).into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// `fleet seat land-rate` prints the bound reader's one line at exit 0, its doc under --json, and with no reader
    /// bound or a malformed call says why on stderr, still at exit 0: a nudge never blocks the land.
    #[test]
    fn land_rate_prints_the_bound_line_and_always_exits_0() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-seatreads-land-rate-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let duty = SeatsDuty::new(&root, &root, None);
        let got = land_rate(&duty, &["seat-a".to_owned()]);
        assert_eq!((got.rc, got.lines.len()), (0, 0), "{got:?}");
        assert!(got.notes[0].contains("no console land share reader"), "{got:?}");

        let under = "seat-a lands 12h: 1 of 4 (25%), under 50%: have another model family read this tip before it lands";
        let doc = json!({"state": "ok", "seat": "seat-a", "landed": 1, "decided": 4, "line": under});
        let duty = SeatsDuty::new(&root, &root, None);
        duty.bind_land_share(Arc::new(move |seat| { let mut d = doc.clone(); d["seat"] = json!(seat); d }));
        let got = land_rate(&duty, &["seat-a".to_owned()]);
        assert_eq!((got.rc, got.lines.clone()), (0, vec![under.to_owned()]), "{got:?}");
        let got = land_rate(&duty, &["seat-a".to_owned(), "--json".to_owned()]);
        assert_eq!(got.rc, 0, "{got:?}");
        assert!(got.lines.join("\n").contains("\"decided\": 4"), "{got:?}");
        let got = land_rate(&duty, &[]);
        assert_eq!((got.rc, got.lines.len()), (0, 0), "{got:?}");
        assert!(got.notes[0].starts_with("usage: fleet seat land-rate"), "{got:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `fleet seat check` went unanswered live: the roster reader is the console's, bound by the front.
    #[test]
    // danger: reached-people: the owner found seats standing in another project's group, and no command named them.
    fn seat_check_refuses_unbound_and_answers_the_bound_roster_doc() {
        struct OnePane;
        impl crate::host::PaneHost for OnePane {
            fn name(&self) -> &str { "orca" }
            fn present(&self) -> bool { true }
            fn list(&self, _: Option<f64>) -> Result<Vec<crate::host::Pane>, crate::host::HostError> {
                Ok(vec![crate::host::Pane { handle: "term-a".into(), cwd: Some("/p/other".into()), alive: true, ..Default::default() }])
            }
            fn start(&self, _: &crate::host::Start) -> Result<String, crate::host::HostError> { Ok("p".into()) }
            fn stop(&self, _: &str) -> Result<(), crate::host::HostError> { Ok(()) }
            fn tail(&self, _: &str, _: usize) -> Result<String, crate::host::HostError> { Ok(String::new()) }
            fn send(&self, _: &str, _: &str, _: bool) -> Result<(), crate::host::HostError> { Ok(()) }
        }
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-seatreads-check-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();

        let duty = SeatsDuty::new(&root, &root, None);
        let got = check(&duty, &["seat-a".to_owned()]);
        assert_eq!(got.rc, 1, "{got:?}");
        assert!(got.notes[0].contains("no console roster reader"), "{got:?}");

        let bad_doc = json!({
            "state": "ok", "seat": "seat-a",
            "row": {"seat": "seat-a"},
            "dots": [{"key": "beacon", "dot": "unknown", "reading": "no attendance row"}],
            "green": false,
            "bad": [["beacon", "beacon liveness", "unknown", "no attendance row"]],
        });
        let duty = SeatsDuty::new(&root, &root, None);
        duty.bind_seat_check(Arc::new(move |_| bad_doc.clone()));

        let got = check(&duty, &["seat-a".to_owned(), "--json".to_owned()]);
        assert_eq!(got.rc, 1, "{got:?}");
        let doc: Value = serde_json::from_str(&got.lines.join("\n")).unwrap();
        assert_eq!(doc["seat"], "seat-a");
        assert_eq!(doc["green"], false);

        let got = check(&duty, &["seat-a".to_owned()]);
        assert_eq!(got.rc, 1, "{got:?}");
        assert_eq!(got.lines[0], "seat-a: NOT ready - 1 dot(s) not green", "{got:?}");
        assert!(got.lines.iter().any(|l| l.contains("beacon") && l.contains("no attendance row")), "{got:?}");
        assert!(got.lines.iter().any(|l| l.contains("not green: no attendance row")), "{got:?}");

        let green_doc = json!({
            "state": "ok", "seat": "seat-a", "row": {"seat": "seat-a"},
            "dots": [{"key": "beacon", "dot": "ok", "reading": "live"}],
            "green": true, "bad": [],
        });
        let duty = SeatsDuty::new(&root, &root, None);
        duty.bind_seat_check(Arc::new(move |_| green_doc.clone()));
        let got = check(&duty, &["seat-a".to_owned()]);
        assert_eq!((got.rc, got.lines[0].as_str()), (0, "seat-a: green - every dot is ok"), "{got:?}");

        let asleep_doc = json!({
            "state": "ok", "seat": "seat-a",
            "row": {"seat": "seat-a", "state": "Asleep"},
            "dots": [{"key": "beacon", "dot": "bad", "reading": "no attendance row"}],
            "green": true, "bad": [],
        });
        let duty = SeatsDuty::new(&root, &root, None);
        duty.bind_seat_check(Arc::new(move |_| asleep_doc.clone()));
        let got = check(&duty, &["seat-a".to_owned()]);
        assert_eq!(got.rc, 0, "{got:?}");
        assert_eq!(got.lines[0], "seat-a: green - nothing to do now; not counted: beacon (asleep)", "{got:?}");

        let elsewhere_doc = json!({
            "state": "ok", "seat": "seat-a",
            "row": {"seat": "seat-a", "state": "On another computer", "machine": "avocado"},
            "dots": [
                {"key": "hooks", "dot": "unknown", "reading": "on another computer, and it does not say"},
                {"key": "rules", "dot": "unknown", "reading": "on another computer, and it does not say"},
                {"key": "skills", "dot": "unknown", "reading": "on another computer, and it does not say"},
                {"key": "lanes", "dot": "unknown", "reading": "on another computer, and it does not say"}
            ],
            "green": true, "bad": [],
        });
        let duty = SeatsDuty::new(&root, &root, None);
        duty.bind_seat_check(Arc::new(move |_| elsewhere_doc.clone()));
        let got = check(&duty, &["seat-a".to_owned()]);
        assert_eq!(got.rc, 0, "{got:?}");
        assert_eq!(got.lines[0], "seat-a (on avocado): green - nothing to do now; not known: hooks, rules, skills, lanes", "{got:?}");

        std::fs::write(root.join("settings.json"), r#"{"seats.pane_project_folders": ["p=/p/own"]}"#).unwrap();
        let mut duty = SeatsDuty::new(&root, &root, None);
        duty.host_fn = Some(Arc::new(|_| Ok(Box::new(OnePane) as Box<dyn crate::host::PaneHost>)));
        let Value::Object(mut record) = json!({"seat": "seat-a", "project": "p", "handle": "term-a"}) else { unreachable!() };
        crate::record::put_map(&duty.register(), "seat-a", &mut record).unwrap();
        let at = |state: &str| json!({"state": "ok", "seat": "seat-a", "row": {"seat": "seat-a", "state": state}, "dots": [], "green": true, "bad": []});
        let doc = Arc::new(std::sync::Mutex::new(at("Working")));
        let read = doc.clone();
        duty.bind_seat_check(Arc::new(move |_| read.lock().unwrap().clone()));
        let got = check(&duty, &["seat-a".to_owned()]);
        assert_eq!(got.rc, 0, "{got:?}");
        assert!(got.lines.iter().any(|l| l.contains("place") && l.ends_with("stands in /p/other, belongs in /p/own; moves at its next restart")), "{got:?}");
        *doc.lock().unwrap() = at("Paused");
        let got = check(&duty, &["seat-a".to_owned()]);
        assert_eq!(got.rc, 0, "{got:?}");
        assert!(got.lines.iter().any(|l| l.ends_with("stands in /p/other, belongs in /p/own; moves at its next start")), "{got:?}");

        let unread = json!({"state": "unknown", "why": "no seat named ghost: a record, a roster row, a process or a pane would answer"});
        let duty = SeatsDuty::new(&root, &root, None);
        duty.bind_seat_check(Arc::new(move |_| unread.clone()));
        let got = check(&duty, &["ghost".to_owned()]);
        assert_eq!((got.rc, got.notes[0].as_str()), (3, "fleet seat check: unknown: no seat named ghost: a record, a roster row, a process or a pane would answer"), "{got:?}");

        // usage refusals: extra positional args, and a flag the verb does not take.
        let got = check(&duty, &["a".to_owned(), "b".to_owned()]);
        assert_eq!((got.rc, got.notes[0].starts_with("usage: fleet seat check [<seat>] [--json]")), (2, true), "{got:?}");
        let got = check(&duty, &["--bogus".to_owned()]);
        assert_eq!((got.rc, got.notes[0].as_str()), (2, "--bogus is not served here"), "{got:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn faces_uses_faces_state_dir_when_global_dir_already_ends_in_dot_state() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-seatreads-faces-{}-{nanos}", std::process::id()));
        let state = root.join(".state");
        std::fs::create_dir_all(&state).unwrap();
        let faces_path = crate::identity::path_for(&state);
        std::fs::write(
            &faces_path,
            serde_json::json!({
                "key-1": {
                    "name": "seat-a",
                    "face": "owl",
                    "set_at": "2026-12-10T00:00:00Z",
                    "session": "sess12345678"
                }
            })
            .to_string(),
        )
        .unwrap();

        let duty_dot_state = SeatsDuty::new(&state, &state, None);
        let got = faces(&duty_dot_state, &["--json".to_owned()]);
        assert_eq!(got.rc, 0, "{got:?}");
        let doc: Value = serde_json::from_str(&got.lines.join("\n")).unwrap();
        assert_eq!(doc["faces"].as_array().map(Vec::len), Some(1), "{doc}");
        assert_eq!(doc["faces"][0]["name"], "seat-a");
        assert_eq!(doc["faces"][0]["face"], "owl");

        let duty_parent = SeatsDuty::new(&root, &root, None);
        let got_parent = faces(&duty_parent, &["--json".to_owned()]);
        assert_eq!(got_parent.rc, 0, "{got_parent:?}");
        assert_eq!(got_parent.lines, got.lines);

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod help_says_what_each_answers {
    use super::*;

    /// The help keeps its first line, says in a sentence what the call does and shows one that can be typed.
    #[test]
    fn help_of_availability_and_resume_turn_says_what_each_answers() {
        for (page, first, example) in [
            (AVAILABILITY_USAGE, "usage: fleet seat availability <seat> [--json]", "example: fleet seat availability "),
            (RESUME_TURN_USAGE, "usage: fleet seat resume-turn --show TOKEN | --status [--json]", "example: fleet seat resume-turn --status"),
        ] {
            assert_eq!(page.lines().next(), Some(first));
            assert!(page.lines().any(|l| l.trim_start().starts_with(example)), "no line {example:?} in: {page}");
            assert!(page.lines().skip(1).any(|l| l.trim_end().ends_with('.') && l.split_whitespace().count() > 6), "no sentence in: {page}");
        }
    }
}
