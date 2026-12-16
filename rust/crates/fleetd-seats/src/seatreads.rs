//! Three small reads of `fleet seat` gen3 serves and gen5 did not (sweep 12-08, beside `fleet seat show`). Nothing here
//! writes.
//!
//! - **`availability <seat> [--json]`** (gen3 `fleetd/seats/seatwords.py:564-581`): the one state verdict (`fleet seat
//!   state`, `named_seat_facts`) crossed with the seat's rest record ([`lifecycle::read_rest`]): RESTING until T, else
//!   the verdict; an unreadable rest record is named on its own line, never omitted.
//! - **`faces [--json]`** (gen3 `fleetd/seats/verbs.py:491-509` over `fleetd/face.py:136-141` `rows`): every claimed face,
//!   oldest planting first, read through [`SeatsDuty::faces_now`].
//! - **`resume-turn --show TOKEN | --status [--json]`** (gen3 `fleetd/seats/seatwords.py:483-546`): the resume state
//!   fleetd's PreCompact and SessionStart bodies keep (`<global>/.state/resumeturn.json`, the file
//!   `fleetd-hooks` powercompact writes under its lock): one directive whose sha256 still matches its text, marked STALE
//!   with its age once expired, or each entry's last decision. A state file that does not read is UNKNOWN, never empty.
//!   A non-string `mode` prints as JSON spells it where gen3 printed Python's `str` (only a list or object differ).

use super::{asks_help, json_answer, named_seat_facts, not_served_flag, parse, refuse_lines, Scan, SeatsDuty};
use crate::identity::{FaceRow, FacesRead};
use crate::lifecycle::{self, RestReading};
use crate::pytext::{clip, epoch_ts, py_str, truthy};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::io::ErrorKind;
use std::path::Path;

/// gen3 `seatwords.py:579` `availability`'s usage.
const AVAILABILITY_USAGE: &str = "usage: fleet seat availability <seat> [--json]";
/// gen3 `verbs.py:475` `FACES_USAGE` (two lines).
const FACES_USAGE: &str = "usage: fleet seat faces [--json]\nEvery claimed face: seat, face, when planted, and the session that planted it.";

/// `fleet seat availability <seat> [--json]` (gen3 `seatwords.py:564-581`): whether the seat can hold work now. The verdict
/// is `fleet seat state`'s own (`named_seat_facts`); the rest record is [`lifecycle::read_rest`], the reader every rest
/// consumer uses.
pub(super) fn availability(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let (words, flags) = match parse(rest, &["--json"]) {
        Scan::Help => return CliAnswer::refuse(2, AVAILABILITY_USAGE.into()),
        Scan::Unknown(flag) => return not_served_flag(&flag),
        Scan::Words(words, flags) => (words, flags),
    };
    let [seat] = &words[..] else { return CliAnswer::refuse(2, AVAILABILITY_USAGE.into()) };
    let verdict = match duty.resolve_record(&duty.register(), seat) {
        Ok(Some((bound, record))) => named_seat_facts(duty, seat, &bound, &record).classify(),
        Ok(None) => return CliAnswer::refuse(1, format!("fleet seat availability: no seat named {seat}")),
        Err(err) => return CliAnswer::refuse(1, format!("fleet seat availability: the register did not read: {err}")),
    };
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let (resting, why) = match lifecycle::read_rest(&duty.global_dir, seat) {
        RestReading::Read(Some(rec)) if !crate::wake::rest::over(&rec, now) => (Some(crate::wake::rest::phrase(&rec)), None),
        RestReading::Read(_) => (None, None),
        RestReading::Unreadable(why) => (None, Some(why)),
    };
    let availability = if resting.is_some() { "RESTING" } else { verdict.state };
    if flags.contains("--json") {
        return json_answer(&json!({"seat": seat, "availability": availability, "state": verdict.state, "reason": verdict.reason,
            "rest": resting, "rest_unreadable": why}));
    }
    let mut lines = vec![format!("{seat}: {availability} \u{2014} {}", resting.as_deref().unwrap_or(&verdict.reason))];
    lines.extend(why.map(|why| format!("  rest record: UNKNOWN ({why})")));
    CliAnswer::out(0, lines)
}

