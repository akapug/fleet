//! The land service's doors to the duties whose records it reads, bound by the front: duty 4 keeps no copy of
//! another duty's records.
//!
//! - `TaskDoor`: duty 8's task rows, which the land meter's band files and adds its lines to, one open row per stage
//!   (blackbox/04-gates-land-judge/gap-land-meter-one-open-row-per-stage.json). A row's state is read through it each time,
//!   never kept by the meter.
//! - `RoomPost` / `ActClose`: duty 9's chat store doors for posting land notices and closing discharged `[ACT]` rows.

use std::path::Path;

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

/// Duty 8's task rows, as the land meter files and observes its band rows.
pub trait TaskDoor: Send + Sync {
    /// Project review evidence for the driver's tips. An unavailable book is not zero reads.
    fn land_reviews(&self, _tips: &std::collections::HashSet<&str>) -> Result<Vec<serde_json::Value>, String> {
        Err("this task door serves no review rows".into())
    }
    /// The row's state as duty 8 records it (`open`, `active`, `done`, ...); None when it cannot be read.
    fn state(&self, id: &str) -> Option<String>;
    fn row_project(&self, _id: &str) -> Option<String> {
        None
    }
    fn report(&self, filing: &Filing) -> Result<String, String>;
    fn observed(&self, id: &str, text: &str, close: bool, repo: Option<&std::path::Path>) -> Result<(), String>;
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
    fn comment(&self, _id: &str, _text: &str) -> Result<(), String> {
        Err("this task door writes no row comments".into())
    }
    /// Whether `id` currently grants `seat` the right to land its lane in `project` (backed by Duty 8's resident fold).
    fn row_grants_land(&self, _global: &Path, _id: &str, _project: &str, _seat: &str) -> Option<bool> {
        None
    }
    /// Whether `id` carries a genuine cross-project landing handoff from `project`'s lead or integrator to `seat`
    /// (even after close, for post-land notification). Returns `Some(granter)` when served by this door.
    fn row_handed_land_by(&self, _global: &Path, _id: &str, _project: &str, _seat: &str) -> Option<Option<String>> {
        None
    }
}

/// Duty 9's room post door for the land service (red-cap asks to the project's lead):
/// posts `text` into `room`, keyed by `key` so retries never double-post.
pub trait RoomPost: Send + Sync {
    fn post(&self, room: &str, text: &str, key: &str) -> Result<(), String>;

    fn post_at(&self, _room: &str, _text: &str, _key: &str, _ts: &str) -> Result<(), String> {
        Err("this door writes no dated row".into())
    }

    /// A line for one helper of `seat`, said beside its next call and to nobody else. With its words it is offered, with
    /// none taken back. True: the helper has heard it.
    fn helper_line(&self, _seat: &str, _helper: &str, _key: &str, _line: Option<&str>) -> Result<bool, String> {
        Err("this door reaches no helper".into())
    }

    fn post_dm(&self, _seat: &str, _text: &str, _key: &str) -> Result<(), String> {
        Err("this door reaches no lane".into())
    }
}

#[derive(Default)]
pub struct GreenHeads {
    /// (test as the row names it, when it last answered green).
    pub green: Vec<(String, u64)>,
    /// (test as the row names it, when its red began).
    pub red: Vec<(String, u64)>,
}

impl GreenHeads {
    pub fn signature(&self) -> String {
        let mut words: Vec<String> = self.red.iter().map(|(t, at)| format!("r{t}@{at}")).collect();
        words.extend(self.green.iter().map(|(t, at)| format!("g{t}@{at}")));
        words.sort();
        // Kept as `<project>.redask` and only ever compared, so it is the words' sum: written in full it was 2.4 MB a move.
        fleetd_infra::crypto::sha256_hex(words.join(",").as_bytes())
    }
}

/// Duty 9's close of the [ACT] rows a landing discharges, bound by the front as the room post is:
/// `fleet chat ack ID done --sha SHA` through fleetd-chat's own ack op for each open row the engine posted
/// for `lane` in `room` — never a row of another lane, of another project, or of another sender.
pub trait ActClose: Send + Sync {
    /// `by`: the seat whose landing it is, for the asks that lie in its own lane of messages.
    fn close(&self, room: &str, project: &str, lane: &str, sha: &str, by: &str) -> Result<(), String>;

    /// Duty 9's close of the read-ask rows a recorded reading discharges: the ordinary ack on each open `[ACT] @seat` row in `room` that asks `seat` to read `sha` — never a row of another seat, of another sha, or already acked.
    fn close_reads(&self, _room: &str, _seat: &str, _sha: &str) -> Result<(), String> {
        Ok(())
    }

    fn close_reds(&self, _room: &str, _project: &str, _green: &GreenHeads) -> Result<(), String> {
        Ok(())
    }
}

/// What may not go live (`fleetd_release::release_follow_rows`), over the release follower's own settings, which the front
/// reads. A bad commit alone is held; one with its cure names that cure in the row that waits for one. -> what stands; None: no row waits.
pub type Holds = dyn Fn(&fleetd_release::release_follow_rows::Ask<'_>) -> Result<Option<String>, String> + Send + Sync;
