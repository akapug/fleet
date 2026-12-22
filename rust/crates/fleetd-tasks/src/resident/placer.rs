//! WHAT IT DOES HERE:
//!
//!   sub `timer:kernel:sub:placer`  each event of those four kinds is folded into the window (`places.placer_window_s`),
//!   and each due key opens one obligation, at most `FIRES_PER_PASS` a pass, once per key.
//!   remedy `place-a-row`          `Placer::run` on the obligation's event through [`Live`]: one bounded proposal
//!   (`places.placer_rows` listed rows per freed lane), each act through the door.
//!
//! THE BOOK. The `places` projection `fleet q places` reads is still crate::books::places (the record and the door's
//! ledger at read time); this resident shares the same ledger (it folds the lines the kernel hands it as a Ledger
//! input, and placebook tails the same file into `place.outcome`) and the same placer header, now with the real window
//! and row bound.

use super::{secs, values, values_arc, Tell};
use crate::places::{Clause, Outcome};
use crate::placer::{self, ActCall, ActOut, Deliver, Door, Event, Head, Knobs, Listed, Placed, Placer, Room, RowView, Unread};
use crate::record::Record;
use crate::settings::Settings;
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome as Step};
use fleetd_bones::kernel::{Answer, Breach, Obligation};
use fleetd_bones::{Bones, Opener};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const SUB: &str = "timer:kernel:sub:placer";
pub const REMEDY: &str = "place-a-row";
const OBLIGATION: &str = "placer/";
const PLACER: &str = "placer";
/// The most event keys one pass fires, so a first sweep over a long history is bounded and the rest stays due.
const FIRES_PER_PASS: usize = 8;
const RETRY_S: u64 = 60;

/// One seat's lanes at one instant, or why they did not read (the front's light census, `lane_census::seat_rows`).
pub type LaneRead = Arc<dyn Fn(&str, f64) -> Result<Vec<Value>, String> + Send + Sync>;
/// Each registered seat's role and project (duty 2's register); Err is the register not reading.
pub type SeatFacts = Arc<dyn Fn() -> Result<BTreeMap<String, Option<String>>, String> + Send + Sync>;
/// Each seat's free lanes and running helpers (duty 10's headroom over the fresh slots memos).
pub type Headroom =
    Arc<dyn Fn() -> Result<BTreeMap<String, super::idleseat::SeatHeadroom>, String> + Send + Sync>;
/// A seat's declared lanes, or why they did not read (duty 10's capacity resolver, `Inputs::limit`).
pub type Declared = Arc<dyn Fn(&str) -> Result<i64, String> + Send + Sync>;
/// How old a lane census may be before it is a stale sensor (`places.sensor_max_age_s`), or None to take the default.
pub type SensorAge = Arc<dyn Fn() -> Option<f64> + Send + Sync>;

/// What the composition binds.
pub struct Binds {
    pub lanes: LaneRead,
    pub seats: SeatFacts,
    pub headroom: Headroom,
    pub declared: Declared,
    pub tell: Tell,
    /// `places.sensor_max_age_s` as the front reads it; None takes the shipped default.
    pub sensor_age_s: Option<SensorAge>,
}

impl Binds {
    fn clone_for(&self) -> Binds {
        Binds {
            lanes: Arc::clone(&self.lanes),
            seats: Arc::clone(&self.seats),
            headroom: Arc::clone(&self.headroom),
            declared: Arc::clone(&self.declared),
            tell: Arc::clone(&self.tell),
            sensor_age_s: self.sensor_age_s.as_ref().map(Arc::clone),
        }
    }

    fn sensor_max_age_s(&self) -> f64 {
        self.sensor_age_s.as_ref().and_then(|read| read()).unwrap_or(crate::places::SENSOR_MAX_AGE_S)
    }
}