/// `fleet seat faces [--json]` (gen3 `verbs.py:491-509`): every claimed face (a row with a non-empty face), sorted by when it
/// was planted, then by name (`face.py:136-141` `rows`), read through [`crate::identity::faces_read`]. A missing file is nobody;
/// a broken one refuses rather than print a partial roster. Each face is listed under the name its key's seat has now
/// ([`SeatsDuty::faces_now`]), where gen3 printed the name of the day it was claimed.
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
        return CliAnswer::out(0, vec!["no seat wears a face yet; a seat invents its own with `fleet seat face <glyph>`".into()]);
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

/// gen3 `seatwords.py:105` `RESUME_TURN_USAGE`.
const RESUME_TURN_USAGE: &str = "usage: fleet seat resume-turn --show TOKEN | --status [--json]";
/// gen3 `seatwords.py:97-104` `RESUME_TURN_MOVED`, in its order: the first of these anywhere in the words answers.
const RESUME_TURN_MOVED: [(&str, &str); 4] = [
    ("--nudge", "a seat is woken by a row addressed to it, through its beacon (`fab dispatch send` or `fleet chat post \
                 @<seat>`); a dead pane comes back with `fleet seat relaunch <seat>`"),
    ("--hook-json", "the SessionStart body fleetd binds answers a compaction (`fleet hooks status` names it)"),
    ("--deliver", "the typed resume after a compaction is cut: a seat that parks wakes on its beacon"),
    ("--alert", "the typed resume after a compaction is cut: a seat that parks wakes on its beacon"),
];

/// `fleet seat resume-turn --show TOKEN | --status [--json]` (gen3 `seatwords.py:496-546`). `--show`: the one directive
/// with that token whose digest is the sha256 of its text, with a STALE line first once its expiry has passed (or names
/// no time). `--status`: each entry's mode, last decision and count. The other gen3 spellings name what does their job.
pub(super) fn resume_turn(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let usage = || CliAnswer::refuse(2, RESUME_TURN_USAGE.into());
    if asks_help(rest) {
        return usage();
    }
    if let Some((flag, text)) = RESUME_TURN_MOVED.iter().find(|(flag, _)| rest.iter().any(|w| w == flag)) {
        // A hook is fail-open: --hook-json says where its job went and never fails a session start.
        return CliAnswer::refuse(if *flag == "--hook-json" { 0 } else { 2 }, format!("fleet seat resume-turn {flag}: not in 0.1; {text}"));
    }
    // gen3 `parse(valued=("--show",), flags=("--status", "--json"))`: a positional, an unknown flag, a --show with no value
    // or given twice, and neither or both of --show and --status, each answer the usage.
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

/// gen3 `_resume_state`: the resume state as an object; a missing file is no entries, anything else that does not read
/// names the file and Python's exception class.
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

/// gen3's `--status`: every entry that is an object, by key; `-` where gen3 prints it.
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
        // gmtime's own range, years 1-9999; past it gen3 raised, so the stamp is UNKNOWN rather than a guessed year.
        let stamp = match entry.get("last_at").and_then(py_number) {
            Some(at) if (-62_135_596_800.0..253_402_300_800.0).contains(&at) => epoch_ts(at),
            Some(_) => "UNKNOWN".to_owned(),
            None => "-".to_owned(),
        };
        format!("{:<40} {mode:<12} {stamp}", clip(key, 40))
    }).collect())
}

