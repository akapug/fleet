//! The second try of a face the agent service refused for now (crate::agentmint::Unsent::ForNow: no answer, a timeout, a
//! server fault). The claim stands in fleet and says so once; the seat's record keeps the face
//! (crate::agentmint::UNSENT_FIELD), and this pass sends it again every `agentmint.face_retry_s`. It speaks only when the
//! answer changed. A pass with nothing kept, or with `agentmint.face_mirror` off, asks the service nothing.
//!
//! A face the service answers for good is NOT kept here and not sent again (crate::agentmint::Unsent::ForGood): kaomoji_taken
//! (another agent there wears it, for good — the agent service keeps a face unique there), kaomoji_immutable, and
//! scope_globs_denied (that key lacks the right; it is not sent again, so claim it again once the key holds the right). Those are said once at the
//! claim and leave nothing in the record for this pass to resend.

use crate::bodies::{Emitted, Pass, Seams, Worker};
use crate::SeatsDuty;
use fleetd_bones::clock::Mount;
use fleetd_bones::Bones;
use serde_json::json;
use std::sync::Arc;

/// The ledger's registration (ledger/duty5.jsonl).
pub const TICK: &str = "timer:kernel:tick:face-mirror";
/// The seconds between two tries.
pub const FACE_RETRY_S: f64 = 3600.0;
/// The event a changed answer is.
pub const EVENT: &str = "seat.face_mirror";

struct Resend {
    duty: Arc<SeatsDuty>,
    why: Option<String>,
}

impl Pass for Resend {
    fn tick(&mut self, now: f64) -> Vec<Emitted> {
        let (said, why) = match self.duty.resend_faces() {
            Ok(said) => (said, None),
            Err(why) => (Vec::new(), Some(why)),
        };
        self.why = why;
        let at = (now * 1e6).round() as i64;
        said.into_iter().map(|(seat, line)| (EVENT.to_owned(), format!("{seat}@{at}"), json!({"seat": seat, "said": line}))).collect()
    }
    fn why(&self) -> Option<String> {
        self.why.clone()
    }
}

/// Mount the pass beside duty 2's others, on its own worker: a try is a call to another service.
pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>, seams: Seams) -> Result<(), String> {
    bones.mount(TICK, Mount {
        inputs: Vec::new(),
        due_in: None,
        at_start: true,
        doc: "a face the agent service refused for now is sent again every 3600 s".into(),
        body: Box::new(Worker::new(Resend { duty, why: None }, "face-mirror", seams.setting, "", FACE_RETRY_S, Box::new(|_, _, _| {}))),
    })
}
