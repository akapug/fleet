//! A finished lane with an open task owes dispatch or a measured blocker (gen3 fleetd/bones/laneend.py `mount`, task/12192).
//!
//!   tick `lane-end`         each seat's lanes (`LaneRead`, gen3 laneendread.py over the lane ledger), each finished lane
//!                           that named a row joined to that row's disposition (gen3 `disposition`, rowreason over the
//!                           task rows), emitted as `lane.ended` when its reading moves. A lane, a seat or the whole
//!                           census that stops reading turns the lanes it held UNKNOWN, never closed.
//!   projection `lane-end`   `fleet q lane-end`: each finished lane with a named row and that row's disposition.
//!   sub `lane-end-open-row` each finished lane whose row is still open opens `lane-end/<seat>/<lane>` on the seat, due
//!                           `bones.laneend.after_min` after the lane ended; discharged when the row is no longer open.
//!   remedy `lane-end-wake`  one keyed DM to the seat; UNKNOWN evidence or an undelivered DM retries.

use super::{secs, values, Rows, Tell};
use crate::actuator::{row_reason, NO_REASON};
use crate::record::OPEN_STATUSES;
use fleetd_bones::clock::{hold, Body, Ctx, Input, JsonlCursor, Mount, Outcome};
use fleetd_bones::kernel::{Answer, Breach, Obligation};
use fleetd_bones::lane_passes::{laneend_wake_text, LaneEndState, LANE_END_PREFIX};
use fleetd_bones::{Bones, Opener};
use fleetd_infra::tail::{stat_key, StatKey};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

pub const TICK: &str = "timer:kernel:tick:lane-end";
pub const SUB: &str = "timer:kernel:sub:lane-end-open-row";
pub const REMEDY: &str = "lane-end-wake";

/// Each seat the lane census names, with its lanes (gen3 `seat_rows`: rows of {agent, running, row, label, ended_at}) or
/// why they did not read. Err: the census itself did not read (gen3 `names()` None).
pub type LaneRead = Arc<dyn Fn() -> Result<BTreeMap<String, Result<Vec<Value>, String>>, String> + Send + Sync>;

type Held = Arc<Mutex<LaneEndState>>;

/// gen3 `laneend.mount` default cadence for polling the lane census (gen3 fleetd/bones/laneend.py:75 `look_s=120`).
const DEFAULT_LOOK_S: f64 = 120.0;

/// gen3 mount's arguments as settings, with its defaults: whether the tick reads, the minutes a lane's open row may sit
/// before its seat is woken, gen3 `Retry`'s wait, and the census look cadence.
struct Knobs {
    enabled: bool,
    after_min: f64,
    retry_s: f64,
    look_s: f64,
}

impl Knobs {
    fn of(v: &Map<String, Value>) -> Result<Knobs, String> {
        use crate::settings::{number, switch};
        Ok(Knobs {
            enabled: switch(v, "bones.laneend.enabled", true)?,
            after_min: number(v, "bones.laneend.after_min", 10.0, 0.0, 10_080.0)?,
            retry_s: number(v, "bones.laneend.retry_s", 60.0, 1.0, 86_400.0)?,
            look_s: number(v, "bones.laneend.look_s", DEFAULT_LOOK_S, 1.0, 86_400.0)?,
        })
    }
}

fn at(epoch: f64) -> SystemTime {
    super::safe_system_time(epoch)
}