/// gen3's `--show TOKEN`: the distinct (text, expiry) pairs whose token matches and whose digest is the sha256 of the text;
/// exactly one prints, anything else is absent or ambiguous, exit 1.
fn show_directive(doc: &Map<String, Value>, token: &str) -> CliAnswer {
    let mut found: Vec<(&str, &Value)> = Vec::new();
    for entry in doc.values() {
        let Some(directive) = entry.get("directive").and_then(Value::as_object) else { continue };
        if directive.get("token").and_then(Value::as_str) != Some(token) {
            continue;
        }
        let text = match directive.get("text") {
            Some(Value::String(text)) => text.as_str(),
            Some(other) if truthy(other) => continue, // gen3's `.encode` raises on a text that is not one: it never matches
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

/// gen3 `fleetd/seats/doctor.py:1096` `CHECK_USAGE`.
const CHECK_USAGE: &str = "usage: fleet seat check <seat> [--json]   (each dot the /roster page draws for the seat, with its reason; exits 0 only when every dot is ok)";

/// `fleet seat check <seat> [--json]` (gen3 `doctor.py` `check_verb`, 1096-1127): the seat's dots, each with its reason,
/// from the console roster's own read — [`SeatsDuty::seat_check_reader`], the front-bound [`crate::duty::SeatCheckFn`]
/// over fleetd-console's `/roster` page data (`{"state","seat","row","dots","green","bad"}`). Exits 0 only when every
/// dot is green; any red, amber or grey names itself and its reason on its own line. An unbound reader refuses naming
/// it (the `seat learn` shape), never route_no_answer.
pub(super) fn check(duty: &SeatsDuty, rest: &[String]) -> CliAnswer {
    let (words, flags) = match parse(rest, &["--json"]) {
        Scan::Help => return CliAnswer::refuse(2, CHECK_USAGE.into()),
        Scan::Unknown(flag) => return not_served_flag(&flag),
        Scan::Words(words, flags) => (words, flags),
    };
    let [seat] = &words[..] else { return CliAnswer::refuse(2, CHECK_USAGE.into()) };
    let Some(reader) = duty.seat_check_reader() else {
        return CliAnswer::refuse(1, "fleet seat check: no console roster reader is bound to this front's duty 2".into());
    };
    let doc = reader(seat);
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
    lines.push(format!("{seat}: {}", if green {
        "green - every dot is ok".to_owned()
    } else {
        format!("NOT ready - {bad_n} dot(s) not green")
    }));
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
            let key = at(0);
            let label = if matches!(key, "autofold" | "can_work" | "code_mode" | "last_turn") { at(1) } else { "not green" };
            lines.push(format!("  {key:<14} {:<7} {label}: {}", at(2), at(3)));
        }
    }
    CliAnswer::out(if green { 0 } else { 1 }, lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// `fleet seat check` went unanswered live (hooks-unanswered.jsonl, route_no_answer from a peer seat, 12-15
    /// 02:43Z): the roster reader is the console's, bound by the front. Unbound the verb refuses naming the missing
    /// reader; bound it answers gen3 `check_verb`'s doc — `--json` the doc at rc 0/1, text the head, one line per dot and
    /// per not-green column.
    #[test]
    fn seat_check_refuses_unbound_and_answers_the_bound_roster_doc() {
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

        // A seat the roster did not answer refuses gen3's way: exit 3 naming the state and why.
        let unread = json!({"state": "unknown", "why": "no seat named ghost: a record, a roster row, a process or a pane would answer"});
        let duty = SeatsDuty::new(&root, &root, None);
        duty.bind_seat_check(Arc::new(move |_| unread.clone()));
        let got = check(&duty, &["ghost".to_owned()]);
        assert_eq!((got.rc, got.notes[0].as_str()), (3, "fleet seat check: unknown: no seat named ghost: a record, a roster row, a process or a pane would answer"), "{got:?}");

        // gen3's usage refusals: no seat, and a flag the verb does not take.
        let got = check(&duty, &[]);
        assert_eq!((got.rc, got.notes[0].starts_with("usage: fleet seat check <seat> [--json]")), (2, true), "{got:?}");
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
