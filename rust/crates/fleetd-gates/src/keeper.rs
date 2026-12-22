//! - `ahead`: the one background job a day that runs main's suite with the clock ahead, and the tasks it files.
//!
//! Not yet ported (the teeth under blackbox/04-gates-land-judge/ whose current_test still reads "owed: the duty 4 trunk keeper
//! rewrite"): the pass that submits these parts and reads their answers (verdict, judge, retry_overdue), publication
//! (trunk-keeper.json; its reader is src/watch.rs), attribution and the fix window's revert.

mod ahead;
pub mod cli;
pub mod conf;
pub mod mainstate;
mod converge;
pub mod escalation;
pub mod flakes;
mod landgate;
pub mod parts;
mod pass;
pub mod plan;
mod selection;
pub(crate) mod state;
pub mod tree;
pub mod wake;

pub use conf::Conf;
pub use state::{keeper_record, keeper_state_dir};

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}
