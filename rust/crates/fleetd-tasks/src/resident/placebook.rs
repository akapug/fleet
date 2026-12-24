
use fleetd_bones::clock::{Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::Bones;
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

pub const TAIL: &str = "timer:kernel:tail:places";
const FIELDS: [&str; 9] = ["ok", "act", "row", "seat", "by", "role", "key", "refusal", "why"];

pub fn decode(line: &[u8]) -> Option<(String, Value, f64)> {
    let row: Map<String, Value> = fleetd_infra::json::decode(line).ok()?;
    let at = row.get("at").filter(|v| v.is_number())?.as_f64()?;
    let text = |k: &str| row.get(k).map_or("None".to_owned(), |v| v.as_str().map_or_else(|| v.to_string(), str::to_owned));
    let data = FIELDS.iter().map(|k| (k.to_string(), row.get(*k).cloned().unwrap_or(Value::Null))).collect::<Map<_, _>>();
    Some((format!("place/{}/{}/{}", text("row"), text("act"), text("at")), Value::Object(data), at))
}

struct Tail;

impl Body for Tail {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let lines: Vec<Vec<u8>> = ctx.deltas.iter().flat_map(|(_, d)| d.bytes.split(|b| *b == b'\n').map(<[u8]>::to_vec).collect::<Vec<_>>()).collect();
        let mut moved = false;
        for (key, data, at) in lines.iter().filter(|l| !l.is_empty()).filter_map(|l| decode(l)) {
            let Some(instant) = Duration::try_from_secs_f64(at.max(0.0))
                .ok()
                .and_then(|d| UNIX_EPOCH.checked_add(d)) else { continue; };
            ctx.emit_at("place.outcome", &key, data, instant);
            moved = true;
        }
        if moved { Outcome::Changed } else { Outcome::Unchanged }
    }
}

/// Mount the tail on the door's ledger.
pub fn mount(bones: &Bones, ledger: PathBuf) -> Result<(), String> {
    let doc = "the placement door's acts and refusals, one place.outcome each";
    bones.mount(TAIL, Mount { inputs: vec![Input::Ledger(ledger)], due_in: None, at_start: true, doc: doc.into(), body: Box::new(Tail) })
}
