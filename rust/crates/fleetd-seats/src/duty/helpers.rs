//! State: `<global>/.state/helpers/<seat>.<name>.json` (one JSON record per helper), read and rewritten under its lock
//! (`<path>.lock`); the declaration lives on the seat record's `helpers` field, edited inside the seat's custody fence.
//! `done` acks a row AS THE SEAT through the front-bound `HelperAckFn` (fleetd-chat's ack op), or leaves it open for the
//! lead with `--open`.

use super::*;
use crate::foldswitch;
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: fleet seat helper add <seat> <name> --brief FILE [--model M] [--owns inbox]
       fleet seat helper list [<seat>] | drop <seat> <name> | brief <seat> <name> | status <seat> <name>
       fleet seat helper claim|beat|release <seat> <name> | take <seat> <name> <row> | done <seat> <name> <row> [--open | --sha SHA | --task TASK | --reply REPLY]
       fleet seat helper handover <seat> <name> [--why WHY]";
const FIELD: &str = "helpers";
const K_MODEL: &str = "helpers.model";
const K_GRACE: &str = "helpers.handover_grace_s";
const K_BEAT_STALE: &str = "helpers.beat_stale_s";
const OWNS: [&str; 1] = ["inbox"];
const HISTORY_MAX: usize = 50;
const BRIEF_MAX: u64 = 200_000;

/// The chat ack seam `helper done` uses: `(row, seat, session, note, evidence) -> Ok(()) | Err(why)`. Bound by the front
/// (fleetd-chat sits above this crate); unbound, `done` without `--open` refuses naming the missing seam.
pub type HelperAckFn = Arc<dyn Fn(&str, &str, Option<&str>, Option<&str>, &[(String, String)]) -> Result<(), String> + Send + Sync>;

fn stamp(now: f64) -> String { record::epoch_ts(now).unwrap_or_default() }

fn epoch_ts(stamp: Option<&Value>) -> Option<f64> {
    stamp?.as_str().and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc).map(|t| t.as_unix_f64())
}

fn label(seat: &str, name: &str) -> String { format!("{name} for {seat}") }

pub(super) fn seat_of(name: &str) -> &str {
    name.strip_suffix(foldswitch::KEEPER_SUFFIX).unwrap_or(name)
}

fn state_dir(global: &Path) -> PathBuf {
    global.join(".state").join("helpers")
}

fn state_path(global: &Path, seat: &str, name: &str) -> PathBuf { state_dir(global).join(format!("{seat}.{name}.json")) }

fn declared(record: &Map<String, Value>) -> Vec<Value> {
    record.get(FIELD).and_then(Value::as_array).map(|a| a.iter().filter(|h| h.get("name").and_then(Value::as_str).is_some()).cloned().collect()).unwrap_or_default()
}

fn find(record: &Map<String, Value>, name: &str) -> Option<Value> {
    declared(record).into_iter().find(|h| h.get("name").and_then(Value::as_str) == Some(name))
}

fn read_state(global: &Path, seat: &str, name: &str) -> Result<Map<String, Value>, String> {
    let path = state_path(global, seat, name);
    let unread = |why: String| format!("{}'s state {} did not read ({why}); nothing was changed", label(seat, name), path.display());
    match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| unread(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(unread(e.to_string())),
    }
}

fn locked<T>(global: &Path, seat: &str, name: &str, f: impl FnOnce(&mut Map<String, Value>) -> T) -> Result<(Map<String, Value>, T), String> {
    let path = state_path(global, seat, name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("helper {seat}.{name} lock: {e}"))?;
    }
    let lock = PathBuf::from(format!("{}.lock", path.display()));
    let _guard = fleetd_infra::fs::LockGuard::exclusive_until(&lock, std::time::Instant::now() + std::time::Duration::from_secs(10), std::time::Duration::from_millis(10))
        .map_err(|e| format!("helper {seat}.{name} lock: {e}"))?;
    let mut doc = read_state(global, seat, name)?;
    let before = doc.clone();
    doc.entry("seat".to_owned()).or_insert_with(|| json!(seat));
    doc.entry("name".to_owned()).or_insert_with(|| json!(name));
    doc.entry("open".to_owned()).or_insert_with(|| json!([]));
    doc.entry("in_flight".to_owned()).or_insert_with(|| json!({}));
    doc.entry("history".to_owned()).or_insert_with(|| json!([]));
    let out = f(&mut doc);
    if doc != before {
        let text = format!("{}\n", fleetd_infra::pyjson::dumps_value(&Value::Object(doc.clone()), Some(1), true));
        fleetd_infra::fs::replace_atomic(&path, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("helper {seat}.{name} write: {e}"))?;
    }
    Ok((doc, out))
}