#[derive(Default)]
struct State {
    events: BTreeMap<String, Event>,
    /// The keys fired, so a key fires once; pruned to the keys still due.
    fired: BTreeMap<String, ()>,
    claims: BTreeMap<String, String>,
    placed: BTreeMap<String, (String, String, f64)>,
}

fn refs_of(rec: &Map<String, Value>) -> Vec<String> {
    rec.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

fn held_by(refs: &[String]) -> Option<String> {
    refs.iter().find_map(|r| r.strip_prefix(crate::verbs::CLAIM_REF).map(str::to_owned))
}

fn put(state: &mut State, key: String, event: Event, window: f64) {
    let cut = event.at - window;
    state.events.insert(key, event);
    state.events.retain(|_, e| e.at >= cut);
}

fn apply(state: &mut State, evtype: &str, at: f64, data: &Value, window: f64) {
    match evtype {
        "capacity.generation" => {
            let generation = data.get("generation").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| at.to_string());
            put(state, format!("capacity/{generation}@{}", at as i64),
                Event { key: String::new(), kind: "capacity-generation".into(), at, row: String::new(), project: String::new(), seat: String::new() },
                window);
        }
        "follow.record" => {
            let Some(rec) = data.as_object() else { return };
            let rid = rec.get("id").and_then(Value::as_str).unwrap_or("");
            if rid.is_empty() {
                return;
            }
            let refs = refs_of(rec);
            let closed = crate::record::closed(rec);
            if !closed && refs.iter().any(|r| r == crate::places::LIST_REF) {
                put(state, format!("listed/{rid}@{}", at as i64),
                    Event { key: String::new(), kind: "listed".into(), at, row: rid.to_owned(),
                        project: crate::verbs::tagged_project(rec).unwrap_or("").to_owned(), seat: String::new() },
                    window);
            }
            let before = state.placed.remove(rid);
            if let Some(p) = rec.get("placed").and_then(Value::as_object).filter(|_| !closed) {
                let text = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
                state.placed.insert(rid.to_owned(), (text("seat"), text("state"), p.get("until").and_then(Value::as_f64).unwrap_or(0.0)));
            }
            let holder = if closed { None } else { held_by(&refs) };
            let was = match &holder {
                Some(seat) => state.claims.insert(rid.to_owned(), seat.clone()),
                None => state.claims.remove(rid),
            };
            let lapsed = |was: &str| before.as_ref().is_some_and(|(seat, st, until)| seat == was && st == "placed" && *until <= at);
            if let Some(seat) = was.filter(|was| Some(was) != holder.as_ref() && !lapsed(was)) {
                put(state, format!("free/{seat}/{rid}@{}", at as i64),
                    Event { key: String::new(), kind: "free".into(), at, row: rid.to_owned(), project: String::new(), seat },
                    window);
            }
        }
        "lane.ended" => {
            if data.get("finished").and_then(Value::as_bool) != Some(true) {
                return;
            }
            let (Some(seat), Some(lane)) = (data.get("seat").and_then(Value::as_str), data.get("lane").and_then(Value::as_str)) else { return };
            // The lane's own end, when it carries one: the event is heard now, the lane ended then.
            let at = data.get("at").and_then(Value::as_f64).unwrap_or(at);
            put(state, format!("free/{seat}/{lane}@{}", at as i64),
                Event { key: String::new(), kind: "free".into(), at, row: String::new(), project: String::new(), seat: seat.to_owned() },
                window);
        }
        _ => {}
    }
}

struct KnobRead {
    projects: Vec<String>,
    role: String,
    briefs: Vec<String>,
    window_s: f64,
    rows: i64,
}

impl KnobRead {
    fn of(v: &Map<String, Value>) -> Result<KnobRead, String> {
        use crate::settings::{count, list, number, text};
        Ok(KnobRead {
            projects: list(v, "places.projects", &[])?,
            role: text(v, "places.placer_role", "seat-manager")?,
            briefs: list(v, "places.briefs", &[])?,
            window_s: number(v, "places.placer_window_s", 900.0, 60.0, 86_400.0)?,
            rows: count(v, "places.placer_rows", 3, 0, 50)? as i64,
        })
    }

