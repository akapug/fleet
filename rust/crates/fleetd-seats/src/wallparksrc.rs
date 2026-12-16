//! `wallparksrc` — the wall-park RECORDS source: gen3 `fleetd/bones/wallpark.py` `class Records` (the read half of
//! the wall episode; the write half is [`crate::wallpark::Lifecycle`]'s verbs and the landed wall-turn/wall-park
//! actuator lanes).
//!
//! Each run reads the seat register's own records (`Register::members_map`, gen3 `register.members()` — the shaped
//! `<records>/<seat>.json` dicts, never the typed record) and validates each seat's `wall_park` custody through
//! [`crate::lifecycle::episode`]. A seat whose episode validates EMITS `seat.wall_park` with the held object; a seat
//! whose record carries no episode emits `null` once it had one; a seat whose custody is UNKNOWN (`Err`) keeps
//! whatever it held — UNKNOWN never erases a formerly owned deadline — and its refusal joins the source's `why`
//! (gen3 `Records.poll`). Events go out only for seats whose held episode CHANGED, so an unchanged register is an
//! `Unchanged` run.
//!
//! Mounted as `timer:kernel:source:wall-park` on `Input::Dir(<state>/seats)` (the records directory's own watch:
//! create, write, replace, remove — gen3's `watched.WATCHED` directory read) plus one run at mount, as gen3's first
//! pass. NOT here, each named: gen3 `Work`'s observe/candidates/due/repark half and its `seat.wall_effect` events
//! (the actuator — gen5's `mount_wall_turns`, `wallpark::Lifecycle` and fleetd-tasks' `wallhandoff` carry it), the
//! `wall-park` projection (`fleet q wall-park`, ledger row `invocation:q:fleet q wall-park`, still a gap) and the
//! `wall-park-deadlines` subscription (`timer:kernel:sub:wall-park-deadlines`, still a gap).

use crate::duty::SeatsDuty;
use crate::lifecycle::{episode, PARK_FIELD};
use fleetd_bones::clock::{Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::Bones;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// The kernel job's id (`timer:kernel:source:wall-park`, ledger/duty5.jsonl).
pub const JOB: &str = "timer:kernel:source:wall-park";
/// gen3 `Source.name`.
const NAME: &str = "wall-park";
/// The event type (gen3 `Records.poll`'s row, folded at fleetd-bones `seat_passes::lifecycle`).
const EVENT: &str = "seat.wall_park";

/// gen3 `register.members()` pulled through a seam: name -> the shaped record dict. A test binds fixture records
/// without a `SeatsDuty`; the front binds the duty's register.
pub type Members = Arc<dyn Fn() -> Result<BTreeMap<String, Map<String, Value>>, String> + Send + Sync>;

/// gen3 `Source.why`: the last read's trouble, shared so a `fleet q sources`/heal reader can say it once one exists.
pub type Why = Arc<Mutex<Option<String>>>;

/// gen3 `Records`: the held episodes by seat, and the register snapshot they were read from.
struct Records {
    members: Members,
    /// seat -> the held `wall_park` object (only seats with a live or refused-held episode; gen3 `self.held`).
    held: BTreeMap<String, Value>,
    why: Why,
}

impl Body for Records {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let members = match (self.members)() {
            Ok(members) => members,
            Err(e) => {
                // gen3 kernel.py: a poll that raises leaves `src.why` and emits nothing this pass.
                *self.why.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{NAME}: the seat register did not read: {e}"));
                return Outcome::Failed(format!("the seat register did not read: {e}"));
            }
        };
        // current: seat -> held wall_park object, for every seat whose episode validates or whose custody is UNKNOWN
        // with a formerly held episode (gen3 `current`).
        let mut current: BTreeMap<String, Value> = BTreeMap::new();
        let mut errors = Vec::new();
        for (seat, record) in &members {
            let value = Value::Object(record.clone());
            match episode(&value) {
                Ok(Some(_)) => {
                    if let Some(held) = record.get(PARK_FIELD) {
                        current.insert(seat.clone(), held.clone());
                    }
                }
                Ok(None) => {}
                Err(why) => {
                    errors.push(format!("{seat}: {why}"));
                    // UNKNOWN never erases a formerly owned deadline.
                    if let Some(old) = self.held.get(seat) {
                        current.insert(seat.clone(), old.clone());
                    }
                }
            }
        }
        let mut moved = false;
        for seat in current.keys().chain(self.held.keys()).collect::<BTreeSet<_>>() {
            let held = current.get(seat.as_str());
            if held != self.held.get(seat.as_str()) {
                moved = true;
                ctx.emit(EVENT, seat, json!({"seat": seat, "wall_park": held.cloned().unwrap_or(Value::Null)}));
            }
        }
        self.held = current;
        let joined = errors.join("; ");
        *self.why.lock().unwrap_or_else(|e| e.into_inner()) = (!joined.is_empty()).then_some(joined);
        if moved { Outcome::Changed } else { Outcome::Unchanged }
    }
}

/// Mount `timer:kernel:source:wall-park` on duty 5's clock, duty 2's body (gen3 `bones/wallpark.py mount`'s
/// `kernel.source(Work(...))` read half). Answers the source's `why` cell ([`Why`]) for the reader that lands with
/// the `wall-park` projection.
pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>) -> Result<Why, String> {
    let register = duty.register();
    let records_dir: PathBuf = register.records_dir().to_path_buf();
    mount_with(
        bones,
        Arc::new(move || register.members_map().map_err(|e| e.to_string())),
        records_dir,
    )
}

/// The mount with its two seams explicit: `members` is gen3 `register.members()` (name -> shaped record dict),
/// `records_dir` the `<state>/seats` directory the source's `Dir` input watches.
pub fn mount_with(bones: &Bones, members: Members, records_dir: PathBuf) -> Result<Why, String> {
    let why = Why::default();
    bones.mount(
        JOB,
        Mount {
            inputs: vec![Input::Dir(records_dir)],
            due_in: None,
            at_start: true,
            doc: "every seat record's wall_park episode, emitted as seat.wall_park when it changes".to_owned(),
            body: Box::new(Records { members, held: BTreeMap::new(), why: Arc::clone(&why) }),
        },
    )?;
    Ok(why)
}