fn note(doc: &mut Map<String, Value>, now: f64, what: &str) {
    let mut hist: Vec<Value> = doc.get("history").and_then(Value::as_array).cloned().unwrap_or_default();
    if hist.len() >= HISTORY_MAX {
        hist.drain(..hist.len() - (HISTORY_MAX - 1));
    }
    hist.push(json!(format!("{} {}", stamp(now), what)));
    doc.insert("history".into(), json!(hist));
}

fn instant(global: &Path, doc: &Map<String, Value>) -> (Option<f64>, Option<String>) {
    let seat = doc.get("seat").and_then(Value::as_str).unwrap_or("");
    let Some(owner) = doc.get("owner_session").and_then(Value::as_str).filter(|o| !o.is_empty()) else { return (None, None) };
    if let Some(cut) = foldswitch::keeper_of(global, seat, owner) {
        let lead = cut.get("lead_session").and_then(Value::as_str).unwrap_or("");
        return (Some(epoch_ts(cut.get("started")).unwrap_or(0.0)), Some(format!("the seat was recut: the lead now runs session {lead}")));
    }
    if let Some(asked) = doc.get("handover").filter(|v| v.is_object()) {
        if asked.get("session").and_then(Value::as_str) == Some(owner) {
            let why = asked.get("why").and_then(Value::as_str).filter(|w| !w.is_empty()).unwrap_or("a handover was asked").to_owned();
            return (Some(asked.get("at").and_then(Value::as_f64).unwrap_or(0.0)), Some(why));
        }
    }
    (None, None)
}

fn hand_over_text(seat: &str, name: &str, why: &str) -> String {
    format!("HAND OVER: {why} ({}). Take no new row: finish the one you are on with `fleet seat helper done {seat} {name} <row>`, then run `fleet seat helper release {seat} {name}` and end your turn. The next the helper continues from your cursor.", label(seat, name))
}

fn owner_or_refuse(doc: &Map<String, Value>, session: &str) -> Result<(), String> {
    let owner = doc.get("owner_session").and_then(Value::as_str);
    if owner != Some(session) {
        return Err(format!("this session ({session}) does not own {} (owner: {}); `fleet seat helper claim` first",
            label(doc.get("seat").and_then(Value::as_str).unwrap_or(""), doc.get("name").and_then(Value::as_str).unwrap_or("")),
            owner.unwrap_or("none")));
    }
    Ok(())
}

fn in_flight_rows(doc: &Map<String, Value>) -> Vec<(String, Option<String>)> {
    doc.get("in_flight").and_then(Value::as_object).map(|m| m.iter().map(|(k, v)| (k.clone(), v.get("session").and_then(Value::as_str).map(str::to_owned))).collect()).unwrap_or_default()
}

fn open_rows(doc: &Map<String, Value>) -> Vec<String> {
    doc.get("open").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default()
}

fn claim(global: &Path, seat: &str, name: &str, session: &str, now: f64, grace: f64) -> Result<Vec<String>, String> {
    if session.is_empty() {
        return Err("a claim needs the caller's session (CLAUDE_CODE_SESSION_ID)".to_owned());
    }
    if foldswitch::keeper_of(global, seat, session).is_some() {
        return Err(format!("this session is the keeper of {seat}; a the helper runs under the lead"));
    }
    let result = locked(global, seat, name, |doc| -> Result<Vec<String>, String> {
        let owner = doc.get("owner_session").and_then(Value::as_str).filter(|o| !o.is_empty()).map(str::to_owned);
        let mut lines = Vec::new();
        if let Some(owner) = owner.filter(|o| o != session) {
            let (at, why) = instant(global, doc);
            let Some(at) = at else {
                return Err(format!("{} is owned by session {owner} (since {}) and no handover was asked: one the helper at a time. `fleet seat helper handover {seat} {name}` asks it to hand over.",
                    label(seat, name), doc.get("owner_since").and_then(Value::as_str).unwrap_or("unrecorded")));
            };
            let why = why.unwrap_or_else(|| "a handover was asked".to_owned());
            let flying: Vec<String> = in_flight_rows(doc).into_iter().filter(|(_, s)| s.as_deref() == Some(owner.as_str())).map(|(r, _)| r).collect();
            let waited = now - at;
            if !flying.is_empty() && waited < grace {
                let mut sorted = flying.clone();
                sorted.sort();
                return Err(format!("wait {} s: the old the helper (session {owner}) is finishing row(s) {} after the instant ({why}); claim again after it releases or at the grace's end",
                    (grace - waited) as i64 + 1, sorted.join(", ")));
            }
            if !flying.is_empty() {
                let mut retake: Vec<String> = doc.get("retake").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default();
                for r in &flying { if !retake.contains(r) { retake.push(r.clone()); } }
                retake.sort();
                if let Some(Value::Object(map)) = doc.get_mut("in_flight") {
                    for r in &flying { map.remove(r); }
                }
                doc.insert("retake".into(), json!(retake));
                lines.push(format!("retake: {} (the old the helper did not finish them within {} s; handle each once more)", retake.join(", "), grace));
            }
            let mut released = doc.get("released").and_then(Value::as_array).cloned().unwrap_or_default();
            released.push(json!({"session": owner, "at": stamp(now), "by": "claim after the instant"}));
            doc.insert("released".into(), json!(released));
            note(doc, now, &format!("claim moved it from {owner} to {session} ({why})"));
        } else if doc.get("owner_session").and_then(Value::as_str).filter(|o| !o.is_empty()).is_none() {
            note(doc, now, &format!("claimed by {session}"));
        }
        let since = if doc.get("owner_session").and_then(Value::as_str) == Some(session) {
            doc.get("owner_since").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| stamp(now))
        } else { stamp(now) };
        doc.insert("owner_session".into(), json!(session));
        doc.insert("owner_since".into(), json!(since));
        doc.insert("beat".into(), json!(now));
        doc.insert("handover".into(), Value::Null);
        let mut out = vec![
            format!("{}: owned by this session ({session}) from {since}", label(seat, name)),
            format!("cursor: {} (rows handled {})", doc.get("cursor").and_then(Value::as_str).unwrap_or("none"), doc.get("handled").and_then(Value::as_i64).unwrap_or(0)),
            format!("open, left for the lead, never take: {}", if open_rows(doc).is_empty() { "none".to_owned() } else { open_rows(doc).join(", ") }),
        ];
        out.append(&mut lines);
        Ok(out)
    });
    match result {
        Ok((_doc, inner)) => inner,
        Err(e) => Err(e),
    }
}

