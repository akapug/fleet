//! A hold may name the one seat it waits for (`--wait-for SEAT`, a seat the project's word names, as a placement's seat
//! is): the hold carries it as its `seat`, and the width reading (duty 10's fleetd-planner width.rs `Holds`) holds the
//! row from the lane deficit only while that seat rests. A hold naming no seat holds whatever any seat does.

use crate::clock::{iso, now};
use crate::record::{closed, f, s, Expect, Record, Row};
use crate::settings::Settings;
use crate::text::repr;
use crate::verbs::{obj, said, stamp, Say, CLAIM_REF};
use crate::Caller;
use serde_json::{json, Map, Value};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub(crate) const USAGE: &str = "usage: fab task place ID (--on SEAT | --move-to SEAT | --hold WHY [--wait-for SEAT]) --role ROLE --brief REV [--why TEXT] | place ID --release WHY";
pub(crate) const LIST_REF: &str = "place:listed";
pub(crate) const NEEDS_STRONG: &str = "needs:strong";
pub(crate) const READER: &str = "reader:";
const NO_CENSUS: &str = "fleet 0.1 has no lane census yet, so no seat's room reads";

/// The flags `place` parses, each with the field it fills: every one takes a value.
pub(crate) const NAMES: [(&str, &str); 8] = [
    ("--on", "on"),
    ("--move-to", "move"),
    ("--hold", "hold"),
    ("--release", "release"),
    ("--role", "role"),
    ("--brief", "revision"),
    ("--why", "why"),
    ("--wait-for", "wait_for"),
];

pub(crate) struct Call {
    pub act: &'static str,
    pub id: String,
    pub seat: Option<String>,
    pub role: Option<String>,
    pub revision: Option<String>,
    pub why: Option<String>,
    /// The one seat a hold waits for, carried as the hold's `seat`.
    wait_for: Option<String>,
}

/// One act the placer leads, as `fab task place` would spell it: the same judgement, under the same lock.
pub(crate) struct Clause {
    pub act: String,
    pub id: String,
    pub seat: Option<String>,
    pub role: String,
    pub revision: String,
    pub why: String,
    pub by: String,
    pub at: f64,
    pub kind: String,
    // The seat's declared lanes, when the caller already resolved them (the placer's door reads duty 10's capacity
    // resolver); None (the verb, which binds no census) refuses the room `unknown-occupancy` by name.
    pub declared: Option<i64>,
    /// The one seat a hold waits for (`--wait-for`), which the verb's parse fills and the placer leaves None.
    pub wait_for: Option<String>,
}

impl Clause {
    pub fn call(&self) -> Call {
        let act = match self.act.as_str() {
            "place" => "place",
            "move" => "move",
            "hold" => "hold",
            "release" => "release",
            _ => "",
        };
        Call {
            act,
            id: self.id.clone(),
            seat: self.seat.clone(),
            role: Some(self.role.clone()).filter(|r| !r.is_empty()),
            revision: Some(self.revision.clone()).filter(|r| !r.is_empty()),
            why: Some(self.why.clone()).filter(|w| !w.is_empty()),
            // The placer's acts never wait on a seat: --wait-for is the verb's hold only (parse below).
            wait_for: self.wait_for.clone(),
        }
    }
}

fn parse(args: &[String]) -> Result<Call, String> {
    let Some(id) = args.first().filter(|a| !a.starts_with("--")) else {
        return Err(USAGE.into());
    };
    let mut got: Map<String, Value> = Map::new();
    let mut i = 1;
    while i < args.len() {
        let name = NAMES
            .iter()
            .find(|(flag, _)| *flag == args[i])
            .map(|(_, n)| *n);
        let (Some(name), Some(value)) = (name, args.get(i + 1)) else {
            return Err(format!(
                "{} is not a place flag, or has no value; {USAGE}",
                repr(&args[i])
            ));
        };
        if got.contains_key(name) {
            return Err(format!("{} given twice", args[i]));
        }
        got.insert(name.into(), Value::from(value.as_str()));
        i += 2;
    }
    let acts: Vec<&str> = ["on", "move", "hold", "release"]
        .into_iter()
        .filter(|a| got.contains_key(*a))
        .collect();
    if acts.len() != 1 {
        return Err(format!(
            "exactly one of --on, --move-to, --hold, --release; {USAGE}"
        ));
    }
    let act = match acts[0] {
        "on" => "place",
        "move" => "move",
        "hold" => "hold",
        _ => "release",
    };
    if got.contains_key("wait_for") && act != "hold" {
        return Err(format!("--wait-for goes with --hold; {USAGE}"));
    }
    let word = |k: &str| got.get(k).and_then(Value::as_str).map(str::to_owned);
    Ok(Call {
        act,
        id: id.clone(),
        seat: word("on").or_else(|| word("move")),
        role: word("role"),
        revision: word("revision"),
        why: word("hold")
            .or_else(|| word("release"))
            .or_else(|| word("why")),
        wait_for: word("wait_for"),
    })
}

