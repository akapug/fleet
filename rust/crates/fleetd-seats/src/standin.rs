//! Who stands in for the lead of ONE project, and until when: `fleet seat lead-handoff SEAT --project P --until WHEN` writes
//! `<global>/stand-ins.json` (project key to record), which [`crate::team::instead`] reads.
//!
//! A STAND-IN HANDS OUT WORK AND ANSWERS, AND HOLDS NO RIGHT. Whoever asks "who is told, asked or handed this" asks
//! [`lead_now`]; whoever asks "who may" (the team, an agent's start and stop, settings, a write grant, a force) asks the
//! authored lead, [`crate::duty::project_lead`], which this file never changes. No setting and no key is written.
//!
//! A record holds until its end, and only for the lead it was written for: another authored lead ends it.
//!
//! BY ITSELF ([`look`]): the first of the members a team names for it (`fleet team set P --stand-ins`) that is awake and
//! not at its limit steps in when the lead took no turn for [`STAND_IN_AFTER_MIN`] (30 min) while asks wait for it, or
//! while it is out (at rest, stopped or at its limit) and has open rows of its own; it is told of each as it comes, and ends with the lead's next turn. Such a record is short and renewed at each look, so it ends too when nothing looks.

use crate::duty::{project_lead, SeatsDuty};
use crate::record::now_epoch;
use crate::team::{self, instead, stand_in, stand_ins_path as path};
use fleetd_infra::duty::{Call, CliAnswer};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

pub const USAGE: &str = "usage: fleet seat lead-handoff <seat> --project P --until <when> [--because TEXT] [--dry-run]\n       fleet seat lead-handoff --end --project P [--dry-run]\n  One project: <seat>, which must be of P, is asked, told and handed what P's lead is, until <when>. It gains no right.\n  P's own lead may, and a seat holding seats.manage.\nusage: fleet seat lead-handoff <seat> --house --until <when> [--because TEXT] [--dry-run] [--json]\n       fleet seat lead-handoff --house --end [--because TEXT] [--dry-run] [--json]\n  The whole house: every setting seats.lead_handoff_keys names moves to <seat>, the integrator's among them.";

/// The authored lead of `project`, or who stands in for it ([`instead`]). Never the answer to "who may".
pub fn lead_now(global: &Path, project: &str, now: f64) -> Result<Option<String>, String> {
    Ok(project_lead(global, project)?.map(|lead| instead(global, project, lead, now)))
}

/// Who may stand in for `lead` in `key`: the authored team's members and the agents whose own record names the project.
fn of_project(duty: &SeatsDuty, key: &str, lead: &str) -> Result<BTreeSet<String>, String> {
    let global = duty.fleet_global();
    let projects = team::registered(global)?;
    let authored = team::team_of(global, key, &team::home_policy(global)?)?;
    let members = authored.iter().flat_map(|t| &t.members).filter_map(|m| m["seat"].as_str().map(str::to_owned));
    let records = duty.register().members_map().map_err(|e| format!("the seat records do not read ({e})"))?;
    let gone = |r: &Map<String, Value>| ["retired", "archived"].iter().any(|k| r.get(*k).and_then(Value::as_bool) == Some(true));
    let recorded = records.iter().filter(|(_, r)| !gone(r)).filter(|(_, r)| {
        r.get("project").and_then(Value::as_str).and_then(|p| team::registered_as(&projects, p.trim())).is_some_and(|(k, _)| k == key)
    });
    Ok(members.chain(recorded.map(|(seat, _)| seat.clone()))
        .filter(|seat| !seat.eq_ignore_ascii_case(lead) && !crate::guest::is_guest(global, seat)).collect())
}