fn beat(global: &Path, seat: &str, name: &str, session: &str, now: f64) -> Result<String, String> {
    let (_doc, out) = locked(global, seat, name, |doc| -> Result<String, String> {
        owner_or_refuse(doc, session)?;
        doc.insert("beat".into(), json!(now));
        let (at, why) = instant(global, doc);
        Ok(match (at, why) { (Some(_), Some(why)) => hand_over_text(seat, name, &why), _ => format!("ok: {} owns the inbox; cursor {}", label(seat, name), doc.get("cursor").and_then(Value::as_str).unwrap_or("none")) })
    })?;
    out
}

fn take(global: &Path, seat: &str, name: &str, session: &str, row: &str, now: f64) -> Result<String, String> {
    let (_doc, out) = locked(global, seat, name, |doc| -> Result<String, String> {
        owner_or_refuse(doc, session)?;
        if let (Some(_at), Some(why)) = instant(global, doc) {
            return Err(hand_over_text(seat, name, &why));
        }
        if open_rows(doc).iter().any(|r| r == row) {
            return Err(format!("{row} is open for the lead: leave it"));
        }
        if let Some(Value::Object(m)) = doc.get_mut("in_flight") { m.insert(row.to_owned(), json!({"session": session, "at": now})); }
        doc.insert("beat".into(), json!(now));
        Ok(format!("taken: {row}"))
    })?;
    out
}

type Acks = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

#[allow(clippy::too_many_arguments)]
fn done(global: &Path, seat: &str, name: &str, session: &str, row: &str, now: f64, leave_open: bool, ack: Option<&Acks>) -> Result<String, String> {
    let (_doc, out) = locked(global, seat, name, |doc| -> Result<String, String> {
        let mine = doc.get("in_flight").and_then(|m| m.get(row)).and_then(|v| v.get("session")).and_then(Value::as_str) == Some(session);
        if doc.get("owner_session").and_then(Value::as_str) != Some(session) && !mine {
            return Err(format!("this session ({session}) neither owns {} nor took row {row}", label(seat, name)));
        }
        if !mine {
            let (at, why) = instant(global, doc);
            let extra = match (at, why) { (Some(_), Some(why)) => format!(" - and after the instant you take nothing: {}", hand_over_text(seat, name, &why)), _ => String::new() };
            return Err(format!("row {row} was not taken by this session: `take` it first{extra}"));
        }
        if leave_open {
            let mut open = open_rows(doc);
            if !open.iter().any(|r| r == row) { open.push(row.to_owned()); }
            doc.insert("open".into(), json!(open));
        } else if let Some(ack) = ack {
            ack(row).map_err(|why| format!("row {row} was not acked: {why}"))?;
        }
        if let Some(Value::Object(map)) = doc.get_mut("in_flight") { map.remove(row); }
        let retake: Vec<String> = doc.get("retake").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).filter(|r| r != row).collect()).unwrap_or_default();
        doc.insert("retake".into(), json!(retake));
        doc.insert("cursor".into(), json!(row));
        doc.insert("handled".into(), json!(doc.get("handled").and_then(Value::as_i64).unwrap_or(0) + 1));
        let mut log: Vec<Value> = doc.get("log").and_then(Value::as_array).cloned().unwrap_or_default();
        log.push(json!([row, session, if leave_open { "open" } else { "done" }, stamp(now)]));
        if log.len() > 500 { log.drain(..log.len() - 500); }
        doc.insert("log".into(), json!(log));
        let tail = if doc.get("owner_session").and_then(Value::as_str) == Some(session) {
            match instant(global, doc) { (Some(_), Some(why)) => format!(" {}", hand_over_text(seat, name, &why)), _ => String::new() }
        } else { String::new() };
        Ok(format!("{} {row}{tail}", if leave_open { "left open:" } else { "done:" }))
    })?;
    out
}