pub(crate) fn command(
    record: &mut Record,
    root: &Path,
    mut say: Say,
    args: &[String],
    caller: &Caller,
) -> Result<Say, String> {
    let call = match parse(args) {
        Ok(call) => call,
        Err(e) => return Ok(say.fail(2, &format!("fab task place: {e}"))),
    };
    let st = Settings::load(root)?;
    let by = caller.name.unwrap_or("");
    let at = now();
    let clause = Clause {
        act: call.act.to_owned(),
        id: call.id.clone(),
        seat: call.seat.clone(),
        role: call.role.clone().unwrap_or_default(),
        revision: call.revision.clone().unwrap_or_default(),
        why: call.why.clone().unwrap_or_default(),
        by: by.to_owned(),
        at,
        kind: String::new(),
        declared: None,
        wait_for: call.wait_for.clone(),
    };
    let outcome = perform(record, &st, &clause)?;
    match &outcome {
        Outcome::Same(line) => say.out(line),
        Outcome::Acted { line, .. } => say.out(line),
        Outcome::Refused(name, why) => {
            let on = call
                .seat
                .as_deref()
                .map(|s| format!(" on {s}"))
                .unwrap_or_default();
            say = say.fail(
                1,
                &format!(
                    "fab task place: refused {name}: {} {}{on}: {why}",
                    call.act, call.id
                ),
            );
        }
    }
    Ok(say)
}

