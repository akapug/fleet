//! The second try of a face the agent service refused for now (crate::agentmint::Unsent::ForNow). Fleet binds a face with its
//! holder's name (`face.binding` pair); until the agent service does too, it answers kaomoji_taken to a face two seats share.
//! The claim stands in fleet and says so once; the seat's record keeps the face (crate::agentmint::UNSENT_FIELD), and this
//! pass sends it again every `agentmint.face_retry_s`. It speaks only when the answer changed. A pass with nothing kept, or
//! with `agentmint.face_mirror` off, asks the service nothing.

use crate::bodies::{Emitted, Pass, Seams, Worker};
use crate::SeatsDuty;
use fleetd_bones::clock::Mount;
use fleetd_bones::Bones;
use serde_json::json;
use std::sync::Arc;

/// The ledger's registration (ledger/duty5.jsonl).
pub const TICK: &str = "timer:kernel:tick:face-mirror";
/// The seconds between two tries.
pub const RETRY_KEY: &str = "agentmint.face_retry_s";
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
        doc: "a face the agent service refused for now is sent again every `agentmint.face_retry_s`".into(),
        body: Box::new(Worker::new(Resend { duty, why: None }, "face-mirror", seams.setting, RETRY_KEY, 3600.0, Box::new(|_, _, _| {}))),
    })
}