/// gen3 `disposition`: (state, why) for the row a finished lane named, read off the task rows with rowreason's per-row
/// reason, the same one a state line gives.
pub fn disposition(row: Option<&str>, rows: &Result<Arc<crate::union::View>, String>, seat: &str) -> (String, Option<String>) {
    let said = |state: &str, why: Option<String>| (state.to_owned(), why);
    let rows = match rows {
        Err(why) => return said("unknown", Some(if why.is_empty() { "the task fold did not read".into() } else { why.clone() })),
        Ok(rows) => rows,
    };
    let Some(row) = row.filter(|r| !r.is_empty()) else { return said("closed", Some("the lane named no row".into())) };
    let Some(got) = rows.get(row) else { return said("unknown", Some(format!("the task fold does not hold {row}"))) };
    let status = match got.get("status") {
        None | Some(Value::Null) => return said("unknown", Some("row status unread".into())),
        Some(s) => s.as_str().unwrap_or(""),
    };
    if !OPEN_STATUSES.contains(&status) {
        return said("closed", Some(format!("the row is {}", if status.is_empty() { "closed" } else { status })));
    }
    match row_reason(&Value::Object((**got).clone()), seat) {
        Err(_) => said("unknown", Some("row ownership or blocker schema unread".into())),
        Ok(None) => said("open", None),
        Ok(Some((text, true))) if text.contains(NO_REASON) => said("open", None),
        Ok(Some((text, true))) => said("unknown", Some(text)),
        Ok(Some((text, false))) if text == "dispatch already carries it" => said("dispatched", None),
        Ok(Some((text, false))) => match text.strip_prefix("blocked (").and_then(|t| t.strip_suffix(')')) {
            Some(why) => said("blocked", Some(why.to_owned())),
            None => said("held", Some(text)),
        },
    }
}

/// The reading a lane was last emitted on: (finished, row, state, why).
type Seen = (bool, Option<String>, Option<String>, Option<String>);

struct Tick {
    proj: Held,
    read: LaneRead,
    rows: Rows,
    root: PathBuf,
    seen: BTreeMap<(String, String), Seen>,
    /// Row IDs currently named by any seen lane (running or finished), so `wants()` wakes immediately on their changes.
    tracked_rows: BTreeSet<String>,
    /// Per-input byte-offset cursors for `wants()` to skip unrelated JSONL appends in O(delta).
    cursors: BTreeMap<PathBuf, JsonlCursor>,
    knobs_loaded: bool,
    synced: bool,
    last_unread: bool,
    last_enabled: bool,
    settings_key: Option<StatKey>,
}

impl Tick {
    /// A lane that stopped reading: UNKNOWN on its last named row, and forgotten.
    fn lost(&mut self, out: &mut Vec<(String, Value)>, keep: impl Fn(&str, &str) -> bool, key: &str, why: &str) {
        let gone: Vec<_> = self.seen.keys().filter(|(s, l)| !keep(s, l)).cloned().collect();
        for (seat, lane) in gone {
            let row = self.seen.remove(&(seat.clone(), lane.clone())).and_then(|s| s.1);
            out.push((format!("{seat}/{lane}@{key}"), json!({"seat": seat, "lane": lane, "finished": true, "row": row,
                "state": "unknown", "why": why})));
        }
    }
}

