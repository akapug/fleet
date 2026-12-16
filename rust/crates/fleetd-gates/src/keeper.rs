//! Duty 4's trunk keeper (gen3 land/keeper.py, `fab ci trunk`; PLAN.md duty 4 "gates, land, Judge, keeper, pushhook"):
//! the whole suite run on main's tip in parts on fab, a new red attributed to the land that made it, the fix window, and
//! the revert. This module ports it by behaviour, one piece at a time, each piece whole:
//!
//! - `conf`: the keeper's settings and their catalog defaults.
//! - `escalation`: the keeper's routing seat for the measured repository, the one lookup every escalation reads.
//! - `parts`: how a pass cuts its suite into parts sized for the free slots (gen3 land/parts.py, part_slots, tier_slots).
//! - `plan`: what one part asks fab for (gen3 job_argv), how the pass plans its parts (judge_once's plan) and its second
//!   reading (reread_unread), how a part's answer counts as host evidence, and how a finished part prices a node's speed.
//! - `tree`: the reads of the judged tree a request needs (runner, quiet modules, Rust reach).
//! - `body.py`: the job body, gen3 land/keeper_run.py at gen3 27677118cce2, shipped as the job's command text as
//!   gen3 ships it (it runs in the judged tree on the node, stdlib only, so it stays Python).
//!
//! - `mainstate`: what one publication of the keeper's record says about main (gen3 land/mainstate.py), read by the
//!   resident watches (src/watch.rs) that hold the keeper to its record.
//!
//! Not yet ported (the teeth under blackbox/04-gates-land-judge/ whose gen5_test still reads "owed: the duty 4 trunk keeper
//! rewrite"): the pass that submits these parts and reads their answers (verdict, judge, retry_overdue), publication
//! (trunk-keeper.json; its reader is src/watch.rs), attribution and the fix window's revert.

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

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}