fn release(global: &Path, seat: &str, name: &str, session: &str, now: f64) -> Result<String, String> {
    let (_doc, out) = locked(global, seat, name, |doc| -> Result<String, String> {
        if doc.get("owner_session").and_then(Value::as_str) != Some(session) {
            return Ok(format!("nothing to release: this session ({session}) does not own {} (owner: {})", label(seat, name), doc.get("owner_session").and_then(Value::as_str).unwrap_or("none")));
        }
        let mut flying: Vec<String> = in_flight_rows(doc).into_iter().filter(|(_, s)| s.as_deref() == Some(session)).map(|(r, _)| r).collect();
        flying.sort();
        if !flying.is_empty() {
            return Err(format!("finish your in-flight row(s) {} before release; a new claim must wait for that work or the handover grace", flying.join(", ")));
        }
        let mut released = doc.get("released").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut all_fly: Vec<String> = in_flight_rows(doc).into_iter().map(|(r, _)| r).collect(); all_fly.sort();
        released.push(json!({"session": session, "at": stamp(now), "cursor": doc.get("cursor").cloned().unwrap_or(Value::Null), "in_flight": all_fly}));
        doc.insert("released".into(), json!(released));
        let cursor = doc.get("cursor").and_then(Value::as_str).unwrap_or("none").to_owned();
        doc.insert("owner_session".into(), Value::Null);
        doc.insert("owner_since".into(), Value::Null);
        doc.insert("handover".into(), Value::Null);
        note(doc, now, &format!("released by {session} at cursor {cursor}"));
        let open = open_rows(doc);
        Ok(format!("released {} at cursor {cursor}; open for the lead: {}", label(seat, name), if open.is_empty() { "none".to_owned() } else { open.join(", ") }))
    })?;
    out
}

fn ask_handover(global: &Path, seat: &str, name: &str, now: f64, why: &str) -> Result<String, String> {
    let (_doc, out) = locked(global, seat, name, |doc| -> Result<String, String> {
        let Some(owner) = doc.get("owner_session").and_then(Value::as_str).filter(|o| !o.is_empty()).map(str::to_owned) else {
            return Ok(format!("no session owns {}; the next claim takes it", label(seat, name)));
        };
        doc.insert("handover".into(), json!({"session": owner, "at": now, "why": why}));
        note(doc, now, &format!("handover asked of {owner}: {why}"));
        Ok(format!("asked: {} (session {owner}) hands over at its next beat or row", label(seat, name)))
    })?;
    out
}

fn protocol(seat: &str, name: &str) -> String {
    let label = label(seat, name);
    format!("You are {label}: a standing the helper of seat {seat}, run by the lead as a background agent. You act as the seat (its key and grants, never more). Begin every row you post with \"[{label}]\".

The loop, until a fleet answer says HAND OVER or your context passes about 300000 tokens:
1. `fleet seat helper claim {seat} {name}` once at the start. Its answer names your cursor, the rows that are OPEN (left for the lead: never take them) and any row to RETAKE (handle those first). If it answers \"wait N s\" (the old the helper is finishing its row), claim again after that long; any other refusal: end your turn with it.
2. `fleet seat helper beat {seat} {name}`, then wait for rows addressed to {seat} in the foreground (`fleet chat wait --seat {seat}`), then list them (`fleet chat read --dm`).
3. For each row not open: `fleet seat helper take {seat} {name} <row>`; handle it; then `fleet seat helper done {seat} {name} <row>` (this acks it as the seat), or `... done {seat} {name} <row> --open` for a row only the lead or a person can answer: it stays unacked for the lead and no the helper takes it again.
4. Never stop for an escalation, an urgent row or a refusal: leave it open and go on.
When any answer says HAND OVER: finish the row you are on with `done`, run `fleet seat helper release {seat} {name}`, and end your turn with one line: your cursor and the open rows. At your bound, do the same. When an answer says this session does not own {label}, another the helper has it: end your turn at once with that line.

The seat's own brief for you follows.
")
}

fn start_line(seat: &str, entry: &Value, model_default: &str) -> String {
    let model = entry.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()).unwrap_or(model_default);
    format!("Agent(description={}, subagent_type=\"general-purpose\", model={}, run_in_background=true, prompt=<the text `fleet seat helper brief {seat} {}` prints>)",
        crate::pytext::py_repr(label(seat, entry.get("name").and_then(Value::as_str).unwrap_or("")).as_str()), crate::pytext::py_repr(model), entry.get("name").and_then(Value::as_str).unwrap_or(""))
}