pub(crate) enum Outcome {
    Acted { line: String, key: String },
    Same(String),
    Refused(&'static str, String),
}

/// One act through the whole door, as the placer leads it: the call is judged and written exactly as the verb's is (`act`), and the outcome is the placer's word for it.
pub(crate) fn perform(record: &mut Record, st: &Settings, clause: &Clause) -> Result<Outcome, String> {
    perform_with_census(record, st, clause, Census::None)
}

pub(crate) fn perform_with_census(record: &mut Record, st: &Settings, clause: &Clause, census: Census<'_>) -> Result<Outcome, String> {
    let outcome = act(record, st, clause, census)?;
    let (key, refusal) = match &outcome {
        Outcome::Same(_) => return Ok(outcome),
        Outcome::Acted { key, .. } => (Some(key.clone()), None),
        Outcome::Refused(name, why) => (None, Some((*name, why.clone()))),
    };
    log(
        &record.root().join(&st.places_ledger_file),
        &json!({"at": clause.at, "ok": refusal.is_none(), "act": clause.act, "row": clause.id, "seat": clause.seat.as_ref().or(clause.wait_for.as_ref()),
                "by": clause.by, "role": Some(clause.role.clone()).filter(|r| !r.is_empty()), "key": key,
                "refusal": refusal.as_ref().map(|r| r.0), "why": refusal.map(|r| r.1)}),
    );
    Ok(outcome)
}

struct Plan {
    take: Option<String>,
    drop: Option<String>,
    placed: Row,
}

/// Err is a record that did not read or write: UNKNOWN, never a refusal.
fn act(record: &mut Record, st: &Settings, clause: &Clause, census: Census<'_>) -> Result<Outcome, String> {
    let call = clause.call();
    let (by, at, kind, declared) = (clause.by.as_str(), clause.at, clause.kind.as_str(), clause.declared);
    let bad = |why: String| Outcome::Refused("bad-call", why);
    if by.is_empty() {
        return Ok(bad("no proved acting seat".into()));
    }
    if call.act.is_empty() {
        return Ok(bad("act is one of place, move, hold, release".into()));
    }
    if matches!(call.act, "hold" | "release")
        && call.why.as_deref().is_none_or(|w| w.trim().is_empty())
    {
        return Ok(bad(format!("{} says why", call.act)));
    }
    if call.act != "release"
        && (call.role.as_deref().is_none_or(str::is_empty)
            || call.revision.as_deref().is_none_or(str::is_empty))
    {
        return Ok(bad(format!(
            "--role and --brief (the brief revision you read) go with {}",
            call.act
        )));
    }
    let wrote = record.locked(|r| {
        let rec = r.get(&call.id).cloned();
        let plan = match judge(st, rec.as_ref(), &call, by, at, census, kind) {
            Ok(plan) => plan,
            Err(halt) => return Ok(Err(halt)),
        };
        if let (Census::Read(Ok(lanes)), Some(seat)) = (census, call.seat.as_deref()) {
            if matches!(call.act, "place" | "move") {
                let Some(declared) = declared else {
                    return Ok(Err(no("unknown-occupancy", format!("{seat}'s declared lanes do not read: the composition bound no capacity resolver"))));
                };
                let running: std::collections::BTreeSet<&str> = lanes
                    .iter()
                    .filter(|l| l.get("running").and_then(Value::as_bool) == Some(true))
                    .filter_map(|l| l.get("row").and_then(Value::as_str))
                    .filter(|id| !id.is_empty())
                    .collect();
                let claims_now: Vec<String> = r
                    .items_where(|row| !closed(row) && row.get("refs").and_then(Value::as_array).into_iter().flatten()
                        .any(|x| x.as_str() == Some(&format!("{CLAIM_REF}{seat}"))))
                    .iter()
                    .filter(|row| s(row, "id") != call.id)
                    .filter(|row| door_claim(row, Some(seat)).is_none_or(|live| running.contains(s(row, "id")) || !lapsed(live, at)))
                    .map(|row| s(row, "id").to_owned())
                    .collect();
                let room = room_facts(lanes, seat, &claims_now, declared, at, st.places_sensor_max_age_s).room;
                if !room.ok {
                    // The judgement's refusals are a closed set of literals; the reading's name is matched back onto it.
                    let name = match room.refusal.as_str() {
                        "stale-sensor" => "stale-sensor",
                        "unknown-occupancy" => "unknown-occupancy",
                        _ => "no-room",
                    };
                    return Ok(Err(no(name, room.why)));
                }
                if room.free <= 0 {
                    return Ok(Err(no("no-room", format!("{seat}: {} declared, {} open claims ({}), {} running lanes no claim holds",
                        room.declared, room.claims.len(), room.claims.join(", "), room.declared - room.claims.len() as i64 - room.free))));
                }
            }
        }
        let rec = rec.expect("judged present");
        let mut refs: Vec<Value> = rec
            .get("refs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(drop) = &plan.drop {
            refs.retain(|r| r.as_str() != Some(drop));
        }
        if let Some(take) = &plan.take {
            refs.push(Value::from(take.clone()));
        }
        let key = s(&plan.placed, "key").to_owned();
        let mut row = rec.clone();
        row.insert("refs".into(), Value::Array(refs));
        row.insert(
            "rev".into(),
            Value::from(rec.get("rev").and_then(Value::as_u64).unwrap_or(1) + 1),
        );
        row.insert("placed".into(), Value::Object(plan.placed.clone()));
        let note = format!(
            "{} {key}{}",
            call.act,
            call.why
                .as_deref()
                .map(|w| format!(": {w}"))
                .unwrap_or_default()
        );
        stamp(&mut row, call.act, by, Value::from(note), at);
        r.publish(row, Expect::Row(&rec))?;
        Ok(Ok(said_line(&call, &plan.placed)))
    });
    Ok(match wrote? {
        Ok((line, key)) => Outcome::Acted { line, key },
        Err(Halt::Same(state)) => {
            Outcome::Same(said(&format!("fab task place {}", call.id), &state))
        }
        Err(Halt::Refused(name, why)) => Outcome::Refused(name, why),
    })
}

fn pickup_s(words: &[String], seat: &str, kind: &str) -> f64 {
    let pairs: std::collections::BTreeMap<String, String> = words
        .iter()
        .filter_map(|w| w.split_once('=').map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned())))
        .collect();
    for name in [seat, kind, "hookless"] {
        if let Some(n) = pairs.get(name).and_then(|v| v.parse::<f64>().ok()) {
            return n.max(1.0);
        }
    }
    1500.0
}

fn said_line(call: &Call, placed: &Row) -> (String, String) {
    let key = s(placed, "key").to_owned();
    let line = match call.act {
        "hold" => format!("held {} ({key}){}: {}", call.id, for_seat(placed), s(placed, "why")),
        "release" => format!("released {} from {} ({key}): {}", call.id, s(placed, "seat"), s(placed, "why")),
        act => format!(
            "{} {} on {} ({key}), until {} unless picked up (`fab task claim {}` by {}){}",
            if act == "move" { "moved" } else { "placed" },
            call.id,
            s(placed, "seat"),
            iso(f(placed, "until").unwrap_or(0.0)),
            call.id,
            s(placed, "seat"),
            match s(placed, "from") {
                "" => String::new(),
                from => format!("; released from {from} first"),
            }
        ),
    };
    (line, key)
}

