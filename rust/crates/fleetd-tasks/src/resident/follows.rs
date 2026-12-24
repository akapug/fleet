
use fleetd_bones::clock::{Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_bones::work_passes::decode_follow;
use fleetd_bones::Bones;
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

/// The ledger registration this is the body of (ledger/duty5.jsonl, `timer:kernel:tail:follow`).
pub const TAIL: &str = "timer:kernel:tail:follow";

struct Tail;

impl Body for Tail {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let mut said = Vec::new();
        for (_, delta) in &ctx.deltas {
            for raw in delta.bytes.split(|b| *b == b'\n') {
                let Some(rec) = std::str::from_utf8(raw).ok().and_then(|l| decode_follow(l, now)) else { continue };
                let key = format!("{}@{}", rec.id, fleetd_bones::tails::py_str(&serde_json::json!(rec.at)));
                let instant = match Duration::try_from_secs_f64(rec.at.max(0.0)) {
                    Ok(d) => UNIX_EPOCH.checked_add(d).unwrap_or(ctx.now),
                    Err(_) => ctx.now,
                };
                said.push((key, instant));
            }
        }
        for (key, at) in &said {
            ctx.emit_at("follow.record", key, serde_json::Value::Null, *at);
        }
        if said.is_empty() { Outcome::Unchanged } else { Outcome::Changed }
    }
}

/// Mount the follow tail on `ledger`, the ledger file `follow.ledger_file` names under the front's global dir.
/// Starts at the current end of `ledger` so the first append after a restart reads only newly appended rows rather
/// than replaying hundreds of megabytes of historical ledger entries on `bones-clock`.
pub fn mount(bones: &Bones, ledger: PathBuf) -> Result<(), String> {
    let doc = "the follow ledger, one follow.record per row: the promises a seat made";
    bones.mount(TAIL, Mount { inputs: vec![Input::LedgerFromEnd(ledger)], due_in: None, at_start: false, doc: doc.into(), body: Box::new(Tail) })
}
