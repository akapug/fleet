//! The lane-slot reflex (gen3 fleetd/bones/laneslots.py): a split seat's lane slot EMPTY past
//! `bones.laneslots.empty_page_s` while a ranked row it can take waits pages the seat once, naming the top row; past
//! `bones.laneslots.lead_page_s` it pages the lead instead. One page per (seat, target) per EMPTY episode, keyed
//! `laneslot/<seat>/<oldest since us>/<target>`.
//!
//!   tick `lane-slots`             every `bones.laneslots.look_s`, one `seat.laneslot` event per split seat
//!                                 (`Binds.scope`), its reading from `Binds.observe`: {seat, cap, cap_source, pages,
//!                                 seat_state, slots, self, empty [{slot, since}], top, lanes_why} or {seat, why}.
//!   projection `lane-slots`       `fleet q lane-slots` (fleetd_bones::lane_passes::LaneSlotsState).
//!   sub `lane-slot-empty`         each (seat, target) past its bound, paged once as a sealed ask.
//!
//! The reading is gen3 fleetd/laneslots.py's (`budget_detail`, `observe`, `write_state`, `empty_slots`) over the lane
//! ledger's per-seat rows and the placer's top row. With no lane ledger bound (`Binds.observe` None) the tick reads
//! nothing and emits nothing, as gen3's tick returns [] when `_ledger()` is None.

use super::{secs, values, Tell};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::lane_passes::{LaneSlotsState, NOT_ON_DUTY};
use fleetd_bones::Bones;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const TICK: &str = "timer:kernel:tick:lane-slots";
pub const SUB: &str = "timer:kernel:sub:lane-slot-empty";

/// The split seats the tick reads (gen3 `scope`).
pub type Scope = Arc<dyn Fn() -> Vec<String> + Send + Sync>;
/// One seat's reading at `now` (gen3 `tick`'s event data for that seat).
pub type Observe = Arc<dyn Fn(&str, f64) -> Value + Send + Sync>;
/// The seat the lead page goes to (gen3 `lead()`, the kernel's escalation seat); Err is unread.
pub type Lead = Arc<dyn Fn() -> Result<Option<String>, String> + Send + Sync>;

struct Knobs {
    enabled: bool,
    look_s: f64,
    empty_s: f64,
    lead_s: f64,
}

impl Knobs {
    /// gen3 `pk.setting_or` and `_bound`: a value that does not read is its shipped default.
    fn of(v: &Map<String, Value>) -> Knobs {
        let int = |key: &str, default: i64, min: i64, max: i64| {
            v.get(key).and_then(Value::as_i64).filter(|n| (min..=max).contains(n)).unwrap_or(default) as f64
        };
        Knobs {
            enabled: v.get("bones.laneslots.enabled").and_then(Value::as_bool).unwrap_or(true),
            look_s: int("bones.laneslots.look_s", 60, 10, 3600),
            empty_s: int("bones.laneslots.empty_page_s", 600, 60, 86400),
            lead_s: int("bones.laneslots.lead_page_s", 1800, 300, 86400),
        }
    }
}

/// gen3 `fire`: the pages a due key owes, each a sealed ask through the keyed Tell.
pub struct Pager {
    pub tell: Tell,
    pub lead: Lead,
}

impl Pager {
    /// Page each key (`seat@target@since_us`, fleetd_bones::lane_passes::LaneSlotsState::due) whose group still stands.
    /// Err names each page that did not land.
    pub fn fire(&self, keys: &[String], state: &LaneSlotsState, now: f64, empty_s: f64, lead_s: f64) -> Result<(), String> {
        let mut failed = Vec::new();
        for key in keys {
            let mut parts = key.split('@');
            let (Some(seat), Some(target), Some(since_us)) = (parts.next(), parts.next(), parts.next()) else { continue };
            let Some(row) = state.seats.get(seat) else { continue };
            if NOT_ON_DUTY.contains(&row.seat_state.as_deref().unwrap_or("").trim().to_lowercase().as_str()) {
                continue;
            }
            // The slots this (seat, target) page covers now: `due`'s grouping, recomputed so a slot that filled or crossed a
            // bound since the read drops out.
            let mut members: Vec<(i64, f64)> = row.empty.iter().map(|e| (e.slot, e.since)).filter(|(_, since)| {
                let age = now - since;
                (target == "lead" && age >= lead_s) || (target == "seat" && age >= empty_s && age < lead_s)
            }).collect();
            if members.is_empty() {
                continue;
            }
            let oldest = members.iter().map(|m| m.1).fold(f64::INFINITY, f64::min);
            if ((oldest * 1e6) as i64).to_string() != since_us {
                continue;
            }
            let Some(top) = row.top.as_deref() else { continue };
            let who = if target == "seat" { Ok(Some(seat.to_owned())) } else { (self.lead)() };
            let Ok(Some(who)) = who else {
                failed.push(format!("{seat}: no {} is bound", if target == "lead" { "lead" } else { "seat" }));
                continue;
            };
            members.sort_by_key(|m| m.0);
            let addrs = members.iter().map(|(slot, _)| format!("{seat}/{slot}")).collect::<Vec<_>>().join(", ");
            let (n, s) = (members.len(), if members.len() == 1 { "" } else { "s" });
            let mins = ((now - oldest) / 60.0).floor() as i64;
            let say = if target == "seat" {
                format!("lane slots {addrs} of {seat} have been EMPTY ({n} slot{s}, oldest {mins}m) while ranked row {top} waits for \
                    {seat}. Start them in those slots, or say why not.")
            } else {
                format!("lane slots {addrs} of {seat} have been EMPTY ({n} slot{s}, oldest {mins}m) past the seat page and ranked row \
                    {top} still waits. Reroute them or say why not.")
            };
            let id = format!("laneslot/{seat}/{}/{target}", (oldest * 1e6) as i64);
            let text = super::page(&who, &format!("laneslot:{seat}"), &say, &id);
            if let Err(e) = (self.tell)(&who, &text, &id) {
                if !(e.contains("reused") || e.contains("already used")) {
                    failed.push(format!("{seat}: {e}"));
                }
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("lane-slot page undelivered: {}", failed.join("; "))) }
    }
}