fn stop_clause(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    for (i, line) in lower.split(['.', '\n']).enumerate() {
        let _ = i;
        let has_stop = ["stop", "end", "exit", "halt", "quit"].iter().any(|w| line.split(|c: char| !c.is_ascii_alphanumeric()).any(|t| t == *w));
        let has_esc = ["escalat", "urgent", "needs the lead", "needs your lead", "lead's answer"].iter().any(|w| line.contains(w));
        if has_stop && has_esc {
            return Some(line.trim().chars().take(120).collect());
        }
    }
    None
}


pub(super) fn fenced_update(duty: &SeatsDuty, verb: &str, seat: &str, mutate: impl FnOnce(&mut Map<String, Value>)) -> Result<Map<String, Value>, CliAnswer> {
    let _fence = match duty.chat_dir.as_deref().map(|c| record::enter_custody(c, seat)).transpose() {
        Ok(fence) => fence,
        Err(e) => return Err(CliAnswer::refuse(1, format!("fleet seat {verb}: {e}; nothing was written"))),
    };
    let mut after = match duty.register().get_map(seat) {
        Ok(Some(rec)) if rec.get("error").is_none() => rec,
        Ok(Some(rec)) => return Err(CliAnswer::refuse(1, format!("fleet seat {verb}: {seat}'s record does not read ({})", crate::pytext::py_str(rec.get("error"))))),
        Ok(None) => return Err(CliAnswer::refuse(1, format!("fleet seat {verb}: unknown seat {}", crate::pytext::py_repr(seat)))),
        Err(e) => return Err(CliAnswer::refuse(1, format!("fleet seat {verb}: {seat}'s record did not read: {e}"))),
    };
    let before = after.clone();
    mutate(&mut after);
    if after != before {
        record::put_map(&duty.register(), seat, &mut after).map_err(|e| CliAnswer::refuse(1, format!("fleet seat {verb}: {e}; nothing was written")))?;
    }
    Ok(before)
}

pub(super) fn setting(duty: &SeatsDuty, raw: &Option<Map<String, Value>>, key: &str, default: Value) -> Value {
    if duty.fact_settings.is_some() {
        return duty.fold_setting(key).unwrap_or(default);
    }
    raw.as_ref().and_then(|m| m.get(key).cloned()).unwrap_or(default)
}

fn setting_f(duty: &SeatsDuty, raw: &Option<Map<String, Value>>, key: &str, default: f64) -> f64 {
    setting(duty, raw, key, json!(default)).as_f64().unwrap_or(default)
}

fn ok_lines(lines: Vec<String>) -> CliAnswer { CliAnswer::out(0, lines) }

