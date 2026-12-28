//! THE COUNT is the task ledger's (`fleetd_tasks::health::left`), made here on every look and by nobody else: `fab task
//! health` prints the line from this same reading. It is bound by the front as [`Read`]: per project, whether a row of substance is open (one a seat could begin, or one a seat is at) and what kinds
//! of rows are left beside it. Upkeep is said by the label `upkeep` alone.
//!
//! THE REST. A project with no row of substance for `tasks.nothing_left_min` minutes is quiet. Each of its agents of the
//! dearest tier ([`DEAREST`] in the token board's tier table) that is between two turns, with no helper running and no row
//! of substance of its own in any project, is laid to rest: a derived rest that answers only (`rest::ANSWERS_ONLY`), so its
//! process stays and fleet's own nudges stop at the doors that read rests already (the goal prompt `fleetd-hooks
//! prompt_hold`, the idle wakes and assigned rows `health_read::seat_hold`, the goal re-arm, the mood asks `moodsub
//! held_aside`), and any message rings it (`rest::ANY_WORD`). A reading that does not read rests nobody. Another hand's
//! rest is never written over and never ended. Low quota is no reason here.
//!
//! IT ENDS at the first turn the agent takes, at a new row of substance in its project or of its own, when the rows, their
//! lanes or the agents do not read (unknown rests nobody), and with the switch off (`tasks.nothing_left_min` 0). The row's
//! owner, or the project's lead, is told of that row once if it was resting.
//!
//! NO FILLER. [`quiet`] is what the programs that hand out work ask: the offers' judge (`offer::Rules::held_why`, for a row
//! of upkeep), the lead's idle-teammate line (planlead.rs `idle_lines`) and the standing briefs (lanecap).
//!
//! THE OWNER IS TOLD ONCE, when every project that is not paused is quiet, outside `notify.quiet_hours`; again only after a
//! row of substance came and ended again.

use crate::bodies::{keep_record, num, read_record, text, Seams, Setting};
use crate::wake::rest::{self, RestRecord};
use crate::wake::Reader;
use crate::SeatsDuty;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

/// The `by` of a rest this pass wrote.
pub const BY: &str = "nothing-left";
pub const ROLE: &str = "derived";
pub const RECORD: &str = "nothing-left.json";
/// Minutes a project has no row of substance before its dearest seats rest (formerly `tasks.nothing_left_min`).
const NOTHING_LEFT_MIN: f64 = 30.0;
pub const NIGHT_KEY: &str = "notify.quiet_hours";
const NIGHT_DEFAULT: &str = "01:00-09:00";
/// The tier word of the subscriptions paid for by the month, the dearest agents (the token board's tier table).
pub const DEAREST: &str = "paced";
/// A record older than this says nothing: the pass that keeps it no longer runs.
const STALE_S: f64 = 600.0;
/// A push nobody took is asked again after this long.
const PUSH_AGAIN_S: f64 = 3600.0;

/// What is open in one project.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Kinds {
    /// A row that a seat could begin, or is at.
    pub substance: bool,
    pub person: bool,
    pub event: bool,
    pub upkeep: bool,
    pub paused: bool,
    /// The newest row a seat could begin: (id, title, owner).
    pub newest: Option<(String, String, String)>,
}

/// The ledger's answer: every project that has a row, open or ended, and who owns a row of substance (in lower case).
#[derive(Clone, Debug, Default)]
pub struct Left {
    pub projects: BTreeMap<String, Kinds>,
    pub busy: BTreeSet<String>,
}

/// What the front binds: the ledger's count, a project's one registered name, and the push
/// to the owner (title, text) -> whether it left.
#[derive(Clone)]
pub struct Doors {
    pub read: Read,
    pub project: Arc<dyn Fn(&str) -> String + Send + Sync>,
    pub push: Push,
}

pub type Read = Arc<dyn Fn(f64) -> Result<Left, String> + Send + Sync>;
pub type Push = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// One agent of the dearest tier at a look.
#[derive(Clone, Copy, Debug)]
pub struct Agent {
    /// Its project has been quiet for the minutes set.
    pub quiet: bool,
    /// It owns a row of substance in some project.
    pub owes: bool,
    /// It is between two turns and no helper of its runs; None: that does not read.
    pub idle: Option<bool>,
    pub rest: Stands,
    /// Since when it has been idle, as these looks saw it.
    pub idle_s: f64,
}

/// The rest an agent stands at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stands {
    None,
    Ours,
    /// Another hand's, or a record that does not read.
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    Rest,
    End(&'static str),
    Leave,
}

const WORK: &str = "there is work again";
const TURN: &str = "it was given a turn";