impl Body for Tick {
    fn wants(&mut self, trigger: &str) -> bool {
        let Some(path) = trigger.strip_prefix("file:") else {
            return true;
        };
        let Some(cursor) = self.cursors.get_mut(Path::new(path)) else {
            return true;
        };
        if !self.knobs_loaded || self.last_unread {
            return true;
        }
        if stat_key(&self.root.join("settings.json")).ok().flatten() != self.settings_key {
            return true;
        }
        if !self.last_enabled {
            return false;
        }
        if !self.synced {
            return true;
        }
        let tracked = &self.tracked_rows;
        cursor.any_relevant(Path::new(path), |row| {
            row.contains_key("continued_as")
                || row
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| tracked.contains(id))
        })
    }

    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let settings_key = stat_key(&self.root.join("settings.json")).ok().flatten();
        let knobs = match Knobs::of(&values(&self.root)) {
            Ok(k) => k,
            Err(why) => {
                ctx.wake_in(Duration::from_secs_f64(DEFAULT_LOOK_S)); // duration-secs-f64-allow: compile-time constant DEFAULT_LOOK_S
                self.last_unread = true;
                return Outcome::Failed(why);
            }
        };
        // Poll the lane census on `bones.laneend.look_s` (gen3 look_s=120) so newly finished lanes are found
        // without relying on unrelated follow.jsonl appends to wake this tick.
        ctx.wake_in(super::safe_duration(knobs.look_s));
        self.knobs_loaded = true;
        self.last_enabled = knobs.enabled;
        self.settings_key = settings_key;
        if !knobs.enabled {
            self.last_unread = false;
            return Outcome::Unchanged;
        }
        // Sync cursors BEFORE reading the task union so any concurrent append is inspected on the next wake.
        for (path, cursor) in &mut self.cursors {
            cursor.sync(path);
        }
        self.synced = true;
        let rows = (self.rows)();
        let census_res = (self.read)();
        self.last_unread = rows.is_err() || census_res.is_err();
        let census = census_res.unwrap_or_default();
        let mut out = Vec::new();
        self.lost(&mut out, |s, _| census.contains_key(s), &format!("roster-gap{now}"), "seat census unread or seat no longer present");
        for (seat, got) in &census {
            let lanes = match got {
                Err(why) => {
                    let why = if why.is_empty() { "lane census unread" } else { why.as_str() };
                    self.lost(&mut out, |s, _| s != seat, &now.to_string(), why);
                    continue;
                }
                Ok(lanes) => lanes,
            };
            let present = |l: &str| lanes.iter().any(|r| r.get("agent").and_then(Value::as_str) == Some(l));
            self.lost(&mut out, |s, l| s != seat || present(l), &format!("gap{now}"), "lane absent from current census");
            for lane in lanes {
                let Some(agent) = super::text(lane, "agent") else { continue };
                let finished = lane.get("running") == Some(&Value::Bool(false));
                let named = super::text(lane, "row");
                let (state, why) = if finished {
                    let (s, w) = disposition(named, &rows, seat);
                    (Some(s), w)
                } else {
                    (None, None)
                };
                let key = (finished, named.map(str::to_owned), state.clone(), why.clone());
                if self.seen.get(&(seat.clone(), agent.to_owned())) == Some(&key) {
                    continue;
                }
                self.seen.insert((seat.clone(), agent.to_owned()), key);
                out.push((format!("{agent}@{}", (now * 1e6).round() as i64), json!({"seat": seat, "lane": agent,
                    "label": lane.get("label"), "row": named, "finished": finished, "state": state, "why": why,
                    "ended_at": lane.get("ended_at")})));
            }
        }
        self.tracked_rows = self.seen.values().filter_map(|s| s.1.clone()).collect();
        let mut proj = hold(&self.proj);
        for (key, data) in &out {
            proj.apply(now, data);
            ctx.emit("lane.ended", key, data.clone());
        }
        if out.is_empty() { Outcome::Unchanged } else { Outcome::Changed }
    }
}

struct OpenRow {
    proj: Held,
    opener: Opener,
    root: PathBuf,
}

impl Body for OpenRow {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        let knobs = match Knobs::of(&values(&self.root)) {
            Ok(k) => k,
            Err(why) => return Outcome::Failed(why),
        };
        let due: Vec<_> = hold(&self.proj).lanes.iter().filter(|(_, r)| r.state.as_deref() == Some("open"))
            .map(|(lane, r)| (lane.clone(), r.clone())).collect();
        let mut failed = Vec::new();
        for (lane, row) in due {
            let Some(named) = row.row.clone().filter(|_| !row.seat.is_empty()) else { continue };
            let (proj, held_lane) = (Arc::clone(&self.proj), lane.clone());
            let shown = row.label.clone().unwrap_or_else(|| lane.clone());
            let ob = Obligation {
                id: format!("{LANE_END_PREFIX}{lane}"),
                owner: row.seat.clone(),
                deadline: at(row.ended_at.unwrap_or(row.at) + knobs.after_min * 60.0),
                remedy: REMEDY.into(),
                args: json!({"seat": row.seat, "lane": lane, "row": named, "label": row.label}),
                why: format!("{}'s lane {shown} ended with {named} still open", row.seat),
                keep_breached: false,
                revisable: None,
                inputs: vec![Input::Job(TICK.into())],
                discharge: Box::new(move |_| {
                    Ok(match hold(&proj).lanes.get(&held_lane) {
                        None => None,
                        Some(h) if matches!(h.state.as_deref(), Some("open") | Some("unknown")) => None,
                        Some(h) => Some(format!("{} is {}{}", named, h.state.as_deref().unwrap_or("None"),
                            h.why.as_deref().map(|w| format!(": {w}")).unwrap_or_default())),
                    })
                }),
            };
            if let Err(e) = self.opener.obligate(ob) {
                failed.push(format!("{lane}: {e}"));
            }
        }
        if failed.is_empty() { Outcome::Unchanged } else { Outcome::Failed(failed.join("; ")) }
    }
}