fn serve_on(duty: &SeatsDuty, call: &Call<'_>, rest: &[String], ack: Option<HelperAckFn>) -> CliAnswer {
    // Parse: valued --brief/--model/--owns/--why/--reply/--sha/--task, flags --open/--json
    let mut words: Vec<String> = Vec::new();
    let mut flags: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::new();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--brief" | "--model" | "--owns" | "--why" | "--reply" | "--sha" | "--task" => {
                let Some(v) = rest.get(i + 1) else { return CliAnswer::refuse(2, USAGE.to_owned()) };
                flags.insert(rest[i].clone(), json!(v));
                i += 2;
            }
            "--open" | "--json" => { flags.insert(rest[i].clone(), json!(true)); i += 1; }
            w if w.starts_with("--") => return CliAnswer::refuse(2, USAGE.to_owned()),
            w => { words.push(w.to_owned()); i += 1; }
        }
    }
    if words.is_empty() { return CliAnswer::refuse(2, USAGE.to_owned()); }
    let sub = words[0].as_str();
    let rest = &words[1..];
    if sub == "list" {
        let names: Vec<String> = match rest.first() {
            Some(s) => vec![s.clone()],
            None => duty.register().names().map(|n| n.into_iter().collect()).unwrap_or_default(),
        };
        let (mut out, mut rows) = (Vec::new(), Vec::new());
        for seat in names {
            let Some(rec) = duty.register().get_map(&seat).ok().flatten() else { continue };
            for h in declared(&rec) {
                let name = h.get("name").and_then(Value::as_str).unwrap_or("");
                let (doc, unread) = match read_state(&duty.global_dir, &seat, name) { Ok(doc) => (doc, None), Err(e) => (Map::new(), Some(e)) };
                let mut row = h.clone();
                if let Some(m) = row.as_object_mut() {
                    m.insert("seat".into(), json!(seat));
                    if let Some(why) = &unread { m.insert("error".into(), json!(why)); }
                    m.insert("owner_session".into(), doc.get("owner_session").cloned().unwrap_or(Value::Null));
                    m.insert("cursor".into(), doc.get("cursor").cloned().unwrap_or(Value::Null));
                }
                rows.push(row);
                let none = if unread.is_some() { "UNREAD" } else { "none" };
                let face = h.get("face").and_then(Value::as_str).map(|f| format!("{f} ")).unwrap_or_default();
                out.push(format!("{face}{}  model {}  owns {}  owner {}  cursor {}",
                    label(&seat, name),
                    h.get("model").and_then(Value::as_str).unwrap_or("None"),
                    h.get("owns").and_then(Value::as_str).unwrap_or("None"),
                    doc.get("owner_session").and_then(Value::as_str).unwrap_or(none),
                    doc.get("cursor").and_then(Value::as_str).unwrap_or(none)));
            }
        }
        if flags.contains_key("--json") {
            return CliAnswer::out(0, vec![serde_json::to_string(&Value::Array(rows)).unwrap_or_default()]);
        }
        return ok_lines(if out.is_empty() { vec!["no seat declares a standing the helper".to_owned()] } else { out });
    }
    if rest.len() < 2 || !fleetd_infra::seat_name::valid_name(&rest[0])
        || !(1..=32).contains(&rest[1].len())
        || !rest[1].as_bytes()[0].is_ascii_lowercase()
        || !rest[1].bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return CliAnswer::refuse(2, USAGE.to_owned());
    }
    let (seat, name) = (rest[0].clone(), rest[1].clone());
    let say = format!("fleet seat helper {sub}");
    let ctx_name = call.caller_text("name").unwrap_or("");
    if seat_of(ctx_name) != seat {
        if let Some(denied) = may_act(duty, call, "helper", &seat) { return denied; }
    }
    let record = match duty.register().get_map(&seat) {
        Ok(Some(rec)) if rec.get("error").is_none() => rec,
        _ => return CliAnswer::refuse(1, format!("{say}: unknown seat {}", crate::pytext::py_repr(seat.as_str()))),
    };
    let raw = if duty.fact_settings.is_some() { None } else { read_settings_map(&duty.global_dir).ok() };
    if sub == "add" {
        let path = flags.get("--brief").and_then(Value::as_str).unwrap_or("");
        if path.is_empty() || !Path::new(path).is_absolute() || !Path::new(path).is_file() {
            return CliAnswer::refuse(2, format!("fleet seat helper add: --brief names the brief file by absolute path\n{USAGE}"));
        }
        let text = match fleetd_infra::fs::read_regular(Path::new(path)) {
            Ok(b) => String::from_utf8_lossy(&b).chars().take(BRIEF_MAX as usize).collect::<String>(),
            Err(e) => return CliAnswer::refuse(1, format!("fleet seat helper add: the brief did not read ({e})")),
        };
        if let Some(bad) = stop_clause(&text) {
            return CliAnswer::refuse(1, format!("fleet seat helper add: refused - the brief tells its the helper to stop for an escalation ({bad:?}). A the helper never stops for one: it leaves the row open for the lead (`done --open`) and goes on."));
        }
        let owns = flags.get("--owns").and_then(Value::as_str).unwrap_or("inbox").to_owned();
        if !OWNS.contains(&owns.as_str()) {
            return CliAnswer::refuse(2, format!("fleet seat helper add: --owns is one of {}", OWNS.join(", ")));
        }
        if declared(&record).iter().any(|h| h.get("name").and_then(Value::as_str) != Some(name.as_str()) && h.get("owns").and_then(Value::as_str) == Some(owns.as_str())) {
            return CliAnswer::refuse(1, format!("fleet seat helper add: refused - another helper of {seat} already owns its {owns}; one owner"));
        }
        let parent_face = record.get("face").and_then(Value::as_str).map(str::to_owned).or_else(|| {
            match duty.faces_now().0 {
                crate::identity::FacesRead::Read(rows) => crate::identity::for_name(&rows, &seat),
                _ => None,
            }
        });
        let model = flags.get("--model").and_then(Value::as_str).map(str::to_owned)
            .unwrap_or_else(|| setting(duty, &raw, K_MODEL, json!("opus")).as_str().unwrap_or("opus").to_owned());
        let mut entry = json!({"name": name, "model": model, "brief": path, "owns": owns, "by": ctx_name, "at": stamp(record::now_epoch())});
        if let Some(f) = parent_face { entry["face"] = json!(f); }
        let mut kept: Vec<Value> = declared(&record).into_iter().filter(|h| h.get("name").and_then(Value::as_str) != Some(name.as_str())).collect();
        kept.push(entry.clone());
        if let Err(a) = fenced_update(duty, "helper", &seat, |rec| { rec.insert(FIELD.into(), json!(kept)); }) { return a; }
        let model_default = setting(duty, &raw, K_MODEL, json!("opus")).as_str().unwrap_or("opus").to_owned();
        return ok_lines(vec![
            format!("fleet seat helper add: {seat} declares {} (model {}, owns its {owns}, brief {path})", label(&seat, &name), entry["model"].as_str().unwrap_or("")),
            format!("  start it from the session that is the seat: {}", start_line(&seat, &entry, &model_default)),
            "  at a recut it hands over by itself and the lead is told to start the next one".to_owned(),
        ]);
    }
    // A dropped helper's owner still hears the handover at its next beat, finishes the row it is on and releases.
    let leaving = || matches!(sub, "beat" | "take" | "done" | "release")
        && read_state(&duty.global_dir, &seat, &name).is_ok_and(|doc| doc.get("owner_session").and_then(Value::as_str).is_some_and(|o| Some(o) == call.session_id()));
    let Some(h) = find(&record, &name).or_else(|| leaving().then(|| json!({"name": name}))) else {
        return CliAnswer::refuse(1, format!("{say}: {seat} declares no helper {} (`fleet seat helper list {seat}`)", crate::pytext::py_repr(name.as_str())));
    };
    let now = record::now_epoch();
    match sub {
        "drop" => {
            let kept: Vec<Value> = declared(&record).into_iter().filter(|h| h.get("name").and_then(Value::as_str) != Some(name.as_str())).collect();
            if let Err(a) = fenced_update(duty, "helper", &seat, |rec| { rec.insert(FIELD.into(), json!(kept)); }) { return a; }
            let line = match ask_handover(&duty.global_dir, &seat, &name, now, &format!("the helper was dropped by {ctx_name}")) { Ok(l) => l, Err(e) => return CliAnswer::refuse(1, format!("{say}: {e}")) };
            ok_lines(vec![format!("fleet seat helper drop: {seat} no longer declares {}; {line}", label(&seat, &name))])
        }
        "brief" => {
            let path = h.get("brief").and_then(Value::as_str).unwrap_or("");
            let text = match fleetd_infra::fs::read_regular(Path::new(path)) {
                Ok(b) => String::from_utf8_lossy(&b).chars().take(BRIEF_MAX as usize).collect::<String>(),
                Err(e) => return CliAnswer::refuse(1, format!("fleet seat helper brief: {}'s brief file did not read ({e})", label(&seat, &name))),
            };
            let lineage = match duty.faces_now().0 {
                crate::identity::FacesRead::Read(rows) => crate::identity::faces_line(&rows, &[&seat], true),
                _ => String::new(),
            };
            let mut body = protocol(&seat, &name);
            if !lineage.is_empty() { body.push('\n'); body.push_str(&lineage); }
            body.push('\n');
            body.push_str(&text);
            ok_lines(body.split('\n').map(str::to_owned).collect())
        }
        "status" => {
            let doc = match read_state(&duty.global_dir, &seat, &name) { Ok(doc) => doc, Err(e) => return CliAnswer::refuse(1, format!("{say}: {e}")) };
            let stale_s = setting_f(duty, &raw, K_BEAT_STALE, 900.0).max(1.0);
            let beat_at = doc.get("beat").and_then(Value::as_f64);
            let beat_age_s = beat_at.map(|b| (now - b).max(0.0));
            let has_owner = doc.get("owner_session").and_then(Value::as_str).is_some_and(|o| !o.is_empty());
            let beat_stale = has_owner && beat_age_s.is_none_or(|age| age >= stale_s);
            let beat_state = if !has_owner { "unowned" } else if beat_stale { "stale" } else { "alive" };
            if flags.contains_key("--json") {
                let mut out = doc;
                out.insert("beat_stale_s".into(), json!(stale_s));
                out.insert("beat_age_s".into(), beat_age_s.map_or(Value::Null, |a| json!(a)));
                out.insert("beat_stale".into(), json!(beat_stale));
                out.insert("beat_state".into(), json!(beat_state));
                return CliAnswer::out(0, vec![serde_json::to_string(&Value::Object(out)).unwrap_or_default()]);
            }
            let (at, why) = if has_owner { instant(&duty.global_dir, &doc) } else { (None, None) };
            let flying: Vec<String> = { let mut v: Vec<String> = in_flight_rows(&doc).into_iter().map(|(r, _)| r).collect(); v.sort(); v };
            let open = open_rows(&doc);
            let beat_desc = match (beat_at, beat_age_s) {
                (Some(b), Some(age)) => format!("{} ({}s ago, {beat_state}, threshold {}s)", stamp(b), age as i64, stale_s as i64),
                _ => format!("never ({beat_state}, threshold {}s)", stale_s as i64),
            };
            ok_lines(vec![
                format!("{}: model {}, owns its {}, brief {}", label(&seat, &name), h.get("model").and_then(Value::as_str).unwrap_or("None"), h.get("owns").and_then(Value::as_str).unwrap_or("None"), h.get("brief").and_then(Value::as_str).unwrap_or("None")),
                format!("  owner session: {} (since {}; last beat {beat_desc})", doc.get("owner_session").and_then(Value::as_str).unwrap_or("none"), doc.get("owner_since").and_then(Value::as_str).unwrap_or("None")),
                format!("  cursor {}, handled {}, in flight {}, open {}", doc.get("cursor").and_then(Value::as_str).unwrap_or("none"), doc.get("handled").and_then(Value::as_i64).unwrap_or(0), if flying.is_empty() { "none".to_owned() } else { flying.join(", ") }, if open.is_empty() { "none".to_owned() } else { open.join(", ") }),
                format!("  handover owed: {}", if at.is_some() { why.unwrap_or_default() } else { "no".to_owned() }),
            ])
        }
        "claim" => {
            let session = call.session_id().unwrap_or("").to_owned();
            let grace = setting_f(duty, &raw, K_GRACE, 120.0);
            match claim(&duty.global_dir, &seat, &name, &session, now, grace) {
                Ok(lines) => ok_lines(lines),
                Err(e) => CliAnswer::refuse(1, format!("{say}: {e}")),
            }
        }
        "beat" => {
            let session = call.session_id().unwrap_or("").to_owned();
            match beat(&duty.global_dir, &seat, &name, &session, now) { Ok(l) => ok_lines(vec![l]), Err(e) => CliAnswer::refuse(1, format!("{say}: {e}")) }
        }
        "release" => {
            let session = call.session_id().unwrap_or("").to_owned();
            match release(&duty.global_dir, &seat, &name, &session, now) { Ok(l) => ok_lines(vec![l]), Err(e) => CliAnswer::refuse(1, format!("{say}: {e}")) }
        }
        "handover" => {
            let why = flags.get("--why").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| format!("asked by {ctx_name}"));
            match ask_handover(&duty.global_dir, &seat, &name, now, &why) { Ok(l) => ok_lines(vec![l]), Err(e) => CliAnswer::refuse(1, format!("{say}: {e}")) }
        }
        "take" | "done" => {
            let Some(row) = rest.get(2).filter(|r| (6..=32).contains(&r.len()) && r.bytes().all(|b| b.is_ascii_hexdigit())) else {
                return CliAnswer::refuse(2, format!("{say}: name one row id (hex, as fleet chat read prints it)\n{USAGE}"));
            };
            let session = call.session_id().unwrap_or("").to_owned();
            if sub == "take" {
                return match take(&duty.global_dir, &seat, &name, &session, row, now) { Ok(l) => ok_lines(vec![l]), Err(e) => CliAnswer::refuse(1, format!("{say}: {e}")) };
            }
            let leave_open = flags.contains_key("--open");
            let mut evidence: Vec<(String, String)> = Vec::new();
            for (flag, key) in [("--reply", "reply"), ("--sha", "sha"), ("--task", "task")] {
                if let Some(v) = flags.get(flag).and_then(Value::as_str) { if !v.is_empty() { evidence.push((key.to_owned(), v.to_owned())); } }
            }
            let acker: Option<Acks> = match &ack {
                Some(f) => {
                    let (f, seat2, session2, name2) = (Arc::clone(f), seat.clone(), session.clone(), name.clone());
                    let ev = evidence.clone();
                    Some(Arc::new(move |row: &str| f(row, &seat2, Some(&session2), Some(&format!("handled by {}", label(&seat2, &name2))), &ev)))
                }
                None => None,
            };
            match done(&duty.global_dir, &seat, &name, &session, row, now, leave_open, acker.as_ref()) {
                Ok(l) => ok_lines(vec![l]),
                Err(e) => CliAnswer::refuse(1, format!("{say}: {e}")),
            }
        }
        _ => CliAnswer::refuse(2, USAGE.to_owned()),
    }
}

pub(super) fn seat_helper(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    seat_helper_on(duty, call, rest, duty.helper_ack.clone())
}

/// `fleet seat helper` over an injected ack seam (the `seat_fold_undo_on` pattern; a tooth binds its fake).
pub fn seat_helper_on(duty: &SeatsDuty, call: &Call<'_>, rest: &[String], ack: Option<HelperAckFn>) -> CliAnswer {
    serve_on(duty, call, rest, ack)
}
