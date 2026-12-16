//! The placement door's ledger as a source (gen3 fleetd/bones/places.py `mount`: `FileTail("places", ..., decode)`): each
//! act and refusal the door appends (`places.ledger_file`, crate::places) is read past its cursor and emitted as one
//! `place.outcome` event at the row's own instant, keyed `place/<row>/<act>/<at>`. A line that is not a JSON object with a
//! representable numeric `at` is skipped. `fleet q places` folds the same ledger at read (crate::books).

use fleetd_bones::clock::{Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::Bones;
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

pub const TAIL: &str = "timer:kernel:tail:places";
const FIELDS: [&str; 9] = ["ok", "act", "row", "seat", "by", "role", "key", "refusal", "why"];

/// gen3 `decode`: (key, data, at) for one ledger line, or None.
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

#[cfg(test)]
mod panic_audit_tests {
    use super::*;

    #[test]
    fn tail_skips_unrepresentable_event_time() {
        let dir = std::env::temp_dir().join(format!("g5-placebook-huge-at-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ledger = dir.join("places.jsonl");
        std::fs::write(&ledger, "{\"at\":1e30,\"act\":\"place\",\"row\":\"task/1\",\"ok\":true}\n").unwrap();
        let bones = Bones::start(&dir).unwrap();
        mount(&bones, ledger).unwrap();
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < end {
            if bones.job(TAIL).is_some_and(|j| j.runs > 0) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let job = bones.job(TAIL).expect("mounted job");
        assert!(job.runs > 0, "tail job must run");
        assert_eq!(job.last.as_ref().map(|r| &r.outcome), Some(&Outcome::Unchanged));
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