/// THE RULE. Whatever does not read, or is not proven idle, is left as it is; a rest of ours ends at any sign of work.
pub fn decide(a: Agent, after_s: f64) -> Act {
    match (a.rest, a.idle) {
        (Stands::Other, _) => Act::Leave,
        (Stands::Ours, _) if !a.quiet || a.owes => Act::End(WORK),
        (Stands::Ours, Some(false)) => Act::End(TURN),
        (Stands::None, Some(true)) if a.quiet && !a.owes && a.idle_s >= after_s => Act::Rest,
        _ => Act::Leave,
    }
}

/// Whether nothing but upkeep and waiting rows has been left of `project` (its one registered name) for the minutes set. A
/// record that is absent, old or does not read says no.
pub fn quiet(global: &Path, project: &str, now: f64) -> bool {
    let Ok(Some(doc)) = read_record(&global.join(".state").join(RECORD)) else { return false };
    doc["at"].as_f64().is_some_and(|at| (now - at).abs() <= STALE_S)
        && doc["quiet"].as_array().is_some_and(|names| names.iter().any(|n| n.as_str() == Some(project)))
}

/// Whether `now` is inside the owner's quiet hours, "HH:MM-HH:MM" on his clock (`away.ending_tz`); an empty word sets none,
/// one that does not read is the shipped one.
fn night(word: &str, zone: &str, now: f64) -> bool {
    fn minutes(t: &str) -> Option<i64> {
        let (h, m) = t.trim().split_once(':')?;
        let (h, m) = (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?);
        ((0..24).contains(&h) && (0..60).contains(&m)).then_some(h * 60 + m)
    }
    let span = |w: &str| w.split_once('-').and_then(|(a, b)| Some((minutes(a)?, minutes(b)?)));
    if word.trim().is_empty() {
        return false;
    }
    let Some((from, to)) = span(word).or_else(|| span(NIGHT_DEFAULT)) else { return true };
    let zone = fleetd_infra::time::Zone::load(Path::new("/usr/share/zoneinfo"), zone).unwrap_or_else(|_| fleetd_infra::time::Zone::local());
    let at = (now as i64 + zone.offset_at(now as i64)).rem_euclid(86_400) / 60;
    if from <= to { from <= at && at < to } else { at >= from || at < to }
}

/// The push: what is left, by kind, in two plain sentences.
fn words(left: &Left, resting: bool) -> (String, String) {
    let any = |of: fn(&Kinds) -> bool| left.projects.values().any(of);
    let kinds: Vec<&str> = [
        (any(|k| k.person), "waits for your word"),
        (any(|k| k.event), "waits for a date or an event"),
        (any(|k| k.upkeep), "is upkeep"),
        (any(|k| k.paused), "belongs to a project you paused"),
    ].into_iter().filter_map(|(is, what)| is.then_some(what)).collect();
    let what = match kinds.as_slice() {
        [] => "No task is open.".to_owned(),
        [one] => format!("What is still open {one}."),
        [head @ .., last] => format!("What is still open {} or {last}.", head.join(", ")),
    };
    let agents = if resting { "Your most expensive agents are resting" } else { "Your most expensive agents rest as soon as they are idle" };
    ("Everything on the list is done".to_owned(), format!("{what} {agents}, and any message or new task wakes them."))
}

struct Dear {
    name: String,
    project: String,
    record: Arc<Map<String, Value>>,
}

/// The pass, on the reserve park's clock (`bones.reserve_park.look_s`).
pub struct Watch {
    pub duty: Arc<SeatsDuty>,
    pub seams: Seams,
    pub doors: Doors,
}

impl Watch {
    fn setting(&self) -> &Setting {
        &self.seams.setting
    }

    /// The agents of the dearest tier that are in the list, in a project.
    fn dearest(&self) -> Result<Vec<Dear>, String> {
        let table = crate::tiers::load_tier_table_shared(self.duty.fleet_global());
        let register = self.duty.seat_register();
        let mut out = Vec::new();
        for name in register.names().map_err(|e| e.to_string())? {
            let Ok(Some(record)) = self.duty.cached_seat_record(&register, &name) else { continue };
            if record.get("error").is_some_and(|v| !v.is_null()) || record.get("archived").and_then(Value::as_bool) == Some(true)
                || crate::tiers::seat_tier(&table, &name, &record) != Some(DEAREST) {
                continue;
            }
            let Some(project) = record.get("project").and_then(Value::as_str).filter(|p| !p.trim().is_empty()) else { continue };
            out.push(Dear { project: (self.doors.project)(project), name, record });
        }
        Ok(out)
    }