/// The seat a hold waits for, as its line says it (` for SEAT`), or nothing.
fn for_seat(placed: &Row) -> String {
    Some(s(placed, "seat")).filter(|seat| !seat.is_empty()).map(|seat| format!(" for {seat}")).unwrap_or_default()
}

enum Halt {
    Same(String),
    Refused(&'static str, String),
}

fn no(name: &'static str, why: String) -> Halt {
    Halt::Refused(name, why)
}

fn judge(st: &Settings, rec: Option<&Row>, call: &Call, by: &str, at: f64, census: Census<'_>, kind: &str) -> Result<Plan, Halt> {
    let rid = call.id.as_str();
    let Some(rec) = rec else {
        return Err(no("empty-demand", format!("no record {rid}")));
    };
    if closed(rec) {
        return Err(no("empty-demand", format!("{rid} is {}", s(rec, "state"))));
    }
    // taskrows.tagged_project: `about` wins over `project`.
    let project = crate::verbs::tagged_project(rec);
    let Some(allowed) = project_seats(&st.places_projects, project) else {
        return Err(no(
            "switched-off",
            format!(
                "project {} is not in places.projects",
                project.unwrap_or("UNKNOWN")
            ),
        ));
    };
    let refs: Vec<&str> = rec
        .get("refs")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let holder = refs.iter().find_map(|r| r.strip_prefix(CLAIM_REF));
    let placed = obj(rec, "placed");
    let live = door_claim(rec, holder);
    if call.act == "release" {
        let (Some(live), Some(holder)) = (live, holder) else {
            return Err(no("not-placed", format!("{rid} carries no live placement")));
        };
        if by != holder && by != s(live, "by") {
            return Err(no(
                "not-placed",
                format!(
                    "only {holder} (holding) or {} (placer) releases it",
                    s(live, "by")
                ),
            ));
        }
        let mut released = live.clone();
        for (k, v) in [
            ("state", json!("released")),
            ("released", json!(at)),
            ("why", json!(call.why)),
            ("released_by", json!(by)),
        ] {
            released.insert(k.into(), v);
        }
        return Ok(Plan {
            take: None,
            drop: Some(format!("{CLAIM_REF}{holder}")),
            placed: released,
        });
    }
    if !refs.contains(&LIST_REF) {
        return Err(no(
            "empty-demand",
            format!("{rid} is not on the list (no {LIST_REF} ref)"),
        ));
    }
    let role = call.role.as_deref().unwrap_or("");
    let revision = call.revision.as_deref().unwrap_or("");
    let current =
        brief_revision(&st.places_briefs, role).map_err(|why| no("brief-withdrawn", why))?;
    if current != revision {
        return Err(no(
            "brief-revised",
            format!("role {role}'s brief reads {current} now, not {revision}"),
        ));
    }
    let why = call.why.clone().unwrap_or_default();
    // The seat a hold waits for is one the project's word names, as a placement's seat is.
    let waits = call.wait_for.as_deref().unwrap_or("");
    if !waits.is_empty() && !allowed.iter().any(|a| a == waits) {
        return Err(no(
            "seat-not-allowed",
            format!("places.projects does not name {waits} for project {}", project.unwrap_or("")),
        ));
    }
    // The same hold is the same why for the same seat: a hold that names another seat, or none, is a new hold.
    if call.act == "hold"
        && holder.is_none()
        && placed.is_some_and(|p| s(p, "state") == "held" && s(p, "why") == why && s(p, "seat") == waits)
    {
        let p = placed.expect("checked");
        return Err(Halt::Same(format!("held ({}){}: {}", s(p, "key"), for_seat(p), s(p, "why"))));
    }
    let (mut drop, mut from, mut lapsed_on) = (None, None, Value::Null);
    if let Some(holder) = holder {
        let Some(live) = live else {
            return Err(no(
                "row-claimed",
                format!("{rid} is claimed by {holder} (its own claim)"),
            ));
        };
        let seat = call.seat.as_deref();
        if matches!(call.act, "place" | "move")
            && seat == Some(holder)
            && s(live, "role") == role
            && s(live, "brief") == revision
            && !lapsed(live, at)
        {
            let state = if s(live, "state") == "picked" {
                "picked up".to_owned()
            } else {
                format!(
                    "waits for pick-up until {}",
                    iso(f(live, "until").unwrap_or(0.0))
                )
            };
            return Err(Halt::Same(format!(
                "{} on {holder} ({}, {state})",
                s(live, "state"),
                s(live, "key")
            )));
        }
        if lapsed(live, at) {
            drop = Some(format!("{CLAIM_REF}{holder}"));
            lapsed_on = json!({"seat": holder, "at": live.get("until"), "row": rid});
        } else if call.act == "move" && seat != Some(holder) {
            if s(live, "state") != "placed" {
                let picked = f(live, "picked").unwrap_or(at);
                return Err(no("move-unreleased", format!("{holder} picked {rid} up at {}; it releases it first (`fab task place {rid} --release WHY`)", iso(picked))));
            }
            drop = Some(format!("{CLAIM_REF}{holder}"));
            from = Some(holder.to_owned());
        } else {
            let hint = if call.act == "place" && seat != Some(holder) {
                "; MOVE moves it"
            } else {
                ""
            };
            return Err(no(
                "row-claimed",
                format!("{rid} is placed on {holder} (key {}){hint}", s(live, "key")),
            ));
        }
    } else if call.act == "move" {
        return Err(no(
            "not-placed",
            format!("{rid} is on no seat, so there is nothing to move; place it"),
        ));
    }
    let key = placed
        .map(|p| s(p, "key"))
        .filter(|k| !k.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("role-{role}-{rid}"));
    if call.act == "hold" {
        let placed = json!({"key": key, "role": role, "seat": call.wait_for, "by": by, "at": at, "state": "held",
                            "brief": revision, "why": why, "lapsed": lapsed_on});
        return Ok(Plan {
            take: None,
            drop,
            placed: placed.as_object().cloned().unwrap_or_default(),
        });
    }
    let seat = call.seat.as_deref().unwrap_or("");
    if !allowed.iter().any(|a| a == seat) {
        return Err(no(
            "seat-not-allowed",
            format!(
                "places.projects does not name {seat} for project {}",
                project.unwrap_or("")
            ),
        ));
    }
    if refs.contains(&format!("{READER}{seat}").as_str()) {
        return Err(no(
            "seat-not-allowed",
            format!("{seat} is {rid}'s reader, so not its builder"),
        ));
    }
    if refs.contains(&NEEDS_STRONG) {
        let mut strong: Vec<&str> = st
            .strong_families
            .iter()
            .map(|w| w.trim())
            .filter(|w| !w.is_empty())
            .collect();
        strong.sort();
        strong.dedup();
        let named = if strong.is_empty() {
            "none".to_owned()
        } else {
            strong.join(", ")
        };
        return Err(no("seat-not-allowed", format!("{rid} needs a strong seat (places.strong_families: {named}); {seat}'s family is UNKNOWN")));
    }
    match census {
        Census::Read(Ok(_)) => {}
        Census::None => return Err(no("stale-sensor", format!("the lane record of {seat} did not read: {NO_CENSUS}"))),
        Census::Read(Err(why)) => return Err(no("stale-sensor", format!("the lane record of {seat} did not read: {why}"))),
    }
    let kind = if kind.is_empty() { "hookless".to_owned() } else { kind.to_owned() };
    let mut placed = Map::new();
    for (k, v) in [("key", json!(key)), ("role", json!(role)), ("seat", json!(seat)), ("by", json!(by)),
                   ("at", json!(at)), ("state", json!("placed")), ("brief", json!(revision)),
                   ("until", json!(at + pickup_s(&st.places_pickup_s, seat, &kind))), ("kind", json!(&kind)),
                   ("picked", Value::Null), ("renewed", Value::Null), ("lapsed", lapsed_on)] {
        placed.insert(k.to_owned(), v);
    }
    // `from` is the seat a move took the row off, and `why` the act's reason: absent when it is neither.
    if let Some(from) = from { placed.insert("from".into(), json!(from)); }
    if let Some(why) = &call.why { placed.insert("why".into(), json!(why)); }
    Ok(Plan {
        take: Some(format!("{CLAIM_REF}{seat}")),
        drop,
        placed,
    })
}

/// The room step of the judgement, as the caller can read it: no census bound (the verb), or the seat's census at this
/// act, `Ok(rows)` or the reason it did not read. Closed, so the judgement can only read a room the caller measured.
#[derive(Clone, Copy)]
pub(crate) enum Census<'a> {
    None,
    Read(&'a Result<Vec<Value>, String>),
}


pub(crate) struct RoomFacts {
    pub room: crate::placer::Room,
}

/// The room facts one seat's census gives, or the refusal it reads as.
pub(crate) fn room_facts(lanes: &[Value], seat: &str, claims: &[String], declared: i64, now: f64, max_age_s: f64) -> RoomFacts {
    let newest = lanes.iter().filter_map(|l| l.get("at").and_then(Value::as_f64)).fold(None, |acc: Option<f64>, at| Some(acc.map_or(at, |a| a.max(at))));
    if let Some(at) = newest {
        if now - at > max_age_s {
            return refused_room("stale-sensor", format!("the lane record of {seat} was read {}s ago", (now - at) as i64));
        }
    }
    let claims: std::collections::BTreeSet<&str> = claims.iter().map(String::as_str).collect();
    let running: Vec<&Value> = lanes.iter().filter(|l| l.get("running").and_then(Value::as_bool) == Some(true)).collect();
    let running_rows: std::collections::BTreeSet<&str> =
        running.iter().filter_map(|l| l.get("row").and_then(Value::as_str)).filter(|r| !r.is_empty()).collect();
    let unclaimed_running = running_rows.iter().filter(|r| !claims.contains(*r)).count() as i64
        + (running.len() as i64 - running_rows.len() as i64).max(0);
    let hooked = !lanes.is_empty() || !running.is_empty();
    if !hooked && claims.is_empty() {
        return refused_room("unknown-occupancy", format!("no hook sees {seat} and it holds no claim; it claims a row itself (`fab task claim ID`) to be known"));
    }
    // Uncapped is no room bound (the capacity resolver's -1), not a budget of minus one: every claim fits.
    let declared = if declared < 0 { i64::MAX / 4 } else { declared };
    let free = declared - claims.len() as i64 - unclaimed_running;
    RoomFacts {
        room: crate::placer::Room { ok: true, free, declared, claims: claims.iter().map(|c| (*c).to_owned()).collect(), refusal: String::new(), why: String::new() },
    }
}

fn refused_room(name: &str, why: String) -> RoomFacts {
    RoomFacts { room: crate::placer::Room { ok: false, free: 0, declared: 0, claims: Vec::new(), refusal: name.to_owned(), why } }
}

/// places.sensor_max_age_s's default (120): how old the lane census may be before it is a stale sensor. The placer's door
/// reads the setting where it binds the census; this is the judgement's floor for a caller that passes no age.
pub(crate) const SENSOR_MAX_AGE_S: f64 = 120.0;

fn project_seats(words: &[String], project: Option<&str>) -> Option<Vec<String>> {
    let want = project.unwrap_or("");
    let mut found = None;
    for word in words.iter().map(|w| w.trim()).filter(|w| !w.is_empty()) {
        if let Some((name, rest)) = word.split_once('=') {
            if !name.trim().is_empty() && name.trim() == want {
                found = Some(
                    rest.trim()
                        .split('+')
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect(),
                );
            }
        }
    }
    found
}

pub(crate) fn brief_revision(words: &[String], role: &str) -> Result<String, String> {
    let mut path = None;
    for word in words.iter().map(|w| w.trim()).filter(|w| !w.is_empty()) {
        if let Some((name, rest)) = word.split_once('=') {
            if !name.trim().is_empty() && name.trim() == role {
                path = Some(rest.trim().to_owned());
            }
        }
    }
    let Some(path) = path.filter(|p| !p.is_empty()) else {
        return Err(format!(
            "places.briefs names no brief for role {}",
            repr(role)
        ));
    };
    const MAX_BRIEF_BYTES: u64 = 4 << 20;
    let full = expanduser(&path);
    let read = fleetd_infra::fs::shared_target(Path::new(&full))
        .and_then(|target| fleetd_infra::fs::read_no_follow(&target, MAX_BRIEF_BYTES, false));
    match read {
        Ok((bytes, _)) => Ok(fleetd_infra::crypto::sha256_hex(&bytes)[..12].to_owned()),
        Err(e) => Err(format!(
            "the brief {path} does not read: {}",
            crate::text::strerror(&e)
        )),
    }
}

fn expanduser(path: &str) -> String {
    let Some(rest) = path.strip_prefix('~') else {
        return path.to_owned();
    };
    let (user, tail) = match rest.split_once('/') {
        Some((user, _)) => (user, &rest[user.len()..]),
        None => (rest, ""),
    };
    if user.is_empty() {
        return match std::env::var("HOME") {
            Ok(home) => format!("{home}{tail}"),
            Err(_) => path.to_owned(),
        };
    }
    match passwd_home(user) {
        Some(home) => format!("{home}{tail}"),
        None => path.to_owned(),
    }
}

fn passwd_home(user: &str) -> Option<String> {
    let passwd = fleetd_infra::fs::read_regular(std::path::Path::new("/etc/passwd"))
        .ok()
        .and_then(|b| String::from_utf8(b).ok())?;
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        if fields.next()? != user {
            return None;
        }
        fields.nth(4).map(str::to_owned)
    })
}

