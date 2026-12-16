//! The lane-capacity sample's job: a tick on duty 5's clock that writes one row a minute (gen3 `fleetd/bones/lanecap.py`
//! `mount` :185 and `fire` :413, the Tick named `lane-capacity` at :629).
//!
//!   tick `lane-capacity`  every `bones.lanecap.sample_s`: the resident's free-slots memos (fresh counts lanes, a stale one
//!                         is UNKNOWN, a gone one is left out), each seat's family from duty 2's register, the capacity
//!                         modes, the seat verdicts (the turn bit) and the plan controller's measured share, as one row
//!                         appended to `<global>/.state/lane-capacity.jsonl` (the ring trims past
//!                         `bones.lanecap.max_bytes`). The alert beside it is duty 5's (`lane_passes::idle_families`).
//!
//! The row builder and the ring are duty 5's (`fleetd_bones::lanecap_sample`, tested there); this module is only the tick
//! and the memo adapter that feeds it. An input that does not read FAILS the pass (nothing is appended), never a row of
//! zeros: a ledger row of empty counts would read as "no lanes run" and is worse than no row.

use super::{safe_duration, values};
use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_bones::lanecap_sample::{record, sample, SampleInput, SampleSeat, LEDGER};
use fleetd_bones::Bones;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const TICK: &str = "timer:kernel:tick:lane-capacity";
pub const MEMO_PREFIX: &str = "stopguard-slots-";

/// One registered seat as the sample reads it, from duty 2: its state verdict (the turn bit) and its record's family.
pub struct SeatFacts {
    pub verdict: Result<String, String>,
    pub family: Option<String>,
}
/// Every registered seat's facts; Err: the register did not read.
pub type Seats = Arc<dyn Fn() -> Result<BTreeMap<String, SeatFacts>, String> + Send + Sync>;
/// The capacity modes' rows in their own order, `(key, mode, lanes)`; Err: the modes did not read.
pub type Modes = Arc<dyn Fn(f64) -> Result<Vec<(String, String, Option<i64>)>, String> + Send + Sync>;
/// `{seat: measured per-minute share}`; empty when nothing was measured this minute.
pub type Pace = Arc<dyn Fn() -> BTreeMap<String, f64> + Send + Sync>;

/// Per-seat family labels kept between samples (gen3 `_FAMILY`, memoized `FAMILY_MEMO_S` per seat): a register that
/// does not read keeps the last word rather than relabelling every seat `-`.
const FAMILY_MEMO_S: f64 = 600.0;

struct Tick {
    global: PathBuf,
    seats: Seats,
    modes: Modes,
    pace: Pace,
    labels: Mutex<BTreeMap<String, (String, f64)>>,
}

fn num(v: &Value, fallback: f64) -> f64 { v.as_f64().unwrap_or(fallback) }

/// One seat's memo `(project, lanes running, lanes it may run, memo time)`, or None when the memo does not read
/// (absent, unparsable, or no counts). Read through the same no-follow bounded reader the capacity board's memo fold
/// uses; the seat's own hooks write the file.
fn memo_of(global: &Path, seat: &str, now: f64, memo_s: f64) -> Option<(String, i64, i64, f64)> {
    let _ = now;
    let _ = memo_s;
    let state = global.join(".state");
    let path = state.join(format!("{MEMO_PREFIX}{seat}.json"));
    let bytes = fleetd_infra::fs::read_regular(&path).ok()?;
    let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
    let int = |v: Option<&Value>| v.and_then(Value::as_i64);
    let project = doc.get("project").and_then(Value::as_str).filter(|p| !p.is_empty()).unwrap_or("-").to_string();
    Some((project, int(doc.get("running"))?, int(doc.get("effective"))?, doc.get("at").and_then(Value::as_f64)?))
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = fleetd_bones::kernel::secs(ctx.now);
        let v = values(&self.global);
        let every = num(v.get("bones.lanecap.sample_s").unwrap_or(&Value::Null), 60.0).max(1.0);
        ctx.wake_in(safe_duration(every));
        if v.get("bones.lanecap.enabled").and_then(Value::as_bool) == Some(false) {
            return Outcome::Unchanged;
        }
        let memo_s = num(v.get("stopguard.slots_memo_s").unwrap_or(&Value::Null), 300.0);
        let gone = num(v.get("bones.lanecap.gone_after_s").unwrap_or(&Value::Null), 0.0);
        let max_bytes = num(v.get("bones.lanecap.max_bytes").unwrap_or(&Value::Null), 16_777_216.0).max(1024.0) as u64;
        let seats = match (self.seats)() {
            Ok(s) => s,
            Err(why) => return Outcome::Failed(format!("the seat register did not read: {why}")),
        };
        let families = match (self.modes)(now) {
            Ok(f) => f,
            Err(why) => return Outcome::Failed(format!("the capacity modes did not read: {why}")),
        };
        let verdict = |seat: &str| seats.get(seat).and_then(|f| f.verdict.clone().ok());
        let mut held = self.labels.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut rows: Vec<SampleSeat> = Vec::new();
        for (seat, facts) in &seats {
            let known = held.get(seat).is_some_and(|(_, at)| now - at < FAMILY_MEMO_S);
            let family = match (&facts.family, known) {
                (Some(f), _) => {
                    held.insert(seat.clone(), (f.clone(), now));
                    f.clone()
                }
                (None, true) => held[seat].0.clone(),
                (None, false) => "-".to_string(),
            };
            // A seat whose memo does not read is left out of the row rather than counted zero (gen3's own rule).
            let Some((project, subs, effective, at)) = memo_of(&self.global, seat, now, memo_s) else {
                continue;
            };
            rows.push(SampleSeat { seat: seat.clone(), project, family, subs: Some(subs), effective: Some(effective), at });
        }
        drop(held);
        let pace = (self.pace)();
        let row = sample(&SampleInput {
            now,
            seats: &rows,
            verdict: &verdict,
            families: &families,
            pace: &pace,
            memo_s,
            gone_after_s: (gone > 0.0).then_some(gone),
        });
        if record(&self.global.join(".state"), &row, max_bytes) {
            Outcome::Changed
        } else {
            Outcome::Failed(format!("the lane-capacity row was not written ({LEDGER})"))
        }
    }
}

/// Mount the lane-capacity sample tick on `bones`.
pub fn mount(bones: &Bones, global: &Path, seats: Seats, modes: Modes, pace: Pace) -> Result<(), String> {
    let every = bones.settings().raw("bones.lanecap.sample_s").and_then(Value::as_f64).unwrap_or(60.0).max(1.0);
    bones
        .mount(TICK, Mount {
            inputs: Vec::new(),
            due_in: Some(safe_duration(every)),
            at_start: false,
            doc: "one lane-capacity row a minute: each seat's running and available lanes, the families' modes, and the measured pace (fleetd/lanecap.py sample)".into(),
            body: Box::new(Tick { global: global.to_path_buf(), seats, modes, pace, labels: Mutex::new(BTreeMap::new()) }),
        })
        .map_err(|e| format!("duty 8 lane-capacity: {e}"))
}