/// Put `record` in `key`'s place, or take the one there out; an ended record of any project goes with the write.
/// `seen`: the lead and the record a look decided on. Ok(false): another stands there by now, so nothing was written.
fn write(global: &Path, key: &str, record: Option<Value>, now: f64, seen: Option<(&str, Option<&Map<String, Value>>)>) -> Result<bool, String> {
    let _guard = team::registry_lock(global, team::LOCK_WAIT).map_err(|e| e.to_string())?;
    let mut doc = team::read_obj(&path(global))?.unwrap_or_default();
    if let Some((lead, held)) = seen {
        // A new lead's hand-over looks like no record at all to the old lead.
        if project_lead(global, key)?.as_deref() != Some(lead) || team::holding(global, &doc, key, lead, now).as_ref() != held {
            return Ok(false);
        }
    }
    // A manual hand-over can replace the mandate, never its outstanding cleanup. A stale automatic
    // opening cannot pass an end in progress, even though team::holding correctly sees no mandate.
    let pending = doc.get(key).and_then(|r| r.get("ending")).cloned();
    if seen.is_some() && pending.is_some() { return Ok(false); }
    doc.retain(|k, r| k != key && (r.get("ending").is_some() || r["until"].as_f64().is_some_and(|until| now < until)));
    doc.extend(record.map(|r| (key.to_owned(), r)));
    if let Some(end) = pending { doc.entry(key).or_insert_with(|| json!({}))["ending"] = end; }
    publish(global, &doc)
}

/// Caller holds the registry lock.
fn publish(global: &Path, doc: &Map<String, Value>) -> Result<bool, String> {
    let bytes = serde_json::to_vec_pretty(doc).map_err(|e| e.to_string())?;
    match fleetd_infra::fs::replace_atomic(&path(global), &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }) {
        Ok(()) | Err(fleetd_infra::fs::ReplaceError::PublishedButNotSynced(_)) => Ok(true),
        Err(fleetd_infra::fs::ReplaceError::NotPublished(e)) => Err(format!("{} was not written ({e})", path(global).display())),
    }
}

/// `fleet seat lead-handoff ... --project P`. `manages`: the caller holds seats.manage.
pub(crate) fn serve(duty: &SeatsDuty, call: &Call<'_>, rest: &[String], manages: bool) -> CliAnswer {
    let usage = |why: &str| CliAnswer::refuse(2, format!("fleet seat lead-handoff: {why}\n{USAGE}"));
    let (mut project, mut until, mut because, mut seats, mut end, mut dry) = (None, None, None, Vec::new(), false, false);
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        let slot = match word.as_str() {
            "--end" => { end = true; continue }
            "--dry-run" => { dry = true; continue }
            "--project" => &mut project,
            "--until" => &mut until,
            "--because" => &mut because,
            flag if flag.starts_with('-') => return usage(&format!("unknown flag {flag}")),
            seat => { seats.push(seat); continue }
        };
        let Some(value) = words.next().filter(|_| slot.is_none()) else { return usage(&format!("{word} wants one value, once")) };
        *slot = Some(value.as_str());
    }
    let Some(project) = project else { return usage("name the project with --project P, or say --house for the whole house") };
    let refuse = |why: String| CliAnswer::refuse(1, format!("fleet seat lead-handoff: refused - {why}; nothing was written"));
    let (global, now) = (duty.fleet_global(), now_epoch());
    let key = match team::registered(global) {
        Ok(projects) => match team::registered_as(&projects, project) {
            Some((key, _)) => key.clone(),
            None => return refuse(format!("no one project is registered as {project}")),
        },
        Err(why) => return refuse(format!("UNKNOWN: {why}")),
    };
    let lead = match project_lead(global, &key) {
        Ok(Some(lead)) => lead,
        Ok(None) => return refuse(format!("nobody leads {key}, so nobody can stand in; fleet team {key} shows its team")),
        Err(why) => return refuse(format!("UNKNOWN: {why}")),
    };
    let actor = call.caller_text("name").unwrap_or_default();
    if !manages && actor != lead {
        return refuse(format!("only {lead}, who leads {key}, or a seat holding seats.manage hands it over, and {} is neither", if actor.is_empty() { "the caller" } else { actor }));
    }
    if end {
        if !seats.is_empty() || until.is_some() { return usage("--end takes no seat and no --until"); }
        match stand_in(global, &key, &lead, now) {
            Ok(None) => return CliAnswer::out(0, vec![format!("{key}: nobody stands in for {lead}")]),
            Err(why) => return refuse(format!("UNKNOWN: {why}")),
            Ok(Some(_)) => {}
        }
        if dry { return CliAnswer::out(0, vec![format!("[dry-run] {key}: {lead} would answer for it again")]); }
        return match write(global, &key, None, now, None) {
            Ok(_) => CliAnswer::out(0, vec![format!("{key}: {lead} answers for it again")]),
            Err(why) => refuse(why),
        };
    }
    let ([seat], Some(until)) = (seats.as_slice(), until) else { return usage("name one seat and --until WHEN") };
    let until = match crate::lifecycle::parse_until(until, now, &crate::lifecycle::owner_zone(global)) {
        (Some(epoch), _) => epoch,
        (None, why) => return usage(&why.unwrap_or_default()),
    };
    let may = match of_project(duty, &key, &lead) {
        Ok(may) => may,
        Err(why) => return refuse(format!("UNKNOWN who is of {key}: {why}")),
    };
    let Some(seat) = may.iter().find(|name| name.eq_ignore_ascii_case(seat)) else {
        let named = if may.is_empty() { "nobody".to_owned() } else { may.iter().cloned().collect::<Vec<_>>().join(", ") };
        return refuse(format!("{seat} is not an agent of {key} beside its lead; who may stand in for {lead}: {named}"));
    };
    let because = because.map(str::trim).filter(|b| !b.is_empty()).unwrap_or("no reason given");
    let end_at = crate::wake::rest::epoch_ts(until);
    if dry { return CliAnswer::out(0, vec![format!("[dry-run] {seat} would stand in for {lead} in {key} until {end_at}")]); }
    let record = json!({"seat": seat, "lead": lead, "by": actor, "because": because, "at": now, "until": until});
    if let Err(why) = write(global, &key, Some(record), now, None) { return refuse(why); }
    let mut lines = vec![
        format!("{seat} stands in for {lead} in {key} until {end_at}: it is asked, told and handed what {lead} would be, and gains no right"),
        format!("to end it sooner: fleet seat lead-handoff --end --project {key}"),
    ];
    let body = format!("[ACT] @{seat} you stand in for {lead} in {key} until {end_at} ({because}): hand out its work and answer what is asked of its lead. You hold no right you did not hold before.");
    if !duty.seat_tell.as_ref().is_some_and(|tell| tell(seat, &body, &format!("seats/stand-in/{key}@{}", now as i64)).is_ok()) {
        lines.push(format!("{seat} was NOT told; tell it yourself"));
    }
    CliAnswer::out(0, lines)
}