pub(crate) fn door_claim<'a>(rec: &'a Row, holder: Option<&str>) -> Option<&'a Row> {
    obj(rec, "placed").filter(|p| {
        matches!(s(p, "state"), "placed" | "picked")
            && !s(p, "seat").is_empty()
            && Some(s(p, "seat")) == holder
    })
}

pub(crate) fn lapsed(live: &Row, at: f64) -> bool {
    match live.get("until") {
        None | Some(Value::Null) => 0.0 <= at,
        Some(v) => v.as_f64().is_none_or(|until| until <= at),
    }
}

/// Placement custody of a task row at a sample clock, via the door's `door_claim` and `!lapsed` rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowPlacement<'a> {
    /// Deliberately held (`placed.state == "held"`): excluded from runnable work.
    Held,
    /// Live door placement (`door_claim` matches `claimed:<seat>` in `refs` and `!lapsed` at `at`).
    Live(&'a str),
    /// No live door placement (unplaced, released, lapsed, absent/mismatched `claimed:` ref, or blank seat).
    None,
}

/// Classify a task row's placement custody at `at`, reusing `door_claim` and `!lapsed` directly.
pub fn row_placement<'a>(row: &'a Value, at: f64) -> RowPlacement<'a> {
    let Some(rec) = row.as_object() else {
        return RowPlacement::None;
    };
    if obj(rec, "placed").is_some_and(|p| s(p, "state") == "held") {
        return RowPlacement::Held;
    }
    let holder = rec
        .get("refs")
        .and_then(Value::as_array)
        .and_then(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .find_map(|r| r.strip_prefix(CLAIM_REF))
        });
    match door_claim(rec, holder).filter(|live| !lapsed(live, at)) {
        Some(live) => {
            let seat = s(live, "seat");
            if seat.trim().is_empty() {
                RowPlacement::None
            } else {
                RowPlacement::Live(seat)
            }
        }
        None => RowPlacement::None,
    }
}