    fn knobs(&self) -> Knobs<'_> {
        Knobs { projects: &self.projects, role: &self.role, briefs: &self.briefs, window_s: self.window_s, rows: self.rows }
    }
}

struct Live<'a> {
    b: &'a Binds,
    tasks: &'a crate::Tasks,
    st: Settings,
    now: f64,
    /// The rows this door read for claims, once (the record's fold at this event).
    rows: Result<Vec<Value>, String>,
    /// The seat's light lane census, read once per event (the door's room and the act's room read one answer).
    census: Mutex<BTreeMap<String, Result<Vec<Value>, String>>>,
}

impl Live<'_> {
    fn rows(&self) -> Result<&Vec<Value>, String> {
        self.rows.as_ref().map_err(Clone::clone)
    }

    fn record(&self, id: &str) -> Option<Map<String, Value>> {
        self.rows().ok()?.iter().find(|r| r.get("id").and_then(Value::as_str) == Some(id))?.as_object().cloned()
    }

    /// The seat's light lane census, or why it did not read: the front's read of the seat's fresh slots memo and the
    /// running verdicts duty 10 owns. The room and the act read this one answer, so a door act and its room agree.
    fn census(&self, seat: &str) -> Result<Vec<Value>, String> {
        let mut census = self.census.lock().unwrap_or_else(|e| e.into_inner());
        census.entry(seat.to_owned()).or_insert_with(|| (self.b.lanes)(seat, self.now)).clone()
    }
}