/// The `by` of a record [`look`] wrote. Another hand's is never touched by it.
const BY: &str = "stand-in";
const EVERY: std::time::Duration = std::time::Duration::from_secs(60);
const KEEP_S: f64 = 900.0;
/// The most of the lead's open rows one row to its stand-in names.
const ROWS_NAMED: usize = 5;

/// The room (a row's project) and the identifying words of each ask or open row. Never infer its scope from the lead's home.
pub type Asks = Arc<dyn Fn(&str) -> Result<Vec<(String, String)>, String> + Send + Sync>;

/// (room, seat, openings): withdraws the standing rows that open so.
pub type Settle = Arc<dyn Fn(&str, &str, &[String]) -> Result<(), String> + Send + Sync>;

/// A missing or unreadable verdict proves neither readiness nor absence.
pub type Verdict = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Minutes a project's lead must take no turn before a stand-in answers for it (30 min).
pub const STAND_IN_AFTER_MIN: f64 = 30.0;

/// What the front binds.
pub struct Doors {
    /// Quiet minutes before a stand-in steps in (default [`STAND_IN_AFTER_MIN`] = 30 min; 0 disables in tests).
    pub after_min: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub asks: Asks,
    pub verdict: Verdict,
    /// Withdraws the standing rows of a room that call `seat` in ([`opens`]), once it no longer stands in.
    pub settle: Settle,
}

/// How the two rows [`look`] posts to its stand-in open.
fn opens(seat: &str, lead: &str, key: &str) -> [String; 2] {
    [format!("[ACT] @{seat} you stand in for {lead} in {key} until "), format!("[ACT] @{seat} this waits for {lead} too: ")]
}

/// Only the work left after routing has returned to the lead. No top-level `until` or `seat`:
/// even a crash before either call leaves no mandate. Both calls can be repeated (keyed FYI, idempotent withdrawal).
#[derive(serde::Serialize, serde::Deserialize)]
struct Ending {
    home: String,
    seat: String,
    lead: String,
    said: String,
    mark: String,
}