    /// Whether `now` is in his quiet hours.
    fn asleep(&self, now: f64) -> bool {
        let word = match self.setting()(NIGHT_KEY) { Value::Null => NIGHT_DEFAULT.to_owned(), v => v.as_str().unwrap_or("").to_owned() };
        night(&word, &text(self.setting(), "away.ending_tz"), now)
    }

    /// The news of the climbs (crate::climbnews), on this clock and through this push: not in his quiet hours, nor during a call.
    pub(crate) fn climbs(&self, now: f64) -> Vec<String> {
        let quiet_s = num(self.setting(), "console.voice_quiet_end_min", 10.0).max(1.0) * 60.0;
        let hold = self.asleep(now) || fleetd_infra::oncall::call_is_open(self.duty.state_root(), now as u64, quiet_s as u64, 0);
        crate::climbnews::look(self.duty.fleet_global(), &*self.doors.push, hold, now)
    }

    fn stands(&self, seat: &str, now: f64) -> Stands {
        match crate::wake::read::rest_record(self.duty.fleet_global(), seat) {
            Reader::Absent => Stands::None,
            Reader::Read(rec) if rest::over(&rec, now) => Stands::None,
            Reader::Read(rec) if ours(&rec) => Stands::Ours,
            _ => Stands::Other,
        }
    }

    fn end(&self, seat: &str, why: &str, now: f64) -> Option<String> {
        rest::end(self.duty.fleet_global(), seat, BY, ROLE, Some(why), now).err().map(|e| format!("{seat}'s rest not ended: {e}"))
    }

