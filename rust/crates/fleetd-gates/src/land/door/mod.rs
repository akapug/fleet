//! Native Gen5 Land Door: structured C3 append-only merge (`merge`), authorized fast-forward CAS
//! git driver (`driver`), append-only replayable event journal (`journal`), input-digest delta
//! planner and attribution-first bisect (`plan`), and full D1–D6 + C1–C3 state machine (`state`).

pub mod cli;
pub mod driver;
pub mod journal;
pub mod merge;
pub mod plan;
pub mod shadow;
pub mod state;
pub mod train;