fn finish_end(duty: &SeatsDuty, doors: &Doors, key: &str, pending: &Value) -> Result<bool, String> {
    let end: Ending = serde_json::from_value(pending.clone()).map_err(|e| format!("stand-in end did not read: {e}"))?;
    let told = duty.room_post.as_ref().ok_or_else(|| "no room post door".to_owned())
        .and_then(|post| post(&end.home, &end.said, &end.mark));
    let settled = (doors.settle)(&end.home, &end.seat, &opens(&end.seat, &end.lead, key));
    told.and(settled)?;
    // A manual hand-over may have arrived during either call. Remove only this exact end.
    let global = duty.fleet_global();
    let _guard = team::registry_lock(global, team::LOCK_WAIT).map_err(|e| e.to_string())?;
    let mut doc = team::read_obj(&path(global))?.unwrap_or_default();
    let Some(row) = doc.get_mut(key).and_then(Value::as_object_mut) else { return Ok(false) };
    if row.get("ending") != Some(pending) { return Ok(false) }
    row.remove("ending");
    if row.is_empty() { doc.remove(key); }
    publish(global, &doc)
}

/// The newest sign in its own hooks that `seat` is at work: a tool call, or a turn that ended without an error (at its limit
/// a seat still opens turns, and each fails). One in the middle of a turn, on a long command say, is at work now.
fn last_turn(duty: &SeatsDuty, doors: &Doors, seat: &str, record: &Map<String, Value>, now: f64) -> Option<f64> {
    let (global, session) = (duty.fleet_global(), record.get("session")?.as_str()?);
    let (call, opened, ended) = crate::gather::hook_edges(global, session, now)?;
    if opened > ended && can(duty, doors, seat, now) { return Some(now) }
    [call, crate::gather::hook_turn_ended(global, session, now)].into_iter().flatten().reduce(f64::max)
}

/// A wall or rest rules a seat out independently of its verdict.
fn ruled_out(duty: &SeatsDuty, seat: &str, now: f64) -> bool {
    use crate::walldoor::Door;
    let global = duty.fleet_global();
    Door::new(global).held_shared().and_then(|held| Door::open_wall_in(&held, seat, now)).is_some()
        || crate::lead::reached(global, duty.chat_dir(), seat, now).as_deref() != Some(seat)
}

/// Whether `seat` is positively awake; None: its verdict was not read, which is evidence neither way.
fn awake(duty: &SeatsDuty, doors: &Doors, seat: &str, now: f64) -> Option<bool> {
    if ruled_out(duty, seat, now) { return Some(false) }
    let state = (doors.verdict)(seat).filter(|state| crate::state::held(state).is_some())?;
    Some(matches!(state.as_str(), crate::state::LISTENING | crate::state::WORKING))
}

/// A stand-in must be positively awake to step in.
fn can(duty: &SeatsDuty, doors: &Doors, seat: &str, now: f64) -> bool { awake(duty, doors, seat, now) == Some(true) }

/// One look at every project whose team names stand-ins. Ok(true): somebody stepped in, or an automatic stand-in ended.
/// A project that does not read does not keep the others from their look.
pub fn look(duty: &SeatsDuty, doors: &Doors, now: f64) -> Result<bool, String> {
    let policy = team::home_policy(duty.fleet_global())?;
    let projects = team::registered(duty.fleet_global())?;
    let looks: Vec<Result<bool, String>> = projects.keys()
        .map(|key| look_at(duty, doors, key, &projects, &policy, now).map_err(|why| format!("{key}: {why}"))).collect();
    looks.into_iter().try_fold(false, |changed, one| Ok(one? || changed))
}

