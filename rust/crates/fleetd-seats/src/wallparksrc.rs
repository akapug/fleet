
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
const NAME: &str = "wall-park";
const EVENT: &str = "seat.wall_park";

pub type Members = Arc<dyn Fn() -> Result<BTreeMap<String, Map<String, Value>>, String> + Send + Sync>;

pub type Why = Arc<Mutex<Option<String>>>;

struct Records {
    members: Members,
    held: BTreeMap<String, Value>,
    why: Why,
}

impl Body for Records {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let members = match (self.members)() {
            Ok(members) => members,
            Err(e) => {
                *self.why.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{NAME}: the seat register did not read: {e}"));
                return Outcome::Failed(format!("the seat register did not read: {e}"));
            }
        };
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

pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>) -> Result<Why, String> {
    let register = duty.register();
    let records_dir: PathBuf = register.records_dir().to_path_buf();
    mount_with(
        bones,
        Arc::new(move || register.members_map().map_err(|e| e.to_string())),
        records_dir,
    )
}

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