#[derive(Default)]
struct Shared {
    state: LaneSlotsState,
    fired: BTreeSet<String>,
}

enum Job {
    Tick(Scope, Option<Observe>),
    Page(Pager),
    Query(crate::books::BookReader),
}

struct Part {
    job: Job,
    held: Arc<Mutex<Shared>>,
    root: PathBuf,
}

impl Body for Part {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let k = Knobs::of(&values(&self.root));
        let now = secs(ctx.now);
        match &self.job {
            Job::Query(_) => Outcome::Unchanged,
            // No lane ledger: nothing is read and nothing is scheduled (gen3 `tick` returns []).
            Job::Tick(_, None) => Outcome::Unchanged,
            Job::Tick(scope, Some(observe)) => {
                ctx.wake_in(super::safe_duration(k.look_s));
                if !k.enabled {
                    return Outcome::Unchanged;
                }
                let mut s = hold(&self.held);
                for seat in scope() {
                    let doc = observe(&seat, now);
                    s.state.apply(now, &doc);
                    ctx.emit("seat.laneslot", &format!("{seat}@{}", (now * 1e6).round() as i64), doc);
                }
                Outcome::Changed
            }
            Job::Page(pager) => {
                if !k.enabled {
                    return Outcome::Unchanged;
                }
                let state = hold(&self.held).state.clone();
                let (keys, wake) = state.due(k.empty_s, k.lead_s, now);
                if let Some(at) = wake {
                    ctx.wake_in(super::safe_duration((at - now).max(0.0) + 0.001));
                }
                let keys: Vec<String> = keys.map(|k| k.split(',').map(str::to_owned).collect()).unwrap_or_default();
                let fresh: Vec<String> = {
                    let mut s = hold(&self.held);
                    s.fired.retain(|f| keys.contains(f));
                    keys.into_iter().filter(|key| s.fired.insert(key.clone())).collect()
                };
                if fresh.is_empty() {
                    return Outcome::Unchanged;
                }
                match pager.fire(&fresh, &state, now, k.empty_s, k.lead_s) {
                    Ok(()) => Outcome::Changed,
                    Err(e) => Outcome::Failed(e),
                }
            }
        }
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        match &self.job {
            Job::Query(reader) => Some(reader(args)),
            _ => None,
        }
    }
}

/// What the composition binds.
pub struct Binds {
    pub scope: Scope,
    pub observe: Option<Observe>,
    pub tell: Tell,
    pub lead: Lead,
}

/// Mount the projection, the tick and the EMPTY subscription (gen3 `laneslots.mount`).
pub fn mount(bones: &Bones, b: Binds) -> Result<(), String> {
    let root = bones.state_root().to_path_buf();
    let held: Arc<Mutex<Shared>> = Arc::default();
    let part = |job| Box::new(Part { job, held: Arc::clone(&held), root: root.clone() });
    let mount = |inputs, at_start, doc: &str, body: Box<dyn Body>| Mount { inputs, due_in: None, at_start, doc: doc.into(), body };
    let doc = "each split seat's lane slots: cap, EMPTY slots with their since, the top ranked row";
    let reader: crate::books::BookReader = {
        let held = Arc::clone(&held);
        Arc::new(move |_args: &[String]| hold(&held).state.query(secs(std::time::SystemTime::now())))
    };
    crate::books::register(bones.state_root(), "lane-slots", &reader);
    bones.project("lane-slots", 8, mount(Vec::new(), false, doc, part(Job::Query(reader))))?;
    bones.mount(SUB, mount(vec![Input::Job(TICK.into())], false, "each (seat, target) EMPTY past its bound, paged once",
        part(Job::Page(Pager { tell: b.tell, lead: b.lead }))))?;
    bones.mount(TICK, mount(Vec::new(), true, "each split seat's lane budget, held lanes and EMPTY clocks", part(Job::Tick(b.scope, b.observe))))
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn page_handles_overflow_slot_since_without_panicking() {
        let dir = std::env::temp_dir().join(format!("g5-laneslots-harden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let bones = Bones::start(&dir).unwrap();
        let binds = Binds {
            scope: Arc::new(|| vec!["slot-seat".to_owned()]),
            observe: Some(Arc::new(|seat, _| {
                serde_json::json!({
                    "seat": seat,
                    "cap": 2,
                    "pages": true,
                    "seat_state": "Listening",
                    "top": "task/1",
                    "empty": [{"slot": 1, "since": 1e30}],
                })
            })),
            tell: Arc::new(|_, _, _| Ok(())),
            lead: Arc::new(|| Ok(None)),
        };
        mount(&bones, binds).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while bones.job(SUB).is_none_or(|j| j.runs < 1) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let job = bones.job(SUB).unwrap();
        let outcome = job.last.as_ref().map(|r| r.outcome.text());
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            job.runs >= 1 && !matches!(job.last.as_ref().map(|r| &r.outcome), Some(Outcome::Failed(_))),
            "lane-slots page must not panic on extreme slot since: {outcome:?}"
        );
    }
}
