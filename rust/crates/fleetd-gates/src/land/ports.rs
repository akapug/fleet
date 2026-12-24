//! The land service's doors to the duties whose records it reads, bound by the front as the conflict `Tell` is
//! (lander/conflict.rs): duty 4 keeps no copy of another duty's records.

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Filing {
    /// The episode's cause (`land-meter-band/<stage>/<episode start>`): an open cause is counted once.
    pub cause: String,
    pub event_id: String,
    pub title: String,
    /// The row's next act.
    pub act: String,
    pub note: String,
    pub priority: String,
    pub project: String,
    /// The seat the row is owned by; empty: none named.
    pub owner: String,
    pub due: String,
}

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
    /// Project review evidence for the driver's tips. An unavailable book is not zero reads.
    fn land_reviews(&self, _tips: &std::collections::HashSet<&str>) -> Result<Vec<serde_json::Value>, String> {
        Err("this task door serves no review rows".into())
    }
    /// The row's state as duty 8 records it (`open`, `active`, `done`, ...); None when it cannot be read.
    fn state(&self, id: &str) -> Option<String>;
    fn report(&self, filing: &Filing) -> Result<String, String>;
    fn observed(&self, id: &str, text: &str, close: bool, repo: Option<&std::path::Path>) -> Result<(), String>;
    fn stamp_landed(&self, _id: &str, _rec: serde_json::Value, _by: &str) -> Result<Option<LandedStamp>, String> {
        Ok(None)
    }
    /// LEDGER FOLLOW-ON ITEM (2): the land meter's daily sweep of rows a dead seat holds (`fleetd_tasks::handoff::
    /// dead_seat_sweep`: every open row whose owner reads Gone/Archived handed to its project lead, one notice per
    /// recipient naming the reason). Returns the rows it moved and the pass's lines, or why the pass did not read.
    fn sweep_dead_seats(&self) -> Result<(usize, Vec<String>), String> {
        Err("this task door serves no dead-seat sweep".into())
    }
    /// Whether a seat's rest record was written after `since` (epoch seconds; `fleetd_tasks::handoff::rests_changed_since`):
    /// the meter's clock pass then sweeps at once instead of waiting out its cadence, so a rest a person orders hands the
    /// seat's rows to its lead on the next pass. A door that cannot tell answers false.
    fn rests_changed_since(&self, _since: f64) -> bool {
        false
    }
    /// Native row intent reading for `never_ship` (`handed_in.rs`), backed by Duty 8's resident `Record` fold so
    /// `fleet land enter` never cold-opens `follow.jsonl`. `None` when the bound door does not serve native intent
    /// readings for `global` (caller falls back to `never_ship::row_in`).
    fn row_intent(&self, _global: &Path, _id: &str) -> Option<Result<super::never_ship::RowReading, String>> {
        None
    }
    /// Open/closed state reading for the closed-task guard at `fleet land enter` (`handed_in.rs`), backed by Duty 8's
    /// resident fold (`Tasks::row_strict`). `None` when the bound door does not serve readings for `global`.
    fn row_state(&self, _global: &Path, _id: &str) -> Option<Result<super::handed_in::TaskRowState, String>> {
        None
    }
}

/// Duty 9's room post door for the land service (red-cap asks to the project's lead):
/// posts `text` into `room`, keyed by `key` so retries never double-post.
pub trait RoomPost: Send + Sync {
    fn post(&self, room: &str, text: &str, key: &str) -> Result<(), String>;
}

/// Duty 9's close of the [ACT] rows a landing discharges, bound by the front as the room post is:
/// `fleet chat ack ID done --sha SHA` through fleetd-chat's own ack op for each open row the engine posted
/// for `lane` in `room` — never a row of another lane, of another project, or of another sender.
pub trait ActClose: Send + Sync {
    fn close(&self, room: &str, project: &str, lane: &str, sha: &str) -> Result<(), String>;
}