    /// One look. -> what did not read or was not done.
    pub fn look(&self, now: f64) -> Vec<String> {
        let path = self.duty.fleet_global().join(".state").join(RECORD);
        let mut whys = Vec::new();
        let doc = match read_record(&path) {
            Ok(doc) => doc.unwrap_or_else(|| json!({})),
            // The next look starts from nothing: no project quiet, and the owner not owed a push for a day he heard of.
            Err(why) => {
                whys.push(format!("{RECORD} did not read ({why})"));
                json!({})
            }
        };
        let times = |key: &str| -> BTreeMap<String, f64> {
            doc[key].as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), v.as_f64()?))).collect()
        };
        let (mut since, mut idle, mut rested) = (times("since"), times("idle"), times("rested"));
        let after_s = NOTHING_LEFT_MIN * 60.0;
        // Every rest of ours ends, and the minutes start anew.
        let all_up = |why: &str, mut whys: Vec<String>| {
            let named = self.duty.seat_register().names().unwrap_or_default();
            for seat in rested.keys().cloned().chain(named).collect::<BTreeSet<_>>().iter().filter(|s| self.stands(s, now) == Stands::Ours) {
                whys.extend(self.end(seat, why, now));
            }
            let mut kept = json!({"v": 1, "armed": doc["armed"] == json!(true)});
            if !doc["told"].is_null() { kept["told"] = doc["told"].clone(); }
            if doc.get("v").is_some() || !rested.is_empty() { whys.extend(keep_record(&path, &kept).err()); }
            whys
        };
        // Counted on every look, with the switch off too: `fab task health` answers from this one count.
        let count = (self.doors.read)(now);
        if after_s <= 0.0 {
            return all_up("the switch is off", whys);
        }
        let read = count.and_then(|left| Ok((left, self.dearest()?)));
        let (left, dear) = match read {
            Ok(read) => read,
            Err(why) => {
                whys.push(format!("what is left did not read ({why})"));
                return all_up("whether work is left does not read", whys);
            }
        };
        since.retain(|p, _| left.projects.get(p).is_some_and(|k| !k.substance));
        for (project, _) in left.projects.iter().filter(|(_, k)| !k.substance) {
            since.entry(project.clone()).or_insert(now);
        }
        let quiet: BTreeSet<&String> = since.iter().filter(|(_, at)| now - **at >= after_s).map(|(p, _)| p).collect();
        let armed = left.projects.values().any(|k| k.substance) || doc["armed"] == json!(true);

        // Turns are read only where a rest could begin or stands.
        let asked: Vec<(&str, &Map<String, Value>)> = dear.iter().filter(|d| since.contains_key(&d.project) || rested.contains_key(&d.name))
            .map(|d| (d.name.as_str(), d.record.as_ref())).collect();
        let turns = crate::atrest::idle_of(&self.duty, &asked, now);
        idle.retain(|seat, _| dear.iter().any(|d| d.name == *seat && since.contains_key(&d.project)));
        let mut woken = BTreeSet::new();
        for d in &dear {
            let seat = &d.name;
            let stands = self.stands(seat, now);
            let turn = turns.get(seat.as_str()).copied().flatten();
            // A rest of ours that another hand ended counts as a turn: it rests again only once idle for the minutes set.
            if stands != Stands::Ours && rested.remove(seat).is_some() || turn == Some(false) {
                idle.remove(seat);
            }
            if since.contains_key(&d.project) && turn == Some(true) {
                idle.entry(seat.clone()).or_insert(now);
            }
            let agent = Agent {
                quiet: quiet.contains(&d.project), owes: left.busy.contains(&seat.to_ascii_lowercase()), idle: turn, rest: stands,
                idle_s: idle.get(seat).map_or(0.0, |at| now - at),
            };
            match decide(agent, after_s) {
                Act::Leave => {}
                Act::End(why) => match self.end(seat, why, now) {
                    Some(e) => whys.push(e),
                    None => {
                        rested.remove(seat);
                        idle.remove(seat);
                        if why == WORK { woken.insert(seat.clone()); }
                    }
                },
                Act::Rest => {
                    let extra = [rest::ANSWERS_ONLY, rest::ANY_WORD].into_iter().map(|k| (k.to_owned(), json!(true))).collect();
                    let because = "nothing is left to do in its project but upkeep and what waits";
                    match rest::mark_with(self.duty.fleet_global(), seat, because, BY, ROLE, None, now, extra) {
                        Ok(rec) => { rested.insert(seat.clone(), rec.at); }
                        Err(e) => whys.push(format!("{seat} not laid to rest: {e}")),
                    }
                }
            }
        }
        // A seat that left the list or the tier keeps no rest of ours.
        for seat in rested.keys().filter(|s| !dear.iter().any(|d| d.name == **s)).cloned().collect::<Vec<_>>() {
            if self.stands(&seat, now) == Stands::Ours { whys.extend(self.end(&seat, "it is no agent of the dearest tier now", now)); }
            rested.remove(&seat);
        }
        whys.extend(self.tell_of_work(&left, &woken));

        let mut next = json!({"v": 1, "armed": armed});
        for (key, map) in [("since", &since), ("idle", &idle), ("rested", &rested)] {
            if !map.is_empty() { next[key] = json!(map); }
        }
        if !quiet.is_empty() {
            next["quiet"] = json!(quiet);
            next["at"] = json!(now);
        }
        let done = left.projects.iter().any(|(_, k)| !k.paused) && left.projects.keys().all(|p| quiet.contains(p));
        let waits = doc["asked"].as_f64().is_some_and(|at| now - at < PUSH_AGAIN_S);
        if armed && done && !self.asleep(now) && !waits {
            // Written before the push: a crash between the two repeats nothing.
            next["armed"] = json!(false);
            if let Err(e) = keep_record(&path, &next) {
                whys.push(format!("the owner was not told, for {RECORD} was not written ({e})"));
                return whys;
            }
            let resting = !rested.is_empty() && dear.iter().all(|d| rested.contains_key(&d.name) || turns.get(d.name.as_str()).copied().flatten().is_none());
            let (title, body) = words(&left, resting);
            if (self.doors.push)(&title, &body) {
                next["told"] = json!(now);
            } else {
                (next["armed"], next["asked"]) = (json!(true), json!(now));
                whys.push("the owner's push was not taken".to_owned());
            }
        } else if armed && done {
            next["asked"] = doc["asked"].clone();
        }
        if next.get("told").is_none() && !doc["told"].is_null() {
            next["told"] = doc["told"].clone();
        }
        whys.extend(keep_record(&path, &next).err().map(|e| format!("{RECORD} not written ({e})")));
        whys
    }

    /// The new row that ended a rest is told to the agent it is for, if that one was resting: its owner, else its project's lead.
    fn tell_of_work(&self, left: &Left, woken: &BTreeSet<String>) -> Vec<String> {
        let Some(tell) = self.seams.tell.as_ref().filter(|_| !woken.is_empty()) else { return Vec::new() };
        let global = self.duty.fleet_global();
        left.projects.iter().filter_map(|(project, kinds)| {
            let (id, title, owner) = kinds.newest.as_ref()?;
            let lead = || crate::standin::lead_now(global, project, crate::record::now_epoch()).ok().flatten();
            let to = Some(owner.clone()).filter(|o| !o.is_empty()).or_else(lead)?;
            let seat = woken.iter().find(|w| w.eq_ignore_ascii_case(&to))?;
            let line = format!("[ACT] {id} is new work in {project}: {title}. You were resting, for nothing was left to do: begin it, or hand it on.");
            tell(seat, &line, &format!("nothing-left/{id}/{seat}")).err().map(|e| format!("{seat} was not told of {id} ({e})"))
        }).collect()
    }
}

/// A rest this pass wrote.
fn ours(rec: &RestRecord) -> bool {
    rec.by == BY && rec.role.as_deref() == Some(ROLE)
}
