//! The verb itself: `fleet loop`'s words, the seats it reads from the roster, and the answer it hands
//! back.
//!

use super::*;

/// A roster row's cwd as `str(cwd or "")` reads it.
fn chat_str(v: Option<&JsonValue>) -> Option<String> {
    match v {
        None | Some(JsonValue::Null) | Some(JsonValue::Bool(false)) => None,
        Some(JsonValue::Number(n)) if n.as_f64() == Some(0.0) => None,
        Some(JsonValue::Array(a)) if a.is_empty() => None,
        Some(JsonValue::Object(o)) if o.is_empty() => None,
        Some(JsonValue::String(s)) => Some(s.clone()),
        _ => None,
    }
}

/// One roster seat: (seat, session, cwd).
type SeatRow = (String, Option<String>, Option<String>);

/// `Loop.seats()`: (seat, session, cwd) for every roster seat, sorted by name.
fn seats(mount: &LoopEstate) -> Result<Vec<SeatRow>, Why> {
    let chat_dir = mount.chat_dir.as_ref().ok_or_else(|| "the chat store is not named".to_owned())?;
    let store = fleetd_chat::ChatStore::new(chat_dir.clone(), mount.state_root.clone());
    let (rows, _failed) = fleetd_chat::roster::roster_checked_shared(&store);
    let mut names: Vec<&String> = rows.keys().collect();
    names.sort();
    let mut out = Vec::new();
    for seat in names {
        let Some(row) = rows.get(seat).and_then(JsonValue::as_object) else { continue };
        let session = match row.get("session") {
            Some(JsonValue::String(s)) => Some(s.clone()),
            None | Some(JsonValue::Null) => None,
            Some(_) => return Err(format!("roster seat {seat} names no session fleet reads")),
        };
        out.push((seat.clone(), session, chat_str(row.get("cwd"))));
    }
    Ok(out)
}

fn refuse(why: String) -> Answer {
    Answer { lines: Vec::new(), notes: vec![why], rc: 2 }
}

/// `fleet loop ARGS` (ops.py `loop_verb` -> contextloop.py `serve`): `args` the words after the verb.
pub fn answer(mount: &LoopEstate, args: &[String]) -> Answer {
    if asks_help(args) {
        return Answer { lines: USAGE.split('\n').map(String::from).collect(), notes: Vec::new(), rc: 0 };
    }
    match serve(mount, args) {
        Ok(a) => a,
        Err(why) => refuse(format!("fleet loop: not served in fleet 0.1 yet ({why})")),
    }
}

/// A transcript record's own `timestamp` as UTC epoch seconds, read by the one reader fleet already has
/// ([`UtcTimestamp::parse_iso_utc`]); a spelling it does not read is no time at all.
pub(super) fn stamp(v: Option<&JsonValue>) -> Option<f64> {
    let text = v.and_then(JsonValue::as_str)?.trim();
    if text.is_empty() {
        return None;
    }
    UtcTimestamp::parse_iso_utc(text).map(UtcTimestamp::as_unix_f64)
}

fn serve(mount: &LoopEstate, args: &[String]) -> Result<Answer, Why> {
    let first = USAGE.split('\n').next().unwrap_or_default();
    let (mut asked, mut seat, mut as_json, mut i) = (HashMap::new(), None::<String>, false, 0);
    while i < args.len() {
        let a = &args[i];
        if VALUED.contains(&a.as_str()) {
            let Some(value) = args.get(i + 1) else { return Ok(refuse(format!("fleet loop: {a} needs a value"))) };
            asked.insert(a[2..].to_string(), value.clone());
            i += 2;
            continue;
        }
        if a == "--json" {
            as_json = true;
        } else if a.starts_with('-') {
            return Ok(refuse(format!("fleet loop: unknown flag {a} ({first})")));
        } else if seat.is_none() {
            seat = Some(a.clone());
        } else {
            return Ok(refuse(format!("fleet loop: one seat at a time ({first})")));
        }
        i += 1;
    }
    let asked_session = asked.get("session").filter(|s| !s.is_empty()).cloned();
    if seat.is_none() && asked_session.is_none() {
        let rows = seats(mount)?;
        if as_json {
            let rows: Vec<PyJson> = rows
                .iter()
                .map(|(s, sid, _)| PyJson::obj([("seat", PyJson::str(s)), ("session", sid.as_deref().map_or(PyJson::Null, PyJson::str))]))
                .collect();
            let doc = PyJson::obj([("seats", PyJson::Array(rows))]);
            return Ok(Answer { lines: vec![pyjson::dumps_spaced(&doc)], notes: Vec::new(), rc: 0 });
        }
        let lines = rows.iter().map(|(s, sid, _)| format!("{s} {}", sid.as_deref().filter(|x| !x.is_empty()).unwrap_or("-"))).collect();
        return Ok(Answer { lines, notes: Vec::new(), rc: 0 });
    }
    /// Maximum wall-clock seconds to wait on a first-time transcript fold before answering `folding`.
    const LOOP_READ_WALL_S: f64 = 20.0;
    let wall_s = LOOP_READ_WALL_S;
    let fleet_global = &mount.fleet_global;
    let fleet_home = fleet_global.parent().ok_or_else(|| "the estate names no fleet home".to_owned())?;
    let lm = Arc::clone(&mount.folds);
    let seat_s = seat.as_deref().filter(|s| !s.is_empty());
    let rows = if seat_s.is_some() { seats(mount)? } else { Vec::new() };
    let row = seat_s.and_then(|s| rows.iter().find(|r| r.0 == s));
    let v = if seat_s.is_some() && row.is_none() && asked_session.is_none() {
        let why = format!("no roster seat is named {}", seat.as_deref().unwrap_or_default());
        view(&lm, mount, None, fleet_home, seat.as_deref(), None, &why, wall_s)?
    } else {
        let session = asked_session.or_else(|| row.and_then(|r| r.1.clone()));
        let dirs = project_dirs(mount, fleet_global, fleet_home);
        let (path, why) = locate(session.as_deref(), row.and_then(|r| r.2.as_deref()), &dirs);
        view(&lm, mount, path.as_deref(), fleet_home, seat.as_deref(), session.as_deref(), &why, wall_s)?
    };
    let rep = v.observed.as_ref().map(|o| replay(&o.series, o.summary_tokens, o.window, o.floor_median, &asked));
    let rc = match v.state {
        "observed" => 0,
        "folding" => 3,
        _ => 1,
    };
    if as_json {
        let mut out = v.py.clone();
        out.set("replay", rep.as_ref().map_or(PyJson::Null, replay_json));
        return Ok(Answer { lines: vec![pyjson::dumps_spaced(&out)], notes: Vec::new(), rc });
    }
    Ok(Answer { lines: summary_lines(&v, rep.as_ref()), notes: Vec::new(), rc })
}