impl Door for Live<'_> {
    fn now(&self) -> f64 {
        self.now
    }

    fn act(&mut self, call: &ActCall<'_>) -> ActOut {
        let tasks = self.tasks;
        let kind = call.seat.map(|seat| match self.census(seat) {
            Ok(lanes) if !lanes.is_empty() => "hooked".to_owned(),
            _ => "hookless".to_owned(),
        }).unwrap_or_default();
        let clause = Clause {
            act: call.act.to_owned(),
            id: call.id.to_owned(),
            seat: call.seat.map(str::to_owned),
            role: call.role.to_owned(),
            revision: call.revision.to_owned(),
            why: call.why.to_owned(),
            by: PLACER.to_owned(),
            at: self.now,
            kind,
            declared: call.seat.and_then(|seat| (self.b.declared)(seat).ok()),
            wait_for: None,
        };
        if let Some(seat) = call.seat {
            let _ = self.census(seat);
        }
        let outcome = tasks.with_record(|record: &mut Record| {
            record.refresh()?;
            // The census bound: the judgement reads room from it, and again under the lock with the claims as they stand.
            // A census that did not read is still bound, as its Err, so the refusal names the reason, not "no census".
            let census = match call.seat {
                Some(seat) => self.census(seat),
                None => Err(String::new()),
            };
            let census = if call.seat.is_some() { crate::places::Census::Read(&census) } else { crate::places::Census::None };
            crate::places::perform_with_census(record, &self.st, &clause, census)
        });
        match outcome {
            Ok(Outcome::Acted { line, key }) => {
                // The act wrote the row: read the record as it stands now, not the snapshot the act began from
                // (the placement it just wrote is what the seat is told about).
                let placed = match tasks.with_record(|record: &mut Record| {
                    record.refresh()?;
                    Ok(record.get(call.id).cloned())
                }) {
                    Ok(Some(rec)) => crate::verbs::obj(&rec, "placed").map(|p| Placed {
                        seat: p.get("seat").and_then(Value::as_str).unwrap_or("").to_owned(),
                        key: p.get("key").and_then(Value::as_str).unwrap_or(&key).to_owned(),
                        role: p.get("role").and_then(Value::as_str).unwrap_or("").to_owned(),
                        state: p.get("state").and_then(Value::as_str).unwrap_or("").to_owned(),
                        why: p.get("why").and_then(Value::as_str).unwrap_or("").to_owned(),
                        until: p.get("until").and_then(Value::as_f64).unwrap_or(0.0),
                        at: p.get("at").and_then(Value::as_f64).unwrap_or(self.now),
                    }),
                    _ => None,
                };
                ActOut { ok: true, outcome: "placed".into(), refusal: String::new(), why: line, row: call.id.to_owned(), placed }
            }
            Ok(Outcome::Same(line)) => ActOut {
                ok: true,
                outcome: "unchanged".into(),
                refusal: String::new(),
                why: line,
                row: call.id.to_owned(),
                placed: None,
            },
            Ok(Outcome::Refused(name, why)) => refused(call.id, name, &why),
            Err(why) => refused(call.id, "bad-call", &why),
        }
    }

    fn row(&self, id: &str) -> Option<RowView> {
        let rec = self.record(id)?;
        let placed = crate::verbs::obj(&rec, "placed").map(|p| Placed {
            seat: p.get("seat").and_then(Value::as_str).unwrap_or("").to_owned(),
            key: p.get("key").and_then(Value::as_str).unwrap_or("").to_owned(),
            role: p.get("role").and_then(Value::as_str).unwrap_or("").to_owned(),
            state: p.get("state").and_then(Value::as_str).unwrap_or("").to_owned(),
            why: p.get("why").and_then(Value::as_str).unwrap_or("").to_owned(),
            until: p.get("until").and_then(Value::as_f64).unwrap_or(0.0),
            at: p.get("at").and_then(Value::as_f64).unwrap_or(0.0),
        });
        Some(RowView { id: id.to_owned(), refs: refs_of(&rec), placed })
    }

    fn listed(&self, project: &str) -> Vec<Listed> {
        let Ok(rows) = self.rows() else { return Vec::new() };
        let rank = placer::FoldRank::new(rows, self.now);
        // A nominating row's own rank is the door's; this rank holds no nomination, as family-lanes reads it.
        let named = rank.next_up("", &[project.to_owned()]);
        let mut out: Vec<Listed> = named
            .into_iter()
            .filter_map(|id| {
                let rec = rows.iter().find(|r| r.get("id").and_then(Value::as_str) == Some(id.as_str()))?.as_object()?;
                Some(Listed {
                    id,
                    priority: rec.get("priority").and_then(Value::as_str).map(str::to_owned),
                    due: crate::record::f(rec, "due"),
                    listed_at: crate::record::f(rec, "created").unwrap_or(0.0),
                    tip: rec.get("tip").and_then(Value::as_str).map(str::to_owned),
                })
            })
            .collect();
        // The rank's own order (placer::rank_listed): priority, then due, then age, then id.
        let ranks = ["P0", "P1", "P2", "P3"];
        out.sort_by(|a, b| {
            let key = |r: &Listed| {
                let pri = ranks.iter().position(|p| r.priority.as_deref() == Some(*p)).unwrap_or(ranks.len());
                (pri, r.due.is_none(), r.due.unwrap_or(0.0).to_bits(), r.listed_at.to_bits(), r.id.clone())
            };
            key(a).cmp(&key(b))
        });
        out
    }

    fn headroom(&mut self, seat: &str) -> Result<Head, String> {
        let map = (self.b.headroom)()?;
        match map.get(seat) {
            None => Err(format!("no headroom reads {seat}")),
            Some(h) => match h.free_lanes {
                Some(free) if free > 0 => Ok(Head { state: "OK".into(), why: String::new() }),
                Some(free) => Ok(Head { state: "FULL".into(), why: format!("{free} free lane(s)") }),
                None => Ok(Head { state: "UNKNOWN".into(), why: format!("{seat}'s free lanes did not read") }),
            },
        }
    }

    fn role_of(&self, seat: &str) -> Result<String, Unread> {
        let map = (self.b.seats)().map_err(|_| Unread)?;
        match map.get(seat) {
            None => Err(Unread),
            Some(role) => Ok(role.clone().unwrap_or_default()),
        }
    }

    /// The room `act` would judge: the census the front's light read answers, the seat's claim budget, and the claims
    /// the record holds for it now. A seat whose census does not read is refused `stale-sensor` by name.
    fn room(&self, seat: &str) -> Room {
        let census = match self.census(seat) {
            Ok(census) => census,
            Err(why) => return Room { ok: false, free: 0, declared: 0, claims: Vec::new(), refusal: "stale-sensor".into(), why },
        };
        let declared = match (self.b.declared)(seat) {
            Ok(n) => n,
            Err(why) => return Room { ok: false, free: 0, declared: 0, claims: Vec::new(), refusal: "unknown-occupancy".into(), why },
        };
        let claims = self.claims_of(seat);
        crate::places::room_facts(&census, seat, &claims, declared, self.now, self.b.sensor_max_age_s()).room
    }

    fn claims_of(&self, seat: &str) -> Vec<String> {
        let Ok(rows) = self.rows() else { return Vec::new() };
        let running: std::collections::BTreeSet<String> = match self.census(seat) {
            Ok(lanes) => lanes.iter().filter(|l| l.get("running").and_then(Value::as_bool) == Some(true))
                .filter_map(|l| l.get("row").and_then(Value::as_str)).filter(|r| !r.is_empty()).map(str::to_owned).collect(),
            Err(_) => Default::default(),
        };
        let mut out: Vec<String> = rows
            .iter()
            .filter_map(Value::as_object)
            .filter(|r| !crate::record::closed(r))
            .filter(|r| held_by(&refs_of(r)).as_deref() == Some(seat))
            .filter(|r| {
                let id = r.get("id").and_then(Value::as_str).unwrap_or("");
                crate::places::door_claim(r, Some(seat)).is_none_or(|live| running.contains(id) || !crate::places::lapsed(live, self.now))
            })
            .filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        out.sort();
        out
    }

    fn shape_refusal(&self, seat: &str, id: &str, refs: &[String]) -> Option<String> {
        placer::shape_refusal_of(seat, id, refs, &self.st.strong_families)
    }

    fn deliver(&mut self, seat: &str, text: &str, key: &str) -> Option<Deliver> {
        match (self.b.tell)(seat, text, key) {
            Ok(()) => None,
            Err(why) if reused(&why) => Some(Deliver::Reused),
            Err(why) => Some(Deliver::Undelivered(why)),
        }
    }
}