fn look_at(duty: &SeatsDuty, doors: &Doors, key: &str, projects: &Map<String, Value>, policy: &team::Policy, now: f64) -> Result<bool, String> {
    let (global, after_min) = (duty.fleet_global(), (doors.after_min)());
    let doc = team::read_obj(&path(global))?.unwrap_or_default();
    if let Some(end) = doc.get(key).and_then(|r| r.get("ending")) {
        return finish_end(duty, doors, key, end);
    }
    let project = &projects[key];
    let Some(team) = team::team_at(global, key, project.get("path").and_then(Value::as_str).unwrap_or_default(), policy)? else { return Ok(false) };
    let (Some(lead), names) = (team.lead(), team.stand_ins()) else { return Ok(false) };
    let wish = if let Some((_, _, at)) = team.wish().filter(|(_, _, at)| now - *at as f64 > team::WISH_OLD_S) {
        // Once for each wish: the row is keyed by when it was written.
        let ask = format!("[ACT] What the owner wants from {key} this week was written over 7 days ago: {}. Still so? Write it again or remove it: `fleet team set {key} --expect {} --wish \"...\"|none --reason ... --apply`.", team::wish_line(global, &team).unwrap_or_default(), team.v);
        duty.seat_tell.as_ref().map_or(Ok(()), |tell| tell(&lead, &ask, &format!("seats/team-wish/{key}@{at}")))
    } else { Ok(()) };
    // Failure of the unrelated wish reminder must not keep a returned lead's stand-in active.
    let held = team::holding(global, &doc, key, &lead, now);
    if held.as_ref().map_or(names.is_empty(), |r| r.get("by").and_then(Value::as_str) != Some(BY)) { return wish.map(|()| false) }
    let record = duty.register().get_map(&lead).map_err(|e| e.to_string())?.unwrap_or_default();
    let last = last_turn(duty, doors, &lead, &record, now);
    let home = project.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(key);
    let room = |text: &str, mark: &str| duty.room_post.as_ref().ok_or("no room post door")?(home, text, mark);
    let ended = held.is_some();
    // What waits for the lead in this project now: an ask in a room of it, or an open row of it that is the lead's.
    // The lead's own open rows ("task/N of LEAD") count only while it is out: one between turns gets to them itself.
    let own = format!(" of {lead}");
    let waiting = || -> Result<Vec<(String, String)>, String> {
        if !team::registered_as(projects, home).is_some_and(|(k, _)| k == key) { return Ok(Vec::new()); }
        let rooms = projects.iter().map(|(k, p)| p.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(k));
        let away = ruled_out(duty, &lead, now) || (doors.verdict)(&lead).as_deref().and_then(crate::state::held) == Some(false);
        Ok((doors.asks)(&lead)?.into_iter().filter(|(room, ask)| {
            (away || !ask.ends_with(&own)) && !room.starts_with("dm-") && !room.starts_with("meld-") && crate::record::room_project(room, rooms.clone()).as_deref() == Some(home)
        }).collect())
    };
    let named = |asks: &[(String, String)]| {
        let mut rows = 0;
        let shown: Vec<_> = asks.iter().filter(|(_, ask)| { rows += usize::from(ask.ends_with(&own)); rows <= ROWS_NAMED || !ask.ends_with(&own) })
            .map(|(room, ask)| format!("{ask} in {room}")).collect();
        let more = asks.len() - shown.len();
        shown.join(", ") + &if more == 0 { String::new() } else { format!(", +{more} more (fab task list --owner {lead})") }
    };
    if let Some(held) = held {
        let time = |k: &str| held.get(k).and_then(Value::as_f64).unwrap_or(now);
        let (seat, since, until) = (held.get("seat").and_then(Value::as_str).unwrap_or_default(), time("at"), time("until"));
        let back = last.is_some_and(|turn| turn > since);
        let awake = (!back && after_min > 0.0 && names.iter().any(|n| n == seat)).then(|| awake(duty, doors, seat, now));
        // Unread is not "no": asked again, unrenewed, until its own term is nearly out; then it ends as below, and is told.
        if awake == Some(None) && until - now > 2.0 * EVERY.as_secs_f64() { return wish.map(|()| false) }
        if awake == Some(Some(true)) {
            wish?;
            let mut told: Vec<Value> = held.get("asks").and_then(Value::as_array).cloned().unwrap_or_default();
            let new: Vec<_> = waiting()?.into_iter().filter(|(_, ask)| !told.iter().any(|t| t == ask.as_str())).collect();
            if until - now >= KEEP_S / 2.0 && new.is_empty() { return Ok(false) }
            let mut kept = held.clone();
            if until - now < KEEP_S / 2.0 { kept.insert("until".into(), json!(now + KEEP_S)); }
            // Renew and check the mandate before posting, but spend no ask until the keyed post succeeds.
            if !write(global, key, Some(Value::Object(kept.clone())), now, Some((&lead, Some(&held))))? || new.is_empty() { return Ok(false) }
            room(&format!("[ACT] @{seat} this waits for {lead} too: {}. Answer it for {lead}.", named(&new)), &format!("seats/stand-in/{key}@{}/{}", since as i64, new[0].1))?;
            told.extend(new.iter().map(|(_, ask)| json!(ask)));
            let mut delivered = kept.clone();
            delivered.insert("asks".into(), Value::Array(told));
            return write(global, key, Some(Value::Object(delivered)), now, Some((&lead, Some(&kept))));
        }
        let said = if back { format!("{lead} took a turn, so it answers for {key} again") } else if awake == Some(None) { format!("whether {seat} can stand in for {lead} has not been read") } else { format!("{seat} cannot stand in for {lead} any more") };
        let end = json!(Ending {
            home: home.to_owned(), seat: seat.to_owned(), lead: lead.clone(),
            said: format!("[FYI] @{seat} {said}; you no longer stand in for it."),
            mark: format!("seats/stand-in-end/{key}@{}", since as i64),
        });
        if !write(global, key, Some(json!({"ending": end})), now, Some((&lead, Some(&held))))? { return Ok(false) }
        if !finish_end(duty, doors, key, &end)? { return Ok(false) }
    }
    wish?;
    let Some(quiet_s) = last.map(|turn| now - turn).filter(|quiet| after_min > 0.0 && *quiet > after_min * 60.0) else { return Ok(ended) };
    let asks = waiting()?;
    let Some(seat) = names.iter().filter(|_| !asks.is_empty()).find(|name| can(duty, doors, name, now)) else { return Ok(ended) };
    let how_many = if asks.len() == 1 { "1 ask waits".to_owned() } else { format!("{} asks wait", asks.len()) };
    let why = format!("{lead} took no turn for {} min and {how_many} for it", (quiet_s / 60.0) as i64);
    let record = json!({"seat": seat, "lead": lead, "by": BY, "because": why, "at": now, "until": now + KEEP_S,
        "asks": asks.iter().map(|(_, ask)| ask).collect::<Vec<_>>()});
    if !write(global, key, Some(record.clone()), now, Some((&lead, None)))? { return Ok(ended) }
    let mark = format!("seats/stand-in/{key}@{}", now as i64);
    let told = room(&format!("[ACT] @{seat} you stand in for {lead} in {key} until its next turn: {why} ({}). Answer them and hand out its work. You hold no right you did not hold before.", named(&asks)), &mark);
    if let Err(why) = told {
        // Roll back only the mandate we just wrote. The next look can ask again.
        write(global, key, None, now, Some((&lead, record.as_object())))?;
        return Err(why);
    }
    duty.seat_tell.as_ref().map_or(Ok(()), |tell| tell(&lead, &format!("[FYI] {seat} stands in for you in {key}: {why}. Your next turn ends it."), &mark))?;
    Ok(true)
}

struct Look(Arc<SeatsDuty>, Doors);

impl fleetd_bones::clock::Body for Look {
    fn run(&mut self, ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
        use fleetd_bones::clock::Outcome;
        ctx.wake_on(EVERY);
        match look(&self.0, &self.1, now_epoch()) {
            Ok(true) => Outcome::Changed,
            Ok(false) => Outcome::Unchanged,
            Err(why) => Outcome::Failed(why),
        }
    }
}

/// Look every minute on duty 5's clock.
pub fn mount(bones: &fleetd_bones::Bones, duty: Arc<SeatsDuty>, doors: Doors) -> Result<(), String> {
    bones.mount("timer:kernel:tick:stand-in", fleetd_bones::clock::Mount {
        inputs: Vec::new(),
        due_in: Some(EVERY),
        at_start: false,
        doc: "who stands in for a project's lead while it is out".to_owned(),
        body: Box::new(Look(duty, doors)),
    }).map_err(|e| format!("duty 2 stand-in: {e}"))
}