fn log(path: &Path, doc: &Value) {
    let Ok(line) = serde_json::to_string(doc) else {
        return;
    };
    let mut opts = std::fs::OpenOptions::new();
    opts.append(true).create(true).mode(0o600);
    if let Ok(mut file) = fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        if file.metadata().is_ok_and(|m| m.is_file()) {
            let _ = file.write_all(format!("{line}\n").as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{act, expanduser, passwd_home, row_placement, Census, Clause, Outcome, RowPlacement};
    use crate::record::Record;
    use crate::settings::Settings;
    use serde_json::{json, Value};

    #[test]
    fn row_placement_reuses_door_claim_lapsed_and_held_rules() {
        let now = 1_796_000_000.0;
        let future = now + 3600.0;

        // Held rows are always RowPlacement::Held.
        assert_eq!(
            row_placement(
                &json!({"placed": {"state": "held", "seat": "seat-b", "why": "wait"}}),
                now
            ),
            RowPlacement::Held
        );
        // Live placed and picked claims require matching claimed:<seat> ref and until > now.
        assert_eq!(
            row_placement(
                &json!({"refs": ["claimed:seat-b"], "placed": {"state": "placed", "seat": "seat-b", "until": future}}),
                now
            ),
            RowPlacement::Live("seat-b")
        );
        assert_eq!(
            row_placement(
                &json!({"refs": ["place:listed", "claimed:seat-c"], "placed": {"state": "picked", "seat": "seat-c", "until": future}}),
                now
            ),
            RowPlacement::Live("seat-c")
        );
        // Absent or mismatched refs, missing/expired until, blank seat, or unplaced -> None.
        for case in [
            json!({"placed": {"state": "placed", "seat": "seat-b", "until": future}}),
            json!({"refs": ["claimed:other"], "placed": {"state": "placed", "seat": "seat-b", "until": future}}),
            json!({"refs": ["claimed:seat-b"], "placed": {"state": "placed", "seat": "seat-b"}}),
            json!({"refs": ["claimed:seat-b"], "placed": {"state": "picked", "seat": "seat-b", "until": null}}),
            json!({"refs": ["claimed:seat-b"], "placed": {"state": "picked", "seat": "seat-b", "until": now - 1.0}}),
            json!({"refs": ["claimed:seat-b"], "placed": {"state": "placed", "seat": "seat-b", "until": now}}),
            json!({"refs": ["claimed:   "], "placed": {"state": "placed", "seat": "   ", "until": future}}),
            json!({"id": "task/1"}),
        ] {
            assert_eq!(row_placement(&case, now), RowPlacement::None, "{case}");
        }
    }

    #[test]
    fn row_placement_clears_after_door_release() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-tasks-places-release-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = 1_796_000_000.0;
        let row = json!({
            "id": "task/9",
            "kind": "task",
            "state": "open",
            "ev": "place",
            "at": now - 60.0,
            "by": "lead",
            "owner": "seat-a",
            "project": "fleet",
            "refs": ["place:listed", "claimed:seat-b"],
            "placed": {
                "key": "role-coder-task/9",
                "role": "coder",
                "seat": "seat-b",
                "by": "lead",
                "at": now - 60.0,
                "until": now + 3600.0,
                "state": "placed"
            }
        });
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
        let mut st = Settings::from_values(&serde_json::Map::new()).unwrap();
        st.places_projects = vec!["fleet=seat-a+seat-b".into()];
        let mut record = Record::open(&dir, st.clone()).unwrap();
        let before = Value::Object(record.get("task/9").unwrap().clone());
        assert_eq!(row_placement(&before, now), RowPlacement::Live("seat-b"));

        // The merged act takes the clause and the census reading (the lane's door shape); this test binds no census.
        let clause = Clause {
            act: "release".into(), id: "task/9".into(), seat: None, role: String::new(), revision: String::new(),
            why: "handing back".into(), by: "seat-b".into(), at: now, kind: String::new(), declared: None,
            wait_for: None,
        };
        let outcome = act(&mut record, &st, &clause, Census::None).unwrap();
        assert!(matches!(outcome, Outcome::Acted { .. }), "release must succeed");
        let after = Value::Object(record.get("task/9").unwrap().clone());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(row_placement(&after, now), RowPlacement::None, "{after}");
    }

    #[test]
    fn expanduser_matches_pythons_rule_for_a_leading_tilde() {
        let home = std::env::var("HOME").unwrap_or_default();
        // `~` alone and `~/x` are the invoking user's home; not a rewrite of any other `~`.
        assert_eq!(expanduser("~"), home);
        assert_eq!(expanduser("~/brief.md"), format!("{home}/brief.md"));
        // A non-leading tilde, and an empty string, are returned unchanged.
        assert_eq!(expanduser("rel/~/brief.md"), "rel/~/brief.md");
        assert_eq!(expanduser(""), "");
        // An ordinary absolute path is untouched.
        assert_eq!(expanduser("/abs/brief.md"), "/abs/brief.md");
        // `~<user>` names that account's home from passwd; when the account is unknown, the path is unchanged. Derive
        // the expected value from the same passwd map, so the test asserts the RULE, not a specific account.
        let me = std::env::var("USER").unwrap_or_default();
        if let Some(h) = passwd_home(&me) {
            assert_eq!(
                expanduser(&format!("~{me}/brief.md")),
                format!("{h}/brief.md")
            );
        }
        let unknown = "~no-such-account-8f3a/brief.md";
        assert_eq!(expanduser(unknown), unknown);
    }

    #[test]
    fn log_refuses_symlink() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-places-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim.txt");
        let link = dir.join("places.jsonl");
        std::fs::write(&victim, "keep\n").unwrap();
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        super::log(&link, &serde_json::json!({"ev": "place"}));
        let content = std::fs::read_to_string(&victim).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(content, "keep\n", "places::log must refuse symlink target");
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn brief_revision_rejects_oversized_brief_without_oom() {
        let dir = std::env::temp_dir().join(format!("g5-w3-places-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("brief.md");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len((4 << 20) + 1).unwrap();
        drop(f);
        let res = brief_revision(&[format!("coder={}", big.display())], "coder");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "oversized brief must be refused");
    }
}