fn refused(row: &str, name: &str, why: &str) -> ActOut {
    ActOut { ok: false, outcome: "refused".into(), refusal: name.to_owned(), why: why.to_owned(), row: row.to_owned(), placed: None }
}

/// The chat door's reused-key refusal: the row is already on disk, so it is delivered.
fn reused(err: &str) -> bool {
    err.contains("reused") || err.contains("already used")
}

struct Sub {
    held: Arc<Mutex<State>>,
    tasks: Arc<crate::Tasks>,
    opener: Opener,
    /// The placement door's ledger: a `place.outcome` is folded from the lines this job reads itself.
    ledger: PathBuf,
    root: PathBuf,
}

impl Body for Sub {
    fn run(&mut self, ctx: &mut Ctx) -> Step {
        let now = secs(ctx.now);
        let v = values_arc(&self.root);
        let k = match KnobRead::of(&v) {
            Ok(k) => k,
            Err(why) => return Step::Failed(why),
        };
        let placer = Placer::new();
        let mut fired = Vec::new();
        {
            let mut state = hold(&self.held);
            // The follow tail emits a `follow.record` with no data (the row is on disk, not in the event), so the row is
            // read back from the task record by the event's key `<id>@<at>`, the same fold the door reads.
            let rows = Settings::from_values(&v).and_then(|st| self.tasks.task_rows(&st));
            for event in ctx.events() {
                let data = if event.etype == "follow.record" && event.data.is_null() {
                    rows.as_ref().ok().and_then(|rows: &Arc<crate::union::View>| {
                        let key = event.key.as_str();
                        rows.get(key.rsplit_once('@').map(|(id, _)| id).unwrap_or(key))
                            .map(|row| Value::Object((**row).clone()))
                    }).unwrap_or(Value::Null)
                } else {
                    event.data.clone()
                };
                apply(&mut state, &event.etype, secs(event.at), &data, k.window_s);
            }
            for line in ctx.deltas.iter().filter(|(path, _)| *path == self.ledger).flat_map(|(_, d)| d.bytes.split(|b| *b == b'\n')) {
                if let Some((_, data, at)) = super::placebook::decode(line) {
                    apply(&mut state, "place.outcome", at, &data, k.window_s);
                }
            }
            // A key fires once while it is due; when it stops being due (the window drops it, or the sweep's word
            // changes), a later event under it fires again. Sweep keys are read back by `event_of` and never live in
            // the map, so the prune is against `due`, not against `events`.
            let due = placer.due(&k.knobs(), &state.events, now);
            {
                let due_now: std::collections::BTreeSet<&String> = due.iter().collect();
                state.fired.retain(|key, _| due_now.contains(key));
            }
            let fire: Vec<String> = due.iter().filter(|key| !state.fired.contains_key(*key)).take(FIRES_PER_PASS).cloned().collect();
            for key in fire {
                let Some(event) = placer.event_of(&key, &state.events) else { continue };
                state.fired.insert(key.clone(), ());
                fired.push((key, event));
            }
        }
        if fired.is_empty() {
            return Step::Unchanged;
        }
        let (rev, _) = placer.revision(&k.knobs());
        let (role, revision) = (placer.role(&k.knobs()).to_owned(), rev.unwrap_or_else(|| "none".into()));
        let mut failed = Vec::new();
        for (key, event) in fired {
            let ob = Obligation {
                id: format!("{OBLIGATION}{key}"),
                owner: if role.is_empty() { PLACER.to_owned() } else { role.clone() },
                deadline: ctx.now,
                remedy: REMEDY.into(),
                args: json!({"event": key, "kind": event.kind, "at": event.at, "row": event.row,
                    "project": event.project, "seat": event.seat, "role": role, "revision": revision}),
                why: format!("{key}: one proposal through the placement door"),
                keep_breached: false,
                revisable: None,
                inputs: vec![Input::Job(SUB.into())],
                discharge: Box::new(|_| Ok(None)),
            };
            if let Err(e) = self.opener.obligate(ob) {
                failed.push(format!("{key}: {e}"));
            }
        }
        if failed.is_empty() {
            Step::Changed
        } else {
            Step::Failed(failed.join("; "))
        }
    }
}