struct Query(Held);

impl Body for Query {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, _args: &[String]) -> Option<Vec<String>> {
        Some(hold(&self.0).query())
    }
}

/// gen3 `wake`: the seat's one DM, while the lane and its row still read; UNKNOWN evidence waits and retries.
fn wake(proj: &Held, root: &std::path::Path, tell: &Tell, b: &Breach) -> Answer {
    let retry = super::safe_duration(Knobs::of(&values(root)).map_or(60.0, |k| k.retry_s));
    let arg = |k: &str| b.args.get(k).and_then(Value::as_str).unwrap_or("");
    let known = hold(proj).lanes.get(arg("lane")).is_some_and(|h| h.state.as_deref() != Some("unknown"));
    if !known {
        return Answer::Retry { why: "lane or row evidence UNKNOWN".into(), after: retry };
    }
    let label = b.args.get("label").and_then(Value::as_str);
    match tell(arg("seat"), &laneend_wake_text(arg("seat"), arg("row"), label, arg("lane")), &format!("bones/{}", b.id)) {
        Ok(()) => Answer::Done(format!("woke {}", arg("seat"))),
        Err(why) => Answer::Retry { why: format!("wake undelivered: {why}"), after: retry },
    }
}

/// Mount the projection, the tick, the subscription and the remedy (gen3 `laneend.mount`). The tick reads at start and
/// whenever one of `inputs` moves (the lane census's and the task rows' files: the event clock has no look cadence).
pub fn mount(bones: &Bones, read: LaneRead, rows: Rows, tell: Tell, inputs: Vec<PathBuf>) -> Result<(), String> {
    let proj: Held = Arc::default();
    let root = bones.state_root().to_path_buf();
    let mount = |inputs, at_start, doc: &str, body: Box<dyn Body>| Mount { inputs, due_in: None, at_start, doc: doc.into(), body };
    let (ground, home) = (Arc::clone(&proj), root.clone());
    bones.remedy(REMEDY, true, Box::new(move |b: &Breach| wake(&ground, &home, &tell, b)))?;
    let doc = "finished lanes whose named task row is still open, and each row's disposition";
    let reader: crate::books::BookReader = {
        let proj = Arc::clone(&proj);
        Arc::new(move |_args: &[String]| hold(&proj).query())
    };
    crate::books::register(bones.state_root(), "lane-end", &reader);
    bones.project("lane-end", 8, mount(Vec::new(), false, doc, Box::new(Query(Arc::clone(&proj)))))?;
    let sub = OpenRow { proj: Arc::clone(&proj), opener: bones.opener(), root: root.clone() };
    bones.mount(SUB, mount(vec![Input::Job(TICK.into())], false, "each finished lane with an open row opens lane-end/<lane> on its seat", Box::new(sub)))?;
    let cursors: BTreeMap<PathBuf, JsonlCursor> = inputs.iter().map(|p| (p.clone(), JsonlCursor::default())).collect();
    let tick = Tick {
        proj,
        read,
        rows,
        root,
        seen: BTreeMap::new(),
        tracked_rows: BTreeSet::new(),
        cursors,
        knobs_loaded: false,
        synced: false,
        last_unread: false,
        last_enabled: true,
        settings_key: None,
    };
    bones.mount(TICK, mount(inputs.into_iter().map(Input::File).collect(), true, "each seat's finished lanes and their named rows", Box::new(tick)))
}

#[cfg(test)]
mod hardening_tests {
    use super::at;

    #[test]
    fn at_handles_non_finite_and_overflow_epochs() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -5.0, 1e19, 1e30] {
            let _ = at(bad);
        }
    }
}
