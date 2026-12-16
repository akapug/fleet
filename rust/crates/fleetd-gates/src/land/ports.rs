//! The land service's doors to the duties whose records it reads (DECISIONS 12-04, duty 4 records, design call A), bound by
//! the front as the conflict `Tell` is (lander/conflict.rs): duty 4 keeps no copy of another duty's records.
//!
//! - `LaneReceipts`: duty 3's records of fab jobs (fab's job store). A lane receipt is a finished green test job of the
//!   exact tree (gen3 land/pushhook/pushtests.py `lane_receipts` read `fab job list` and `fab job get`, never a line the
//!   lane wrote). A land refused for a NEW RED its lane never ran says the homework in one line from it
//!   (blackbox/04-gates-land-judge/gap-land-refusal-names-the-homework.json). The same records give a landed move's gate
//!   cost: the CPU of the jobs that say they serve its pushed head (gen3 F8d `serves.land`; gen3 fleetd/landmeter.py
//!   `rung_cpu_of`), which the land service writes on the row it settles as `rung_cpu_s`.
//! - `TaskDoor`: duty 8's task rows, which the land meter's band files and adds its lines to, one open row per stage
//!   (blackbox/04-gates-land-judge/gap-land-meter-one-open-row-per-stage.json). A row's state is read through it each time,
//!   never kept by the meter.

use std::path::Path;

/// Duty 3's records of a lane's own green test runs and of a land's gate jobs.
pub trait LaneReceipts: Send + Sync {
    /// What the finished green test jobs of `trees` (each a tree id of the pushed head or a lane tip below it) ran in
    /// `repo`'s project: test ids or modules, as fab's records name them. None when no receipt could be read (fab
    /// unreachable, the switch off): a refusal then says nothing of homework.
    fn ran(&self, repo: &Path, trees: &[String]) -> Option<Vec<String>>;
    /// The CPU-seconds of the gate jobs that served the push of `head` (each job whose `serves.land.head` is `head`):
    /// their sum, or None (UNKNOWN) when no such job is recorded or one of them did not say its CPU.
    fn gate_cpu_s(&self, repo: &Path, head: &str) -> Option<f64>;
}

/// One band row as the land meter files it (gen3 fleetd/frictionloop.py TaskDoor.report's words: `fab task report
/// --producer --cause C --event-id E --note N --priority P --project J --act A --due D [--owner O] -- TITLE`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Filing {
    /// The episode's cause (`land-meter-band/<stage>/<episode start>`): an open cause is counted once.
    pub cause: String,
    /// The event id a retry sends again, so a retried filing replays quietly (gen3 uses the cause).
    pub event_id: String,
    pub title: String,
    /// The row's next act.
    pub act: String,
    pub note: String,
    pub priority: String,
    pub project: String,
    /// The seat the row is owned by; empty: none named.
    pub owner: String,
    /// The row's due clock (gen3 `"%dh"`).
    pub due: String,
}

/// Outcome of stamping a landed commit onto its task row when `go_live` is declared (gen3 `land/landed.py`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LandedStamp {
    /// The task row declared no `go_live` step; nothing was written.
    NoGoLive { why: String },
    /// The task row declared `go_live` and now carries the `landed` record (`wrote == false` on repeat SHA).
    Stamped {
        wrote: bool,
        go_live: String,
        room: Option<String>,
        owner: Option<String>,
    },
}

/// Duty 8's task rows, as the land meter files and observes its band rows and after-land attaches `landed`.
pub trait TaskDoor: Send + Sync {
    /// The row's state as duty 8 records it (`open`, `active`, `done`, ...); None when it cannot be read.
    fn state(&self, id: &str) -> Option<String>;
    /// File one row (gen3 `fab task report --producer`): its cause keys its episode, so a retry files nothing new. -> the
    /// row's id.
    fn report(&self, filing: &Filing) -> Result<String, String>;
    /// Add one checked line to row `id` (gen3 `fab task observed`), closing it when `close`. `repo` is the checkout a
    /// commit the line cites lives in (`--repo`): duty 8's commit proof reads that checkout's trunk, never a guess.
    fn observed(&self, id: &str, text: &str, close: bool, repo: Option<&std::path::Path>) -> Result<(), String>;
    /// Attach a `landed` record onto `id` when it declares `go_live` (gen3 `land/landed.py` + `Follow.stamp`).
    /// Returns `Ok(None)` when the bound door does not serve after-land task stamping.
    fn stamp_landed(&self, _id: &str, _rec: serde_json::Value, _by: &str) -> Result<Option<LandedStamp>, String> {
        Ok(None)
    }
    /// LEDGER FOLLOW-ON ITEM (2): the land meter's daily sweep of rows a dead seat holds (`fleetd_tasks::handoff::
    /// dead_seat_sweep`: every open row whose owner reads Gone/Archived handed to its project lead, one notice per
    /// recipient naming the reason). Returns the rows it moved and the pass's lines, or why the pass did not read.
    fn sweep_dead_seats(&self) -> Result<(usize, Vec<String>), String> {
        Err("this task door serves no dead-seat sweep".into())
    }
}

/// Duty 9's room post door for the land service (red-cap asks to the project's lead):
/// posts `text` into `room`, keyed by `key` so retries never double-post.
pub trait RoomPost: Send + Sync {
    fn post(&self, room: &str, text: &str, key: &str) -> Result<(), String>;
}