fn place_row(b: &Binds, tasks: &crate::Tasks, root: &Path, breach: &Breach) -> Answer {
    let retry = std::time::Duration::from_secs(RETRY_S);
    let v = values(root);
    let k = match KnobRead::of(&v) {
        Ok(k) => k,
        Err(why) => return Answer::Retry { why, after: retry },
    };
    let arg = |name: &str| breach.args.get(name).and_then(Value::as_str).unwrap_or("").to_owned();
    let event = Event {
        key: arg("event"),
        kind: arg("kind"),
        at: breach.args.get("at").and_then(Value::as_f64).unwrap_or(0.0),
        row: arg("row"),
        project: arg("project"),
        seat: arg("seat"),
    };
    let st = match Settings::load(root) {
        Ok(st) => st,
        Err(why) => return Answer::Retry { why: format!("the settings did not read: {why}"), after: retry },
    };
    let now = crate::clock::now();
    let rows = match Settings::load(tasks.root()).and_then(|st| tasks.task_rows(&st)) {
        // The union's view is what every other reader of the record sees (the routed projects' rows too).
        Ok(view) => Ok(view.values().map(|row| Value::Object((**row).clone())).collect()),
        Err(why) => Err(why),
    };
    let mut placer = Placer::new();
    let mut door = Live { b, tasks, st, now, rows, census: Mutex::new(BTreeMap::new()) };
    let ran = placer.run(&k.knobs(), &mut door, &event);
    if !ran.undelivered.is_empty() {
        // The placement is on the record; its row did not reach the seat. Run again: the door answers the repeat
        // `unchanged` and the keyed row is delivered once.
        return Answer::Retry { why: format!("undelivered: {}", ran.undelivered.join("; ")), after: retry };
    }
    // A door refusal is the honest answer, not a success: the obligation says what was refused and why (the guard's
    // `stale-sensor` is one), and it settles rather than retrying a refusal that will not change by waiting.
    let refused: Vec<String> = ran.acts.iter().filter(|a| !a.ok).map(|a| format!("{} {}: {}", a.refusal, a.row, a.why)).collect();
    if !refused.is_empty() && ran.acts.iter().all(|a| !a.ok) {
        return Answer::Done(format!("{}: refused {}", ran.said, refused.join("; ")));
    }
    // Nothing refused and nothing acted is not a success either: the door was never reached, and saying so is what
    // keeps a silent pass from reading as a placement (the guard's "not a pass by silence").
    if ran.acts.is_empty() {
        return Answer::Done(format!("{}: no act", ran.said));
    }
    Answer::Done(ran.said)
}

pub fn mount(bones: &Bones, tasks: Arc<crate::Tasks>, b: Binds) -> Result<(), String> {
    let root = bones.state_root().to_path_buf();
    let task_root = tasks.root().to_path_buf();
    let ledger = Settings::load(&task_root).map(|st| task_root.join(&st.places_ledger_file)).unwrap_or_else(|_| task_root.join("places.jsonl"));
    let remedy = b.clone_for();
    let remedy_tasks = Arc::clone(&tasks);
    let remedy_root = task_root;
    bones.remedy(REMEDY, true, Box::new(move |breach: &Breach| place_row(&remedy, &remedy_tasks, &remedy_root, breach)))?;
    let sub = Sub { held: Arc::default(), tasks, opener: bones.opener(), ledger: ledger.clone(), root };
    bones.mount(
        SUB,
        Mount {
            inputs: vec![
                Input::Event("follow.record".into()),
                Input::Event("lane.ended".into()),
                Input::Event("capacity.generation".into()),
                Input::Ledger(ledger),
            ],
            due_in: None,
            at_start: false,
            doc: "each due placer event opens one proposal through the placement door".into(),
            body: Box::new(sub),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: &str, at: f64) -> Event {
        Event { key: String::new(), kind: kind.into(), at, row: String::new(), project: String::new(), seat: String::new() }
    }

    #[test]
    fn an_event_falls_out_of_the_window() {
        let mut state = State::default();
        put(&mut state, "free/seat-a/x@10".into(), ev("free", 10.0), 100.0);
        put(&mut state, "free/seat-a/y@200".into(), ev("free", 200.0), 100.0);
        assert_eq!(state.events.keys().cloned().collect::<Vec<_>>(), vec!["free/seat-a/y@200".to_owned()]);
    }

    #[test]
    fn due_holds_a_freed_lane_and_one_sweep_per_switched_on_project() {
        let projects = vec!["fleet=seat-a".to_owned()];
        let k = KnobRead { projects: projects.clone(), role: "seat-manager".into(), briefs: Vec::new(), window_s: 900.0, rows: 3 };
        let placer = Placer::new();
        let mut state = State::default();
        apply(&mut state, "lane.ended", 1000.0, &json!({"seat": "seat-a", "lane": "l1", "finished": true}), k.window_s);
        apply(&mut state, "follow.record", 1001.0, &json!({"id": "task/1", "state": "open", "refs": ["place:listed"], "about": "absent"}), k.window_s);
        let due = placer.due(&k.knobs(), &state.events, 1002.0);
        assert!(due.contains(&"free/seat-a/l1@1000".to_owned()), "{due:?}");
        assert!(!due.iter().any(|d| d.starts_with("listed/")), "{due:?}");
        assert_eq!(due.iter().filter(|d| d.starts_with("sweep/fleet@")).count(), 1, "{due:?}");
        assert_eq!(placer.event_of(&due[due.len() - 1], &state.events).map(|e| e.kind), Some("sweep".to_owned()));
    }

    /// A claimed row frees its seat's lane when it CLOSES, never while it is still open and held.
    #[test]
    fn follow_record_frees_lane_only_when_claimed_row_closes() {
        let mut state = State::default();
        apply(&mut state, "follow.record", 1000.0, &json!({"id": "task/1", "state": "open", "refs": ["claimed:seat-a"]}), 900.0);
        assert!(
            !state.events.keys().any(|k| k.starts_with("free/seat-a/task/1")),
            "an open claimed row must not emit a free event: {:?}",
            state.events.keys().collect::<Vec<_>>()
        );
        apply(&mut state, "follow.record", 1001.0, &json!({"id": "task/1", "state": "done", "refs": ["claimed:seat-a"]}), 900.0);
        assert!(
            state.events.contains_key("free/seat-a/task/1@1001"),
            "closing a claimed row must emit a free event: {:?}",
            state.events.keys().collect::<Vec<_>>()
        );
        // Another write to the closed row frees nothing more.
        apply(&mut state, "follow.record", 1002.0, &json!({"id": "task/1", "state": "done", "refs": ["claimed:seat-a"]}), 900.0);
        assert_eq!(state.events.keys().filter(|k| k.starts_with("free/seat-a/task/1")).count(), 1, "{:?}", state.events.keys().collect::<Vec<_>>());
    }

    #[test]
    fn a_released_or_moved_claim_frees_the_lane_and_a_lapsed_one_does_not() {
        let keys = |s: &State| s.events.keys().filter(|k| k.starts_with("free/")).cloned().collect::<Vec<_>>();
        let mut state = State::default();
        apply(&mut state, "follow.record", 1000.0, &json!({"id": "task/1", "state": "open", "refs": ["claimed:seat-a"]}), 900.0);
        apply(&mut state, "follow.record", 1001.0, &json!({"id": "task/1", "state": "open", "refs": ["claimed:seat-a", "x"]}), 900.0);
        assert!(keys(&state).is_empty(), "the holder did not change: {:?}", keys(&state));
        apply(&mut state, "follow.record", 1002.0, &json!({"id": "task/1", "state": "open", "refs": []}), 900.0);
        assert_eq!(keys(&state), vec!["free/seat-a/task/1@1002".to_owned()], "a release frees the lane");

        let mut state = State::default();
        apply(&mut state, "follow.record", 1000.0, &json!({"id": "task/2", "state": "open", "refs": ["claimed:seat-a"]}), 900.0);
        apply(&mut state, "follow.record", 1003.0, &json!({"id": "task/2", "state": "open", "refs": ["claimed:seat-b"]}), 900.0);
        assert_eq!(keys(&state), vec!["free/seat-a/task/2@1003".to_owned()], "a move frees the old seat's lane");

        let mut state = State::default();
        let placed = json!({"seat": "seat-a", "state": "placed", "until": 1050.0, "key": "k"});
        apply(&mut state, "follow.record", 1000.0, &json!({"id": "task/3", "state": "open", "refs": ["claimed:seat-a"], "placed": placed}), 900.0);
        apply(&mut state, "follow.record", 1100.0, &json!({"id": "task/3", "state": "open", "refs": [], "placed": {"seat": "seat-a", "state": "lapsed", "until": 1050.0}}), 900.0);
        assert!(keys(&state).is_empty(), "a placement that lapsed unpicked freed nothing: {:?}", keys(&state));
    }
}
