//!   tick `lane-fill`              every `bones.lanefill.look_s`, and at once for the seat whose row was just stamped free
//!   (`task.freed`, `resident::after`), one `seat.lanefill` event per named seat (`Binds.names`:
//!   vendor-CLI seats whose `family` a `bones.lanefill.families` pattern matches) with
//!   its sample {seat, cap, running, queued, rows, under, why, queued_set}.
//!   projection `lane-fill`        `fleet q lane-fill` (fleetd_bones::lane_passes::LaneFillState).
//!   sub `lane-fill-nudge`         each seat one window past its last recorded nudge (or its deficit's start): the line
//!   typed through the pane waker, or posted to the seat as a keyed chat row; after
//!   `bones.lanefill.stop_after_unchanged` nudges into the same state, one page to its lead.
//!
//! A telling is ANSWERED when the seat then runs more helpers than it did. One still unanswered `bones.lanefill.answer_looks`
//! looks on is followed at that look, whatever ended or moved in the queue since: a helper is started where the seat allows
//! one, else (or when none could be started) its lead is paged, once until the seat answers. A helper that ends is told at
//! the next look, with no window to wait. `fleet q lane-fill --hours N` reads what each seat made of its width.
//!
//! A headless seat (`lanefill.headless_seats`) whose telling went unanswered gets helpers started instead of a page: at each
//! look one per free lane that has a ready row, at most 4 per look, its own live helpers counted as
//! running, and none while [`Hold`] answers. [`Nudge::refill`] goes on at the next look with no telling between. The ledger
//! holds one entry per ROW a helper was started on, written before the launch, so neither a telling, a changed queue nor a
//! restart starts a second helper on a row. A row is started once until somebody other than the seat changes it or its
//! state moves ([`row_rev`]: the seat's own comment is no change), unless its helper left a commit or a job ([`Worked`]);
//! `fleet q lane-fill` names each row that waits so and why. And `lanefill.headless_fail_stop`
//! helpers in a row that moved nothing end the refilling: the seat is back to its tellings, and each due Start tries one
//! helper until one gets somewhere. At 1 a look, one helper runs at a time, as before.
//!
//! A ROW RESTS after [`REST_KEY`] starts in a row that brought nothing to main ([`Brought`]), a commit on a lane or a job
//! aside, until its revision is one somebody other than the seat made; its lead is told once. 0 turns it off. ONE start is
//! enough where main already named the row ([`on_main_note`]) and its helper found nothing missing ([`asked_of`]).
//!
//! A LANE ITS LAST HELPER LEFT holds its row no longer than [`LEFT_START_KEY`] seconds ([`left_lane`]): the next helper
//! starts in that same lane and is told where the work stands ([`LeftLane`]). The two rules above still say whether one starts.

use fleetd_infra::roomstatus::{Kept, DIRTY_HOLD};
use super::{secs, values, Tell};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::lane_passes::{
    lanefill_decide, lanefill_seat_state, lanefill_stopped_line, LaneFillDecision, LaneFillRow, LaneFillState,
};
use fleetd_bones::{lanecap_sample, Bones};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn started_from_doc(doc: &Map<String, Value>) -> Vec<Started> {
    let one = |v: &Value| {
        let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
        Some(Started {
            row: text("row")?,
            at: v.get("at").and_then(Value::as_f64).unwrap_or(0.0),
            handle: text("handle")?,
            rev: text("rev").unwrap_or_default(),
        })
    };
    match doc.get("started") {
        Some(Value::Array(a)) => a.iter().filter_map(one).collect(),
        Some(v) => one(v).into_iter().collect(),
        None => Vec::new(),
    }
}

pub const TICK: &str = "timer:kernel:tick:lane-fill";
pub const SUB: &str = "timer:kernel:sub:lane-fill-nudge";
const CHAT_KEYS_KEPT: usize = 8;
/// How many started rows the ledger remembers with their revisions.
const TRIED_KEPT: usize = 64;
/// How many stops of the refill the ledger keeps for each seat.
const STOPS_KEPT: usize = 64;
/// How many starts in a row on one row may bring nothing to main before the row rests.
pub const REST_KEY: &str = "lanefill.rest_after_empty";
const LANE_LEFT_KEPT: usize = 64;
const LANE_LEFT_TIPS: usize = 8;
const PASSED_OVER_RETOLD_S: f64 = 86_400.0;
const HAND_HOLD_S: f64 = 600.0;

#[derive(Clone, Debug, PartialEq)]
struct HandHold {
    at: f64,
    until: f64,
    asks: Vec<String>,
    rows: Vec<String>,
}

/// How `fleet q lane-fill` says that one place is kept for the seat's own hand until `until` (UTC `HH:MMZ`).
pub fn hand_hold_phrase(until: f64) -> String {
    let iso = crate::clock::iso(until);
    let hhmm = iso.get(11..16).unwrap_or("??:??");
    format!("one place kept for its own hand until {hhmm}Z")
}

pub type Names = Arc<dyn Fn(&[String]) -> Result<Vec<String>, String> + Send + Sync>;
pub type Read = Arc<dyn Fn(&str, f64) -> Value + Send + Sync>;
pub type Waker = Arc<dyn Fn(&str, &[String], Option<i64>) -> Result<(String, String), String> + Send + Sync>;
pub use super::Lead;
/// A launch's refusal when the seat's last free place was reserved by another start between the look and this one.
pub const NO_LANE: &str = "no lane of its budget is free now";
/// Launch-time refusals that are decisions: of the row (closed, held or dropped, or not this seat's: skipped, the next is
/// tried) and of the seat (kept as its hold). Neither counts a failure or fails the pass.
pub use fleetd_seats::duty::{ROW_INELIGIBLE_NOT_STARTING, SEAT_HELD_NOT_STARTING};
/// Suffix of a launch-time refusal when the row is already worked by another helper (in-agent, headless, or
/// in-flight reservation): lane-fill skips the row and advances to the next candidate without failing the pass.
pub const ROW_ALREADY_WORKED_NOT_STARTING: &str = "; not starting a second helper";

/// Whether a [`Launch`] refusal means the row itself is already worked or ineligible (rather than a launcher or
/// door failure), so `Nudge::start` should pop the pending handle, skip the row, and advance to the next candidate.
pub fn is_row_skip_refusal(err: &str) -> bool {
    err.ends_with(ROW_ALREADY_WORKED_NOT_STARTING) || err.ends_with(ROW_INELIGIBLE_NOT_STARTING)
}
pub type Launch = Arc<dyn Fn(&str, &str, Option<&str>) -> Result<String, String> + Send + Sync>;
/// Whether the helper behind a pane handle is still alive (the headless host's own pid-start-time proof).
pub type Alive = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// The telling a seat has not answered: when, how many helpers ran then, and whether its lead was paged for it.
struct Told {
    at: f64,
    running: i64,
    paged: bool,
}

/// Why no helper may start for `seat` at `now` (hub pressure, a rationed family), None when one may;
/// Err names what did not read. Asked only where more than one helper may run.
pub type Hold = Arc<dyn Fn(&str, f64) -> Result<Option<String>, String> + Send + Sync>;

/// Whether the helper started for `(seat, row)` at that instant left work: a commit on its lane or a job of its own.
/// Err names what did not read. Asked of a helper that ended with its row unmoved.
pub type Worked = Arc<dyn Fn(&str, &str, f64) -> Result<bool, String> + Send + Sync>;

/// Whether a commit naming the row reached main since the helper started on it at that instant. Ok(None): that project's
/// trunk does not read, which is unknown for the one row and no failure of the pass. Err names what did not read.
pub type Brought = Arc<dyn Fn(&str, &str, f64) -> Result<Option<bool>, String> + Send + Sync>;

pub type Helpers = Arc<dyn Fn(&str) -> Result<BTreeSet<String>, String> + Send + Sync>;

pub type HelperOwners = Arc<dyn Fn(&str) -> Result<BTreeMap<String, String>, String> + Send + Sync>;

pub type PassedOver = Arc<dyn Fn(&str) -> Result<Option<crate::record::Row>, String> + Send + Sync>;

#[derive(Clone, Debug, PartialEq)]
pub struct LaneTip {
    pub sha: String,
    pub on_main: bool,
    pub ahead: u64,
    pub own_commit: bool,
    pub commit_ts: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandedLane {
    pub lane: String,
    pub sha: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettlingLane {
    pub lane: String,
    pub sha: String,
    pub until_s: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StandingLanes {
    pub blocking: BTreeMap<String, Vec<String>>,
    pub settling: BTreeMap<String, Vec<SettlingLane>>,
    pub landed: BTreeMap<String, Vec<LandedLane>>,
    pub active: BTreeMap<String, String>,
    pub left: BTreeMap<String, LeftLane>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftLane {
    pub lane: String,
    pub sha: Option<String>,
    pub dirty: bool,
}

/// How many seconds a left lane must have been quiet before the next helper goes on in it; 0 is off.
const LEFT_START_KEY: &str = "lanefill.lane_left_start_s";
const LEFT_START_DEFAULT_S: f64 = 900.0;

/// Setting key for the settle window a landed standing lane still holds its row (`shipped_fleet.json` default 900 s;
/// live estates configure 3600 s).
const MOVE_SETTLE_KEY: &str = "runnext.move_settle_s";
const MOVE_SETTLE_DEFAULT_S: f64 = 900.0;

fn move_settle_s(global: &Path) -> f64 {
    seconds(global, MOVE_SETTLE_KEY, MOVE_SETTLE_DEFAULT_S)
}

fn seconds(global: &Path, key: &str, default: f64) -> f64 {
    super::values_arc(global)
        .get(key)
        .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok())))
        .filter(|n| n.is_finite())
        .unwrap_or(default)
        .max(0.0)
}

/// Per-pass cache shared across `refill`, `lane_left`, and `fire` inside one `Job::Nudge` tick
/// so grants, helper scans, and branch-tip git reads run at most once per seat/lane per tick and
/// drop at the end of the tick (zero cross-tick staleness).
#[derive(Default)]
struct PassCache {
    grants: Option<Result<Arc<Map<String, Value>>, String>>,
    active_helpers: HashMap<String, Result<BTreeMap<String, String>, String>>,
    helpers: HashMap<String, Result<BTreeSet<String>, String>>,
    fresh_acts: HashMap<String, BTreeSet<String>>,
    standing: StandingLaneCache,
}

impl PassCache {
    fn fresh_acts(&mut self, global: &Path, seat: &str, now: f64) -> BTreeSet<String> {
        let key = seat.to_ascii_lowercase();
        self.fresh_acts
            .entry(key)
            .or_insert_with(|| {
                crate::books::fresh_acts(&crate::Tasks::open(global), seat, now)
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .clone()
    }
    fn grants(&mut self, global: &Path) -> Result<Arc<Map<String, Value>>, String> {
        self.grants.get_or_insert_with(|| crate::custody::read_grants_raw_arc(global)).clone()
    }

    fn active(&mut self, global: &Path, seat: &str, now: f64, reader: Option<&HelperOwners>) -> Result<BTreeMap<String, String>, String> {
        let key = seat.to_ascii_lowercase();
        self.active_helpers
            .entry(key)
            .or_insert_with(|| match reader {
                Some(read) => read(seat),
                None => active_helper_owners_for_seat(global, seat, now, None),
            })
            .clone()
    }

    fn helpers(&mut self, seat: &str, reader: &Helpers) -> Result<BTreeSet<String>, String> {
        let key = seat.to_ascii_lowercase();
        self.helpers.entry(key).or_insert_with(|| reader(seat)).clone()
    }

    fn invalidate_seat(&mut self, seat: &str) {
        let key = seat.to_ascii_lowercase();
        self.grants = None;
        self.active_helpers.remove(&key);
        self.helpers.remove(&key);
        self.standing.living.remove(&key);
    }
}

type InAppKey = (PathBuf, PathBuf, String, bool);

#[derive(Default)]
struct PassReads {
    headless: HashMap<(PathBuf, PathBuf), Result<Arc<fleetd_seats::duty::HeadlessSnapshot>, String>>,
    spawn_takes: HashMap<(PathBuf, u64), Option<Arc<Vec<fleetd_infra::spawnreserve::Take>>>>,
    living_in_app: HashMap<InAppKey, Result<BTreeSet<String>, String>>,
}

std::thread_local! {
    static ACTIVE_PASS: std::cell::RefCell<Option<PassCache>> = const { std::cell::RefCell::new(None) };
    static ACTIVE_PASS_READS: std::cell::RefCell<Option<PassReads>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
std::thread_local! {
    static PASS_HEADLESS_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PASS_SPAWN_TAKES_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct PassScope {
    owned: bool,
}

impl PassScope {
    fn enter() -> Self {
        let already = ACTIVE_PASS.with(|slot| slot.borrow().is_some());
        if already {
            return Self { owned: false };
        }
        ACTIVE_PASS.with(|slot| *slot.borrow_mut() = Some(PassCache::default()));
        ACTIVE_PASS_READS.with(|slot| *slot.borrow_mut() = Some(PassReads::default()));
        Self { owned: true }
    }
}

impl Drop for PassScope {
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        ACTIVE_PASS.with(|slot| *slot.borrow_mut() = None);
        ACTIVE_PASS_READS.with(|slot| *slot.borrow_mut() = None);
    }
}

/// Run `f` inside a reentrant per-pass scope that shares one headless pane snapshot, spawn-reserve read,
/// grants read, and standing-lane cache across all seats touched within `f`, dropping them when `f` returns.
pub fn with_pass_scope<T>(f: impl FnOnce() -> T) -> T {
    let _pass = PassScope::enter();
    f()
}

fn pass_headless(global: &Path, state_root: &Path) -> Result<Arc<fleetd_seats::duty::HeadlessSnapshot>, String> {
    let key = (global.to_path_buf(), state_root.to_path_buf());
    let hit = ACTIVE_PASS_READS.with(|slot| {
        slot.borrow().as_ref().and_then(|reads| reads.headless.get(&key).cloned())
    });
    if let Some(res) = hit {
        return res;
    }
    #[cfg(test)]
    PASS_HEADLESS_READS.with(|c| c.set(c.get() + 1));
    let fresh = fleetd_seats::duty::HeadlessSnapshot::read(global, state_root).map(Arc::new);
    ACTIVE_PASS_READS.with(|slot| {
        if let Some(reads) = slot.borrow_mut().as_mut() {
            reads.headless.insert(key, fresh.clone());
        }
    });
    fresh
}

fn pass_spawn_takes(hooks_root: &Path, ttl: f64, now: f64) -> Option<Arc<Vec<fleetd_infra::spawnreserve::Take>>> {
    let key = (hooks_root.to_path_buf(), ttl.to_bits());
    let hit = ACTIVE_PASS_READS.with(|slot| {
        slot.borrow().as_ref().and_then(|reads| reads.spawn_takes.get(&key).cloned())
    });
    if let Some(res) = hit {
        return res;
    }
    #[cfg(test)]
    PASS_SPAWN_TAKES_READS.with(|c| c.set(c.get() + 1));
    let fresh = fleetd_infra::spawnreserve::takes(hooks_root, ttl, now).ok().map(Arc::new);
    ACTIVE_PASS_READS.with(|slot| {
        if let Some(reads) = slot.borrow_mut().as_mut() {
            reads.spawn_takes.insert(key, fresh.clone());
        }
    });
    fresh
}

fn with_pass<R>(f: impl FnOnce(&mut PassCache) -> R) -> R {
    struct Restore(Option<PassCache>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(pass) = self.0.take() {
                ACTIVE_PASS.with(|slot| *slot.borrow_mut() = Some(pass));
            }
        }
    }
    let taken = ACTIVE_PASS.with(|slot| slot.borrow_mut().take());
    match taken {
        Some(pass) => {
            let mut guard = Restore(Some(pass));
            f(guard.0.as_mut().expect("taken"))
        }
        None => {
            let mut local = PassCache::default();
            f(&mut local)
        }
    }
}

fn invalidate_pass_seat(seat: &str) {
    ACTIVE_PASS.with(|slot| {
        if let Some(pass) = slot.borrow_mut().as_mut() {
            pass.invalidate_seat(seat);
        }
    });
    ACTIVE_PASS_READS.with(|slot| {
        if let Some(reads) = slot.borrow_mut().as_mut() {
            let seat_key = seat.to_ascii_lowercase();
            reads.headless.clear();
            reads.spawn_takes.clear();
            reads.living_in_app.retain(|(_, _, s, _), _| s != &seat_key);
        }
    });
}

#[derive(Default)]
pub struct StandingLaneCache {
    land_doc: Option<Arc<crate::workgc::LandDoc>>,
    settle_s: Option<f64>,
    living: HashMap<String, Result<BTreeSet<String>, String>>,
    tips: HashMap<(String, String), Result<Option<LaneTip>, String>>,
    rooms: HashMap<(String, String, Option<String>), Result<bool, String>>,
}

impl StandingLaneCache {
    fn land_doc(&mut self, global: &Path) -> Arc<crate::workgc::LandDoc> {
        Arc::clone(self.land_doc.get_or_insert_with(|| crate::workgc::land_doc_for(global)))
    }

    fn settle_s(&mut self, global: &Path) -> f64 {
        *self.settle_s.get_or_insert_with(|| move_settle_s(global))
    }

    fn living(&mut self, global: &Path, seat: &str, now: f64, helpers: Option<&Helpers>) -> Result<&BTreeSet<String>, String> {
        let key = seat.to_ascii_lowercase();
        let entry = self.living.entry(key).or_insert_with(|| match helpers {
            Some(read) => read(seat),
            None => seat_living_helper_rows(global, &global.join("fleetd-front"), seat, now, None),
        });
        entry.as_ref().map_err(Clone::clone)
    }

    fn tip(&mut self, global: &Path, repo: &str, lane: &str, lane_state: Option<&LaneState>) -> Result<Option<&LaneTip>, String> {
        let key = (repo.to_owned(), lane.to_owned());
        let entry = self.tips.entry(key).or_insert_with(|| match lane_state {
            Some(read) => read(repo, lane),
            None => lane_tip(repo, lane, Some(global)),
        });
        match entry {
            Ok(opt) => Ok(opt.as_ref()),
            Err(why) => Err(why.clone()),
        }
    }

    fn room_clean(&mut self, repo: &str, lane: &str, explicit_room: Option<&str>) -> Result<bool, String> {
        let key = (repo.to_owned(), lane.to_owned(), explicit_room.map(str::to_owned));
        let entry = self.rooms.entry(key).or_insert_with(|| lane_room_clean(repo, lane, explicit_room));
        entry.clone()
    }
}

/// Optional explicit room/worktree path recorded directly on a custody grant.
fn grant_room(grant: &Map<String, Value>) -> Option<&str> {
    ["worktree", "room", "path", "dir"]
        .into_iter()
        .find_map(|k| grant.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
}

/// Whether `room` is a readable git worktree directory with zero uncommitted or untracked changes.
/// Fails closed (`Err`) on missing, non-directory, non-worktree, or unreadable rooms (`Unread room = holds`).
fn room_is_clean(room: &Path) -> Result<bool, String> {
    let meta = std::fs::symlink_metadata(room)
        .map_err(|e| format!("lane room {} did not read: {e}", room.display()))?;
    if !meta.is_dir() {
        return Err(format!("lane room {} is not a directory", room.display()));
    }
    std::fs::symlink_metadata(room.join(".git"))
        .map_err(|e| format!("lane room {} has no readable .git: {e}", room.display()))?;
    static CLEAN: Kept<bool> = Kept::new();
    // One bound for both answers (goal/12): the kept answer feeds only the periodic standing-lane reads — every
    // decision that gives the room away re-asks inside `roomstatus::fresh` — and the hooks sibling already lets an
    // unstaged edit go unseen for DIRTY_HOLD (60 s) on the same stat_key. CLEAN_HOLD's
    // ten seconds re-asked every settling lane's room on every pass (~1k git starts/hr measured).
    let hold = |_: &bool| DIRTY_HOLD;
    CLEAN.get(room, hold, || {
        let git = crate::git::Git { timeout: std::time::Duration::from_secs(30) };
        let ran = git.call(
            room,
            &["status", "--porcelain"],
            crate::git::How { raw: true, read: true, ..Default::default() },
        );
        if !ran.ok() {
            return Err(format!("git status in {} failed: {}", room.display(), ran.err));
        }
        Ok(ran.out.is_empty())
    })
}

/// Find the registered worktree path that currently checks out `lane/<bare>` or `<bare>` under `<common>/worktrees`.
fn registered_branch_room(common: &Path, bare: &str) -> Result<Option<PathBuf>, String> {
    let want_lane = format!("ref: refs/heads/lane/{bare}");
    let want_bare = format!("ref: refs/heads/{bare}");
    let entries = match std::fs::read_dir(common.join("worktrees")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("worktree registry under {} did not read: {e}", common.display())),
    };
    for entry in entries {
        let admin = entry.map_err(|e| format!("worktree registry entry did not read: {e}"))?.path();
        let Ok(head_bytes) = crate::retire::read_small(&admin.join("HEAD"), 4096, true) else { continue };
        let head = String::from_utf8_lossy(&head_bytes);
        let head = head.trim();
        if head != want_lane && head != want_bare {
            continue;
        }
        let back_bytes = crate::retire::read_small(&admin.join("gitdir"), 4096, true)
            .map_err(|e| format!("worktree gitdir {} did not read: {e}", admin.display()))?;
        let back = String::from_utf8_lossy(&back_bytes);
        let Some(parent) = Path::new(back.trim()).parent().filter(|p| p.is_absolute()) else {
            return Err(format!("worktree gitdir {} is not an absolute path", admin.display()));
        };
        return Ok(Some(parent.to_path_buf()));
    }
    Ok(None)
}

fn lane_room_clean(repo: &str, lane: &str, explicit_room: Option<&str>) -> Result<bool, String> {
    if let Some(path) = explicit_room {
        return room_is_clean(Path::new(path));
    }
    let bare = lane.strip_prefix("lane/").unwrap_or(lane);
    let trimmed = repo.trim_end_matches('/');
    let checkout = trimmed.strip_suffix("/.git").unwrap_or(trimmed);
    let common = {
        let p = Path::new(trimmed);
        if p.is_dir() && p.join("HEAD").is_file() {
            Some(p.to_path_buf())
        } else {
            crate::vcs::common_of(Path::new(checkout)).map(|(_, c)| c)
        }
    };
    for cand_str in [format!("{checkout}-wt/{bare}"), format!("{checkout}-wt/seats/{bare}")] {
        let cand = PathBuf::from(cand_str);
        match std::fs::symlink_metadata(&cand) {
            Ok(_) if crate::gone::is(&cand) => {}
            Ok(m) if m.is_dir() => {
                if !room_is_clean(&cand)? {
                    return Ok(false);
                }
                if let Some(common_dir) = common.as_deref() {
                    if let Some(other) = registered_branch_room(common_dir, bare)? {
                        if other != cand && !room_is_clean(&other)? {
                            return Ok(false);
                        }
                    }
                }
                return Ok(true);
            }
            Ok(_) => return Err(format!("lane room {} is not a directory", cand.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("lane room {} did not read: {e}", cand.display())),
        }
    }
    let Some(common) = common else {
        return Err(format!("repo git dir for {repo} did not read"));
    };
    if let Some(room) = registered_branch_room(&common, bare)? {
        return room_is_clean(&room);
    }
    if let Ok(head_bytes) = crate::retire::read_small(&common.join("HEAD"), 4096, true) {
        let head = String::from_utf8_lossy(&head_bytes);
        let head = head.trim();
        if head == format!("ref: refs/heads/lane/{bare}") || head == format!("ref: refs/heads/{bare}") {
            return room_is_clean(Path::new(checkout));
        }
    }
    Err(format!("no worktree room found for lane {bare}"))
}

pub fn seat_living_helper_rows(
    global: &Path,
    state_root: &Path,
    seat: &str,
    now: f64,
    claude_census: Option<&fleetd_seats::helperdoor::SubagentCensus>,
) -> Result<BTreeSet<String>, String> {
    seat_living_helper_rows_with_headless(global, state_root, seat, now, claude_census, None)
}

fn seat_living_helper_rows_with_headless(
    global: &Path,
    state_root: &Path,
    seat: &str,
    now: f64,
    claude_census: Option<&fleetd_seats::helperdoor::SubagentCensus>,
    headless: Option<&fleetd_seats::duty::HeadlessSnapshot>,
) -> Result<BTreeSet<String>, String> {
    let mut rows = match headless {
        Some(snap) => snap.helper_rows(seat),
        None => pass_headless(global, state_root)?.helper_rows(seat),
    };
    let has_census = claude_census.is_some() || crate::lane_census::bound_claude_census(global).is_some();
    let in_app_key = (
        global.to_path_buf(),
        state_root.to_path_buf(),
        seat.to_ascii_lowercase(),
        has_census,
    );
    let cached = ACTIVE_PASS_READS.with(|slot| {
        let guard = slot.borrow();
        let reads = guard.as_ref()?;
        reads.living_in_app.get(&in_app_key).cloned().or_else(|| {
            // If an earlier caller in the same pass scope already read this seat with an explicit census
            // (e.g. plan-lead-tick's carried_map), reuse that result instead of cold-scanning without census.
            (!has_census)
                .then(|| {
                    let census_key = (
                        in_app_key.0.clone(),
                        in_app_key.1.clone(),
                        in_app_key.2.clone(),
                        true,
                    );
                    reads.living_in_app.get(&census_key).cloned()
                })
                .flatten()
        })
    });
    let in_app = match cached {
        Some(res) => res?,
        None => {
            let res = if state_root != global.join("fleetd-front") && state_root.join("seats").is_dir() {
                crate::lane_census::living_in_app_helper_rows_in(
                    global,
                    Some(state_root),
                    seat,
                    now,
                    claude_census,
                    &fleetd_seats::lifecycle::RealStat::at(Path::new("/proc")),
                )
            } else {
                crate::lane_census::living_in_app_helper_rows(global, seat, now, claude_census)
            };
            ACTIVE_PASS_READS.with(|slot| {
                if let Some(reads) = slot.borrow_mut().as_mut() {
                    reads.living_in_app.insert(in_app_key, res.clone());
                }
            });
            res?
        }
    };
    rows.extend(in_app.into_iter().map(|r| fleetd_infra::helperplaces::split_row_key(&r).0.to_owned()));
    Ok(rows)
}

pub fn active_helper_owners_for_seat(
    global: &Path,
    seat: &str,
    now: f64,
    running: Option<&crate::lane_census::Running<'_>>,
) -> Result<BTreeMap<String, String>, String> {
    active_helper_owners_for_seat_in(global, &global.join("fleetd-front"), seat, now, running)
}

/// [`active_helper_owners_for_seat`] with an explicit front `state_root` (used by `fleetd-front` when its state
/// root is configured outside `<global>/fleetd-front`).
pub fn active_helper_owners_for_seat_in(
    global: &Path,
    state_root: &Path,
    seat: &str,
    now: f64,
    running: Option<&crate::lane_census::Running<'_>>,
) -> Result<BTreeMap<String, String>, String> {
    active_helper_owners_for_seat_with_census(global, state_root, seat, now, running, None)
}

/// [`active_helper_owners_for_seat_in`] with an optional planner-backed Claude [`SubagentCensus`] so
/// `helperdoor::living_brief` skips already-ended subagents without `finished: true` and AGY sessions
/// already walked by `lane_census::running_helper_rows` are not walked a second time.
pub fn active_helper_owners_for_seat_with_census(
    global: &Path,
    state_root: &Path,
    seat: &str,
    now: f64,
    running: Option<&crate::lane_census::Running<'_>>,
    claude_census: Option<&fleetd_seats::helperdoor::SubagentCensus>,
) -> Result<BTreeMap<String, String>, String> {
    active_helper_owners_for_row_in(global, state_root, seat, None, now, running, claude_census)
}

pub fn active_helper_owners_for_row_in(
    global: &Path,
    state_root: &Path,
    seat: &str,
    row_owner: Option<&str>,
    now: f64,
    running: Option<&crate::lane_census::Running<'_>>,
    claude_census: Option<&fleetd_seats::helperdoor::SubagentCensus>,
) -> Result<BTreeMap<String, String>, String> {
    fleetd_bones::clock::note_spent("helper_owners", || {
        active_helper_owners_for_row_read(global, state_root, seat, row_owner, now, running, claude_census)
    })
}

fn active_helper_owners_for_row_read(
    global: &Path,
    state_root: &Path,
    seat: &str,
    row_owner: Option<&str>,
    now: f64,
    running: Option<&crate::lane_census::Running<'_>>,
    claude_census: Option<&fleetd_seats::helperdoor::SubagentCensus>,
) -> Result<BTreeMap<String, String>, String> {
    let headless = pass_headless(global, state_root)?;
    let mut owners = headless.helper_owners(None);
    let v = super::values_arc(global);
    let memo_s = v.get("stopguard.slots_memo_s").and_then(Value::as_f64).filter(|n| n.is_finite() && *n > 0.0).unwrap_or(300.0);
    let max_bytes = v.get("planner.slots_memo_max_bytes").and_then(Value::as_f64).filter(|n| n.is_finite() && *n >= 1.0).unwrap_or(65536.0) as u64;
    let knobs = crate::lane_census::Knobs::of(&v).ok();
    let mut add_in_agent = |target_seat: &str| -> Result<(), String> {
        let memo_path = crate::lane_census::slots_memo_path(global, &v, target_seat);
        let mut agy_covered = false;
        if let Ok(Some(session)) = crate::lane_census::session_from_memo(&memo_path, target_seat, now, memo_s, max_bytes) {
            if let Some(knobs) = knobs.as_ref() {
                for (row, who) in crate::lane_census::running_helper_rows(Some(&session), target_seat, now, knobs, running)? {
                    let base = fleetd_infra::helperplaces::split_row_key(&row).0.to_owned();
                    owners.entry(base).or_insert(who);
                }
                let tpath = session.get("transcript_path").and_then(Value::as_str).unwrap_or("");
                if !tpath.is_empty() && tpath.contains(".gemini") {
                    agy_covered = true;
                }
            }
        }
        if agy_covered {
            // `running_helper_rows` already walked the AGY parent (depth < 4) using the fresh memo;
            // enrich with headless helper cwd/cmdline rows without re-walking AGY transcripts.
            for row in headless.helper_rows(target_seat) {
                owners.entry(row).or_insert_with(|| format!("headless helper of {target_seat}"));
            }
        } else {
            // Fail-closed in-app check for live hook-bearing seats with stale/missing slots memos (`seat_living_helper_rows`).
            for row in seat_living_helper_rows_with_headless(global, state_root, target_seat, now, claude_census, Some(&headless))? {
                owners.entry(row).or_insert_with(|| format!("in-agent helper of {target_seat}"));
            }
        }
        Ok(())
    };
    add_in_agent(seat)?;
    if let Some(owner) = row_owner.map(str::trim).filter(|o| !o.is_empty() && !o.eq_ignore_ascii_case(seat)) {
        add_in_agent(owner)?;
    }
    let ttl = fleetd_infra::spawnreserve::RESERVATION_TTL_S;
    let hooks_root = global.join(".state/hooks");
    if let Some(takes) = pass_spawn_takes(&hooks_root, ttl, now) {
        for take in takes.iter() {
            for row in &take.rows {
                let base = fleetd_infra::helperplaces::split_row_key(row).0.to_owned();
                owners.entry(base).or_insert_with(|| take.owner_words());
            }
        }
    }
    Ok(owners)
}

pub fn landed_lane_note(row: &str, landed: &[LandedLane]) -> Option<String> {
    if landed.is_empty() {
        return None;
    }
    let parts: Vec<String> = landed.iter().map(|l| format!("{} (lane {})", l.sha, l.lane)).collect();
    Some(format!(
        "Prior lane work for {row} already landed on main at {}: inspect the landed commit against {row}'s done criterion and either propose the close or do what is left.",
        parts.join(", ")
    ))
}

/// What the next helper on `row` is told when commits on main name it: which, and to run the criterion's check
/// first, with the words that end the row. It takes the place of [`landed_lane_note`].
pub fn on_main_note(global: &Path, row: &Map<String, Value>) -> Option<String> {
    const SHOWN: usize = 3;
    // A project whose git does not read leaves the helper with what the lanes say.
    let mut commits = super::rowclock::on_trunk(global, row).ok()?;
    // The door's own undo of some lane names the row too, and is no work on it.
    commits.retain(|(_, _, said)| !said.starts_with("take out "));
    let newest = &commits.first()?.0;
    let id = row.get("id").and_then(Value::as_str)?;
    let mut named: Vec<String> = commits.iter().take(SHOWN)
        .map(|(sha, at, said)| format!("{} \"{}\" ({})", crate::resident::short12(sha), said.lines().next().unwrap_or(""), crate::clock::iso(*at)))
        .collect();
    if commits.len() > SHOWN {
        named.push(format!("{} older", commits.len() - SHOWN));
    }
    let close = commits.iter().find(|(sha, ..)| crate::verbs::selfclose::unfit(global, row, None, &[sha]).is_none())
        .map_or_else(|| format!("FULL-SHA ({})", crate::verbs::selfclose::NO_COMMIT), |(sha, ..)| crate::resident::short12(sha).to_string());
    Some(format!(
        "Already on main for {id}: {}. FIRST, before you read further or build, run the check its criterion names, once. \
         MET: say what you saw, fab task comment {id} 'SEEN: I ran <what you typed>, it said \"<what came back>\"', then end the row now with the commit that meets it: \
         fab task close {id} {close} (the door prints the criteria itself), and stop. The answer that it is a proposal its lead confirms is an end too. No second proof, and no test taken apart to see it red. \
         THE CLOSE SAYS IT IS NOT YET IN THE LIVE VERSION: fab task update {id} --after live:{newest}, and stop. \
         ONLY TIME CAN SHOW THE REST (a day live, a later count): fab task update {id} --after at:YYYY-MM-DDTHH:MM:SSZ, and stop. \
         NOT MET: name it, fleet step {id} --act 'path:line, what is missing' --recheck 6h, and do only that.",
        named.join(", "),
    ))
}

/// What `row` asks of its next helper, as one digest: its next step, its criteria, its wait, and the last word anybody but
/// `seat` left. A helper that names what is missing (a STEP) changes it; its report, a close it proposed or its own
/// BLOCKED ended by time do not.
fn asked_of(seat: &str, row: &Map<String, Value>) -> Option<String> {
    let theirs = row.get("comments").and_then(Value::as_array).and_then(|all| {
        all.iter().rfind(|c| c.get("by").and_then(Value::as_str).is_some_and(|by| !by.eq_ignore_ascii_case(seat) && by != "fleetd"))
    });
    let asks = json!([row.get("next"), row.get("criteria"), row.get("criterion"), row.get("after"), theirs]);
    Some(fleetd_infra::crypto::sha256_hex(fleetd_infra::json::encode_compact_sorted(&asks).ok()?.as_bytes())[..16].to_owned())
}

pub fn comment_wakes_look(global: &Path, root: &Path, row: &crate::record::Row, since: f64) -> bool {
    let owners = fleetd_seats::wake::rest::owner_names(global);
    let project = crate::verbs::tagged_project(row);
    row.get("comments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|c| {
            let by = c.get("by").and_then(Value::as_str).unwrap_or("").trim();
            let at = c.get("at").or_else(|| c.get("ts")).and_then(fleetd_bones::seat_passes::parse_ts_epoch).unwrap_or(0.0);
            at > since
                && !by.is_empty()
                && by != "fleetd"
                && (fleetd_seats::wake::rest::is_owner_name(by, &owners)
                    || crate::actuator::is_project_lead(root, project, by)
                    || by == crate::record::owner_of(row))
        })
}

/// The landed commit SHA on main from `doc.rows` for `asked_tip`, when present and not taken out.
fn row_commit(doc: &crate::workgc::LandDoc, asked_tip: &str) -> Option<String> {
    let row = doc.rows.get(asked_tip)?;
    (row.out.is_none() && !row.commit.is_empty()).then(|| row.commit.to_string())
}

/// The landing timestamp (unix seconds) from `doc.rows` for `asked_tip`, when it was not taken out.
fn row_land_ts(doc: &crate::workgc::LandDoc, asked_tip: &str) -> Option<f64> {
    let row = doc.rows.get(asked_tip)?;
    if row.out.is_some() {
        return None;
    }
    fleetd_bones::seat_passes::parse_ts_epoch(&Value::from(&*row.at)).filter(|ts| ts.is_finite())
}

/// Newest landing timestamp across all active (non-out) landings recorded for `tips`; `None` if any active row's
/// timestamp is unreadable so settle-window checks fail closed.
fn latest_branch_land_ts(doc: &crate::workgc::LandDoc, tips: &BTreeSet<String>) -> Option<f64> {
    let mut latest: Option<f64> = None;
    for t in tips {
        if doc.out.contains(t.as_str()) {
            continue;
        }
        let Some(row) = doc.rows.get(t.as_str()) else { continue };
        if row.out.is_some() {
            continue;
        }
        let ts = row_land_ts(doc, t)?;
        latest = Some(latest.map_or(ts, |prev| prev.max(ts)));
    }
    latest
}

struct LandedProof {
    sha: String,
    land_ts: Option<f64>,
}

fn landed_sha_for_tip(
    lane: &str,
    tip: &LaneTip,
    doc: &crate::workgc::LandDoc,
    repo: &str,
    grant_ts: Option<f64>,
    room: Option<&str>,
) -> Option<LandedProof> {
    if !tip.on_main || doc.unreadable {
        return None;
    }
    if doc.out.contains(&tip.sha) || doc.waits.contains(&tip.sha) {
        return None;
    }
    let branch = if lane.starts_with("lane/") { lane.to_owned() } else { format!("lane/{lane}") };
    if let Some(tips) = doc.lanes.get(&branch).or_else(|| doc.lanes.get(lane)) {
        if tips.contains(&tip.sha) {
            let sha = row_commit(doc, &tip.sha).unwrap_or_else(|| tip.sha.clone());
            let land_ts = match (row_land_ts(doc, &tip.sha), latest_branch_land_ts(doc, tips)) {
                (Some(a), Some(b)) => Some(a.max(b)),
                _ => None,
            };
            return Some(LandedProof { sha, land_ts });
        }
        let mut active: Vec<(f64, &str, Option<f64>, String)> = tips
            .iter()
            .filter(|t| !doc.out.contains(t.as_str()))
            .filter_map(|t| {
                let row = doc.rows.get(t.as_str())?;
                if row.out.is_some() {
                    return None;
                }
                let at = &*row.at;
                let ts = row_land_ts(doc, t);
                let sha = if row.commit.is_empty() { t.clone() } else { row.commit.to_string() };
                Some((ts.unwrap_or(f64::INFINITY), at, ts, sha))
            })
            .collect();
        active.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)).then_with(|| a.3.cmp(&b.3)));
        if let Some((_, _, land_ts, sha)) = active.pop() {
            return Some(LandedProof { sha, land_ts });
        }
        if let Some(t) = tips.iter().rev().find(|t| !doc.out.contains(t.as_str())) {
            return Some(LandedProof { sha: t.clone(), land_ts: None });
        }
    }
    let mut elsewhere = false;
    let mut land_ts: Option<f64> = None;
    for (asked, row) in &doc.rows {
        if *row.commit != *tip.sha {
            continue;
        }
        if doc.out.contains(asked.as_str()) || row.out.is_some() {
            continue;
        }
        elsewhere = true;
        if let Some(ts) = row_land_ts(doc, asked) {
            land_ts = Some(land_ts.map_or(ts, |latest| latest.max(ts)));
        }
    }
    if elsewhere && lane_own_work_since(repo, lane, tip, grant_ts, room) {
        return Some(LandedProof { sha: tip.sha.clone(), land_ts });
    }
    tip.own_commit.then(|| LandedProof { sha: tip.sha.clone(), land_ts: tip.commit_ts })
}

fn lane_own_work_since(repo: &str, lane: &str, tip: &LaneTip, grant_ts: Option<f64>, room: Option<&str>) -> bool {
    let Some(since) = grant_ts.filter(|t| t.is_finite()) else { return false };
    lane_branch_committed_since(repo, lane, &tip.sha, since)
        || room.is_some_and(|room| room_head_committed_since(room, &tip.sha, since))
}

/// Whether the lane's worktree room shows a commit of its own after `since` — the grant's own log half of
/// [`lane_own_work_since`], covering commits made in the room off the branch's own reflog (detached HEAD).
/// An unreadable room or absent log answers `false` (no proof, never a guess).
fn room_head_committed_since(room: &str, tip_sha: &str, since: f64) -> bool {
    let Some(gitdir) = crate::vcs::gitdir_of(Path::new(room)) else { return false };
    let Ok(bytes) = crate::retire::read_small(&gitdir.join("logs/HEAD"), 1 << 20, true) else { return false };
    reflog_committed_after(&String::from_utf8_lossy(&bytes), since, tip_sha)
}

/// Whether the lane's branch reflog shows a commit of its own after `since` (epoch seconds) — the "branch log
/// shows a commit after the grant began" half of [`lane_own_work_since`]. Reads `<common>/logs/refs/heads/...`
/// for `lane/<bare>` and `<bare>`; unread or absent logs answer `false` (no proof, never a guess).
fn lane_branch_committed_since(repo: &str, lane: &str, tip_sha: &str, since: f64) -> bool {
    let checkout = repo.strip_suffix("/.git").unwrap_or(repo);
    let bare = lane.strip_prefix("lane/").unwrap_or(lane);
    let trimmed = repo.trim_end_matches('/');
    let common = {
        let p = Path::new(trimmed);
        if p.is_dir() && p.join("HEAD").is_file() {
            Some(p.to_path_buf())
        } else {
            crate::vcs::common_of(Path::new(checkout)).map(|(_, c)| c)
        }
    };
    let Some(common) = common else { return false };
    [format!("refs/heads/lane/{bare}"), format!("refs/heads/{bare}")].iter().any(|branch_ref| {
        let Ok(bytes) = crate::retire::read_small(&common.join("logs").join(branch_ref), 1 << 20, true) else {
            return false;
        };
        reflog_committed_after(&String::from_utf8_lossy(&bytes), since, tip_sha)
    })
}

/// Whether any reflog line commits work onto the branch after `since` — the any-commit form of
/// [`reflog_made_tip`]'s action test, for every line not only the tip's own transition.
fn reflog_committed_after(text: &str, since: f64, tip: &str) -> bool {
    text.lines().any(|line| {
        let Some((head, said)) = line.split_once('\t') else { return false };
        // `<old> <new> <ident> <epoch> <tz>`: the epoch is the head's penultimate word.
        let epoch = head.split_whitespace().rev().nth(1).and_then(|w| w.parse::<f64>().ok());
        epoch.is_some_and(|t| t.is_finite() && t > since) && reflog_action_committed(said, tip)
    })
}

/// Whether a reflog action word commits work onto the branch — the set [`reflog_made_tip`] credits.
fn reflog_action_committed(said: &str, tip: &str) -> bool {
    let said = said.to_ascii_lowercase();
    let tip_lower = tip.to_ascii_lowercase();
    !said.contains("fast-forward")
        && (["commit:", "commit (", "cherry-pick:", "revert:"].iter().any(|w| said.starts_with(w))
            || (said.starts_with("merge ") && said.contains("merge made by"))
            || ["rebase (pick)", "rebase (reword)", "rebase (squash)", "rebase (fixup)", "rebase (continue)"].iter().any(|w| said.starts_with(w))
            || (said.starts_with("rebase (finish):") && !said.ends_with(&tip_lower)))
}

enum GrantStatus {
    Released(String),
    Settling { sha: String, until_s: i64 },
    Blocked,
}

/// Evaluate one live lane grant `(lane, holder, repo)` for `task_id` at `now`: returns `Released(landed_sha)` only
/// when no helper of `holder` is alive on `task_id`, the lane's work is proven landed on main, its worktree room is
/// readable and clean (`Unread room = holds`), AND both its last commit and landing are at least
/// `runnext.move_settle_s` old; returns `Settling { sha, until_s }` when held ONLY by the settle clock; otherwise
/// `Blocked`.
#[allow(clippy::too_many_arguments)]
fn grant_landed_status(
    global: &Path,
    now: f64,
    task_id: &str,
    lane: &str,
    holder: &str,
    repo: Option<&str>,
    explicit_room: Option<&str>,
    helpers: Option<&Helpers>,
    lane_state: Option<&LaneState>,
    grant_ts: Option<f64>,
    cache: &mut StandingLaneCache,
) -> GrantStatus {
    let Some(repo) = repo.filter(|r| !r.is_empty()) else {
        return GrantStatus::Blocked;
    };
    if !holder.is_empty() {
        let Ok(living) = cache.living(global, holder, now, helpers) else {
            return GrantStatus::Blocked;
        };
        if living.contains(task_id) {
            return GrantStatus::Blocked;
        }
    }
    let Ok(Some(tip)) = cache.tip(global, repo, lane, lane_state) else {
        return GrantStatus::Blocked;
    };
    let tip = tip.clone();
    if !tip.on_main {
        return GrantStatus::Blocked;
    }
    let doc = cache.land_doc(global);
    let Some(proof) = landed_sha_for_tip(lane, &tip, &doc, repo, grant_ts, explicit_room) else {
        return GrantStatus::Blocked;
    };
    if !matches!(cache.room_clean(repo, lane, explicit_room), Ok(true)) {
        return GrantStatus::Blocked;
    }
    let settle_s = cache.settle_s(global);
    if settle_s > 0.0 {
        let (Some(commit_ts), Some(land_ts)) = (
            tip.commit_ts.filter(|t| t.is_finite()),
            proof.land_ts.filter(|t| t.is_finite()),
        ) else {
            return GrantStatus::Blocked;
        };
        let latest = commit_ts.max(land_ts);
        if now - latest < settle_s {
            return GrantStatus::Settling { sha: proof.sha, until_s: (latest + settle_s).ceil() as i64 };
        }
    }
    GrantStatus::Released(proof.sha)
}

#[allow(clippy::too_many_arguments)]
fn grant_landed_sha(
    global: &Path,
    now: f64,
    task_id: &str,
    lane: &str,
    holder: &str,
    repo: Option<&str>,
    explicit_room: Option<&str>,
    helpers: Option<&Helpers>,
    lane_state: Option<&LaneState>,
    grant_ts: Option<f64>,
    cache: &mut StandingLaneCache,
) -> Option<String> {
    match grant_landed_status(global, now, task_id, lane, holder, repo, explicit_room, helpers, lane_state, grant_ts, cache) {
        GrantStatus::Released(sha) => Some(sha),
        GrantStatus::Settling { .. } | GrantStatus::Blocked => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn left_lane(
    global: &Path,
    now: f64,
    task_id: &str,
    lane: &str,
    seat: &str,
    grant: &Map<String, Value>,
    helpers: Option<&Helpers>,
    lane_state: Option<&LaneState>,
    cache: &mut StandingLaneCache,
) -> Option<LeftLane> {
    let mut quiet_s = seconds(global, LEFT_START_KEY, LEFT_START_DEFAULT_S);
    if quiet_s <= 0.0 || fleetd_seats::duty::helper_lane(seat, task_id).as_deref() != Some(lane) {
        return None;
    }
    let mut last = grant.get("ts").and_then(fleetd_bones::seat_passes::parse_ts_epoch)?;
    let repo = grant.get("repo").and_then(Value::as_str)?;
    if now - last < quiet_s || cache.living(global, seat, now, helpers).ok()?.contains(task_id) {
        return None;
    }
    let tip = cache.tip(global, repo, lane, lane_state).ok()??.clone();
    let doc = cache.land_doc(global);
    if doc.unreadable || doc.waits.contains(&tip.sha) || doc.out.contains(&tip.sha) {
        return None;
    }
    let grant_ts = grant.get("ts").and_then(fleetd_bones::seat_passes::parse_ts_epoch);
    let landed = landed_sha_for_tip(lane, &tip, &doc, repo, grant_ts, grant_room(grant));
    if let Some(proof) = &landed {
        quiet_s = quiet_s.max(cache.settle_s(global));
        last = last.max(proof.land_ts?);
    }
    // The room `fab work claim` makes for the lane, where the next helper is started.
    let room = PathBuf::from(format!("{}-wt/{lane}", repo.trim_end_matches('/').strip_suffix("/.git")?));
    if grant_room(grant).is_some_and(|named| Path::new(named) != room) {
        return None;
    }
    let log = std::fs::metadata(crate::vcs::gitdir_of(&room)?.join("logs/HEAD")).and_then(|m| m.modified()).ok()?;
    last = last.max(secs(log));
    if now - last < quiet_s {
        return None;
    }
    let changed = fleetd_seats::duty::room_changed_at_kept(&room).ok()?;
    // Landed and clean is the settled lane's own question ([`grant_landed_status`]).
    if changed.is_some_and(|at| now - at < quiet_s) || (landed.is_some() && changed.is_none()) {
        return None;
    }
    if crate::retire::occupants(&room).ok()?.is_some() {
        return None;
    }
    Some(LeftLane { lane: lane.to_owned(), sha: (tip.ahead > 0 || tip.own_commit).then_some(tip.sha), dirty: changed.is_some() })
}

/// What the next helper on `row` is told of the work before it: what is on main (`on_main`, else the landed lanes,
/// [`landed_lane_note`]), and the lane it goes on in.
fn before_note(row: &str, standing: &StandingLanes, on_main: Option<String>) -> Option<String> {
    let left = standing.left.get(row).map(|l| {
        format!("A helper before you left this lane ({}) at {}, {}: go on from there; if the work is done, say so and propose the close.",
            l.lane, l.sha.as_deref().unwrap_or("no commit"), if l.dirty { "dirty" } else { "clean" })
    });
    let landed = on_main.or_else(|| landed_lane_note(row, standing.landed.get(row).map(Vec::as_slice).unwrap_or(&[])));
    match (landed, left) {
        (Some(landed), Some(left)) => Some(format!("{landed} {left}")),
        (landed, left) => landed.or(left),
    }
}

/// Format an explicit settle-clock wait reason when every blocking lane for `id` is held ONLY by `runnext.move_settle_s`.
fn settle_hold_reason(standing: &StandingLanes, id: &str) -> Option<String> {
    let lanes = standing.blocking.get(id)?;
    let settling = standing.settling.get(id)?;
    if lanes.is_empty() || settling.len() != lanes.len() {
        return None;
    }
    let latest = settling.iter().max_by(|a, b| {
        a.until_s.cmp(&b.until_s).then_with(|| a.lane.cmp(&b.lane)).then_with(|| a.sha.cmp(&b.sha))
    })?;
    let iso = crate::clock::iso(latest.until_s as f64);
    let hhmm = iso.get(11..16).unwrap_or("??:??");
    let short_sha = &latest.sha[..latest.sha.len().min(12)];
    Some(format!("held till {hhmm}Z (settle), landed as {short_sha}"))
}

#[derive(Clone, Debug)]
struct IndexedGrant {
    lane: String,
    holder: String,
    repo: Option<String>,
    room: Option<String>,
    end: f64,
    started: Option<f64>,
}

/// Inverted index of custody grants by `task/N` id, built once per pass so O(1) lookup replaces scanning
/// every grant in `.claims.json` on every open task row.
#[derive(Clone, Debug, Default)]
pub struct GrantTaskIndex {
    by_task: HashMap<String, Vec<IndexedGrant>>,
}

impl GrantTaskIndex {
    pub fn from_grants(rows: &Map<String, Value>) -> Self {
        let mut by_task: HashMap<String, Vec<IndexedGrant>> = HashMap::new();
        for (resource, val) in rows {
            if resource == crate::custody::FENCE {
                continue;
            }
            let Some(grant) = val.as_object() else { continue };
            let Some(end) = crate::custody::Grants::end(grant) else { continue };
            let Some(lane) = crate::custody::worktree_lane(resource) else { continue };
            let holder = grant.get("holder").and_then(Value::as_str).unwrap_or("").trim().to_owned();
            let repo = grant.get("repo").and_then(Value::as_str).map(str::to_owned);
            let room = grant_room(grant).map(str::to_owned);
            let ids = crate::custody::grant_task_ids(lane, grant.get("task").and_then(Value::as_str));
            if ids.is_empty() {
                continue;
            }
            let started = grant.get("ts").and_then(fleetd_bones::seat_passes::parse_ts_epoch);
            let entry = IndexedGrant { lane: lane.to_owned(), holder, repo, room, end, started };
            for id in ids {
                by_task.entry(id).or_default().push(entry.clone());
            }
        }
        Self { by_task }
    }
}

/// The "lane" that stands for an owner whose living helpers did not read.
pub const HELPERS_UNREAD: &str = "living helpers did not read";

/// Same as [`blocking_lanes_for_row`], using a prebuilt [`GrantTaskIndex`] for O(1) task lookup per row.
pub fn blocking_lanes_for_row_indexed(
    global: &Path,
    index: &GrantTaskIndex,
    now: f64,
    task_id: &str,
    only_holder: Option<&str>,
    cache: &mut StandingLaneCache,
) -> Vec<(String, String)> {
    let mut blocking: Vec<(String, String)> = Vec::new();
    if let Some(grants) = index.by_task.get(task_id) {
        for g in grants {
            if g.end <= now {
                continue;
            }
            if let Some(want) = only_holder {
                if !g.holder.eq_ignore_ascii_case(want) {
                    continue;
                }
            }
            if grant_landed_sha(
                global,
                now,
                task_id,
                &g.lane,
                &g.holder,
                g.repo.as_deref(),
                g.room.as_deref(),
                None,
                None,
                g.started,
                cache,
            )
            .is_some()
            {
                continue;
            }
            let pair = (g.lane.clone(), g.holder.clone());
            if !blocking.contains(&pair) {
                blocking.push(pair);
            }
        }
    }
    if blocking.is_empty() {
        if let Some(holder) = only_holder.filter(|h| !h.is_empty()) {
            match cache.living(global, holder, now, None) {
                Ok(living) if living.contains(task_id) => blocking.push(("living helper".to_owned(), holder.to_owned())),
                Ok(_) => {}
                Err(_) => blocking.push((HELPERS_UNREAD.to_owned(), holder.to_owned())),
            }
        }
    }
    blocking.sort();
    blocking
}

pub fn blocking_lanes_for_row(
    global: &Path,
    rows: &Map<String, Value>,
    now: f64,
    task_id: &str,
    only_holder: Option<&str>,
    cache: &mut StandingLaneCache,
) -> Vec<(String, String)> {
    let mut blocking: Vec<(String, String)> = Vec::new();
    for (resource, val) in rows {
        if resource == crate::custody::FENCE {
            continue;
        }
        let Some(grant) = val.as_object() else { continue };
        if !crate::custody::Grants::end(grant).is_some_and(|end| end > now) {
            continue;
        }
        let Some(lane) = crate::custody::worktree_lane(resource) else { continue };
        let holder = grant.get("holder").and_then(Value::as_str).unwrap_or("").trim();
        if let Some(want) = only_holder {
            if !holder.eq_ignore_ascii_case(want) {
                continue;
            }
        }
        let ids = crate::custody::grant_task_ids(lane, grant.get("task").and_then(Value::as_str));
        if !ids.iter().any(|id| id == task_id) {
            continue;
        }
        let repo = grant.get("repo").and_then(Value::as_str);
        let grant_ts = grant.get("ts").and_then(fleetd_bones::seat_passes::parse_ts_epoch);
        if grant_landed_sha(global, now, task_id, lane, holder, repo, grant_room(grant), None, None, grant_ts, cache).is_some() {
            continue;
        }
        let pair = (lane.to_owned(), holder.to_owned());
        if !blocking.contains(&pair) {
            blocking.push(pair);
        }
    }
    if blocking.is_empty() {
        if let Some(holder) = only_holder.filter(|h| !h.is_empty()) {
            match cache.living(global, holder, now, None) {
                Ok(living) if living.contains(task_id) => blocking.push(("living helper".to_owned(), holder.to_owned())),
                Ok(_) => {}
                Err(_) => blocking.push((HELPERS_UNREAD.to_owned(), holder.to_owned())),
            }
        }
    }
    blocking.sort();
    blocking
}

/// One standing lane's branch read against the trunk: `repo` is the claims grant's gitdir (`<checkout>/.git`), `lane`
/// the bare lane name. Ok(None): the lane's branch does not resolve, so there is nothing to land and nothing to say.
/// Err names what did not read.
pub type LaneState = Arc<dyn Fn(&str, &str) -> Result<Option<LaneTip>, String> + Send + Sync>;

/// A task row's revision to lane-fill, `<moves>/<whole>`: `whole` is every byte of it, `moves` leaves out what a
/// comment or a plain observation by `seat` itself writes, so it changes only when somebody else or the row's state
/// does.
pub fn row_rev(seat: &str, row: &Map<String, Value>) -> Option<String> {
    const STAMPS: [&str; 14] = ["after_begun", "at", "ts", "last_updated", "native_revision", "read_root", "ev", "by", "rev", "note", "touched", "history", "comments", "comment_archives"];
    let own = |v: &Value| v.get("by").and_then(Value::as_str).is_some_and(|by| by.eq_ignore_ascii_case(seat));
    let hash = |row: &Map<String, Value>| {
        let body = fleetd_infra::json::encode_compact_sorted(&Value::Object(row.clone())).ok()?;
        Some(fleetd_infra::crypto::sha256_hex(body.as_bytes())[..16].to_owned())
    };
    let whole = hash(row)?;
    let mut moves = row.clone();
    moves.retain(|key, v| !v.is_null() && !STAMPS.contains(&key.as_str()) && !(key == "observed" && own(v) && v.get("commit").is_none_or(Value::is_null)));
    // The last word anybody else left: the seat's own later comments push older ones off the row.
    let theirs = row.get("comments").and_then(Value::as_array).and_then(|all| all.iter().rfind(|c| !own(c)));
    moves.insert("comments".into(), theirs.cloned().unwrap_or(Value::Null));
    Some(format!("{}/{whole}", hash(&moves)?))
}

/// Whether a row at revision `now` stands as it did at `was` ([`row_rev`]); a `was` with one part, as releases before it
/// wrote, is the whole row.
fn unmoved(was: &str, now: &str) -> bool {
    match (was.split_once('/'), now.split_once('/')) {
        (Some((was, _)), Some((now, _))) => was == now,
        (None, Some((_, whole))) => was == whole,
        _ => was == now,
    }
}

/// One helper the ledger holds: the row, when it was started, its pane handle (empty while the launch runs) and the row's
/// revision then (empty where the sample named none).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Started {
    pub row: String,
    pub at: f64,
    pub handle: String,
    pub rev: String,
}

/// What the ledger knows of a seat's filling: the helpers that run, whether the seat is being filled (one runs, or the last
/// ended inside this same deficit), and how many in a row ended or were refused with nothing moved.
struct Filling {
    running: Vec<Started>,
    active: bool,
    fails: u64,
}

struct Knobs {
    enabled: bool,
    answer_looks: f64,
    look_s: f64,
    window_s: f64,
    stop_after: u64,
    families: Vec<String>,
    lane_left_tell_s: f64,
    passed_over_tell_s: f64,
}

impl Knobs {
    fn of(v: &Map<String, Value>) -> Result<Knobs, String> {
        let int = |key: &str, default: i64, min: i64, max: i64| match v.get(key) {
            None => Ok(default),
            Some(x) => x.as_i64().filter(|n| (min..=max).contains(n)).ok_or_else(|| format!("{key}: {x} is not an integer in {min}..={max}")),
        };
        let enabled = match v.get("bones.lanefill.enabled") {
            None => false,
            Some(x) => x.as_bool().ok_or_else(|| format!("bones.lanefill.enabled: {x} is not a bool"))?,
        };
        let families = match v.get("bones.lanefill.families") {
            None => Vec::new(),
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty()).collect(),
            Some(Value::String(s)) => s.split([',', ' ']).map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty()).collect(),
            Some(x) => return Err(format!("bones.lanefill.families: {x} is not a words list")),
        };
        /// Number of looks to wait for an answer to a lane-fill tell.
        const LANEFILL_ANSWER_LOOKS: f64 = 1.0;
        /// Seconds before a passed-over row is named to its seat.
        const PASSED_OVER_TELL_S: f64 = 600.0;
        Ok(Knobs {
            enabled,
            answer_looks: LANEFILL_ANSWER_LOOKS,
            look_s: int("bones.lanefill.look_s", 300, 60, 3600)? as f64,
            window_s: int("bones.lanefill.window_s", 1200, 300, 21600)? as f64,
            stop_after: int("bones.lanefill.stop_after_unchanged", 2, 0, 100)? as u64,
            families,
            lane_left_tell_s: int("lanefill.lane_left_tell_s", 600, 0, 604800)? as f64,
            passed_over_tell_s: PASSED_OVER_TELL_S,
        })
    }
}

pub fn line(rows: &[String], queued: usize, cap: Option<i64>) -> String {
    let budget = cap.filter(|c| *c != 0).map_or_else(String::new, |c| format!(" ({c})"));
    let them = if queued > rows.len() { format!("these {}", rows.len()) } else { "them".to_owned() };
    format!("[fleet] you are running under your lane budget{budget} and {} owned row(s) are queued. Start {them} as PARALLEL \
        subagents now, one lane each, instead of one at a time: {}.", queued.max(rows.len()), rows.join(", "))
}

/// The rows lane-fill would start for the seat of `sample` ([`Read`]) now, best first, or why none: the one answer lane-fill,
/// `fleet plan`'s picks and the hand-over of waiting rows ask.
pub fn startable_now(global: &Path, sample: &Value) -> Result<Vec<String>, String> {
    let seat = sample["seat"].as_str().unwrap_or_default();
    let said = |none: &str| Err(sample["why"].as_str().map_or_else(|| none.to_owned(), |why| format!("{none} ({why})")));
    if sample["startable_unread"] == true || sample["unread"].is_string() {
        return Err(sample["unread"].as_str().or_else(|| sample["why"].as_str()).unwrap_or("which rows can start did not read").to_owned());
    }
    if sample["under"] != true {
        return said("lane-fill reads no free lane of it");
    }
    if let Some(why) = drain_why(global, seat, secs(std::time::SystemTime::now())) {
        return Err(why);
    }
    let mut state = LaneFillState::default();
    state.apply(0.0, sample);
    let Some(row) = state.seats.get(seat) else { return said("no row it holds can start now") };
    let ledger = Ledger::under(global);
    let ready = row.startable.as_ref().unwrap_or(&row.rows);
    let standing = ledger.standing_lanes_checked(seat, Some(ready), None, None)
        .map_err(|why| format!("{STANDING_UNREAD} ({why})"))?;
    let fresh = ledger.fresh(seat, ready, row, &ledger.started(seat), &standing);
    if fresh.is_empty() {
        if ready.is_empty() {
            return said("no ready row it holds says what done is");
        }
        let mut held: Vec<String> = Vec::new();
        for id in ready {
            if let Some(who) = standing.active.get(id) {
                held.push(format!("{id} worked by {who}"));
            } else if let Some(lanes) = standing.blocking.get(id) {
                held.push(format!("{id} on lane {}", lanes.join(", ")));
            }
        }
        if !held.is_empty() {
            return said(&format!("each ready row it holds has a running helper or standing lane ({})", held.join("; ")));
        }
        return said("each ready row it holds has a helper or stands as its last one left it");
    }
    Ok(fresh)
}

/// Why `seat` takes no new row at `now`: the offer judge's own hold ([`super::offer::seat_held_out_why`]).
fn drain_why(global: &Path, seat: &str, now: f64) -> Option<String> {
    let bound_h = fleetd_seats::relaunchqueue::fresh_start_drain_h(&super::values_arc(global));
    super::offer::seat_held_out_why(&global.join("fleetd-front/seats"), seat, now, bound_h)
}

/// How many of the seat's places its own rows take: those lane-fill would start now ([`startable_now`]). One it holds back
/// takes none, nor does any while refilling is stopped (`lanefill.headless_fail_stop`). Err: which of them stand on a lane did
/// not read.
pub fn own_starts(global: &Path, sample: &Value) -> Result<usize, String> {
    if sample["headless_helpers"] == true && sample["headless_per_look"].as_u64().is_some_and(|n| n > 1) {
        let fails = Ledger::under(global).doc(sample["seat"].as_str().unwrap_or_default()).get("fails").and_then(Value::as_u64);
        if sample["headless_fail_stop"].as_u64().is_some_and(|stop| fails.unwrap_or(0) >= stop) {
            return Ok(0);
        }
    }
    match startable_now(global, sample) {
        Err(why) if why.starts_with(STANDING_UNREAD) => Err(why),
        rows => Ok(rows.map_or(0, |rows| rows.len())),
    }
}

/// The starter's answer for a reader that offers a number of starts (the capacity board): how many rows [`own_starts`] would start, and how many wait for a close or a new step of the seat ([`Ledger::waits`]).
pub fn starter_offer(global: &Path, sample: &Value) -> Result<(usize, usize), String> {
    // A sample with no queue count is one lane-fill could not take; its `why` says what did not read.
    if sample["startable_unread"] == true || sample["unread"].is_string() || sample["queued_n"].is_null() {
        return Err(sample["unread"].as_str().or_else(|| sample["why"].as_str()).unwrap_or("which rows can start did not read").to_owned());
    }
    let seat = sample["seat"].as_str().unwrap_or_default();
    let ledger = Ledger::under(global);
    if sample["headless_helpers"] != true {
        let ids: Vec<String> = sample["startable"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
        let standing = ledger.standing_lanes_checked(seat, Some(&ids), None, None)
            .map_err(|why| format!("{STANDING_UNREAD} ({why})"))?;
        return Ok((ids.iter().filter(|id| !standing.active.contains_key(*id) && !standing.blocking.contains_key(*id)).count(), 0));
    }
    own_starts(global, sample).and_then(|starts| {
        let mut state = LaneFillState::default();
        state.apply(0.0, sample);
        let Some(row) = state.seats.get(seat) else { return Ok((starts, 0)) };
        let standing = ledger.standing_lanes_checked(seat, Some(row.startable.as_ref().unwrap_or(&row.rows)), None, None)
            .map_err(|why| format!("{STANDING_UNREAD} ({why})"))?;
        let waits = ledger.waits(seat, row).into_iter()
            .filter(|(id, .., unread)| !unread && !standing.active.contains_key(id) && !standing.blocking.contains_key(id))
            .count();
        Ok((starts, waits))
    })
}

/// How [`startable_now`] says that the seat's standing lanes did not read.
const STANDING_UNREAD: &str = "standing lanes did not read";

pub struct Ledger {
    dir: PathBuf,
    /// The fleet's global directory, whose records [`fleetd_seats::walldoor::wall_state`] reads before any nudge.
    global: PathBuf,
}

impl Ledger {
    pub fn under(global: &Path) -> Ledger {
        Ledger { dir: global.join(".state").join("lanefill"), global: global.to_owned() }
    }

    /// The fleet's global directory backing this ledger.
    pub fn global(&self) -> &Path {
        &self.global
    }

    fn path(&self, seat: &str) -> PathBuf {
        self.dir.join(format!("{}.json", fleetd_infra::text::slug(seat)))
    }

    fn doc(&self, seat: &str) -> Map<String, Value> {
        fleetd_infra::fs::read_regular(&self.path(seat))
            .ok()
            .and_then(|b| fleetd_infra::json::decode(&b).ok())
            .unwrap_or_default()
    }

    fn write(&self, seat: &str, doc: &Map<String, Value>) {
        let _ = self.try_write(seat, doc);
    }

    // writes: fleet's own
    fn try_write(&self, seat: &str, doc: &Map<String, Value>) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let path = self.path(seat);
        let bytes = Value::Object(doc.clone()).to_string();
        fleetd_infra::fs::replace_atomic(&path, bytes.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn nudged_at(&self, seat: &str) -> Option<f64> {
        self.doc(seat).get("at").and_then(Value::as_f64)
    }

    pub fn unchanged(&self, seat: &str, state: &Value) -> (u64, bool) {
        let doc = self.doc(seat);
        if doc.get("state") != Some(state) {
            return (0, false);
        }
        let paged = doc.get("paged").is_some_and(|p| !p.is_null() && p != &Value::Bool(false));
        (doc.get("unchanged").and_then(Value::as_u64).unwrap_or(0), paged)
    }

    fn chat_keys(&self, seat: &str) -> Vec<String> {
        self.doc(seat).get("chat_keys").and_then(Value::as_array).map_or_else(Vec::new, |a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
    }

    fn record_nudge(&self, seat: &str, at: f64, rows: &[String], state: &Value, sent: bool, chat_key: Option<&str>) {
        let (count, _) = self.unchanged(seat, state);
        let mut keys = self.chat_keys(seat);
        if let Some(key) = chat_key.filter(|k| !keys.iter().any(|h| h == k)) {
            keys.push(key.to_owned());
            let cut = keys.len().saturating_sub(CHAT_KEYS_KEPT);
            keys.drain(..cut);
        }
        // A changed queue re-arms nudging, not the helpers. Keep their handles until a later Start drops the dead ones.
        let mut doc = self.doc(seat);
        doc.extend(json!({"at": at, "rows": rows, "state": state, "unchanged": count + u64::from(sent), "paged": null, "chat_keys": keys})
            .as_object().expect("an object").clone());
        // An unanswered telling keeps its own clock: telling again is no answer.
        if sent && doc.get("told").is_none() {
            doc.insert("told".into(), json!({"at": at, "running": state[0]}));
        }
        self.write(seat, &doc);
    }

    fn record_page(&self, seat: &str, at: f64) {
        let mut doc = self.doc(seat);
        doc.insert("paged".into(), json!(at));
        if let Some(told) = doc.get_mut("told").and_then(Value::as_object_mut) {
            told.insert("paged".into(), json!(at));
        }
        self.write(seat, &doc);
    }

    fn told(&self, seat: &str) -> Option<Told> {
        let doc = self.doc(seat);
        let told = doc.get("told")?;
        Some(Told { at: told.get("at")?.as_f64()?, running: told.get("running")?.as_i64()?, paged: told.get("paged").is_some() })
    }

    /// The seat answered, or is owed nothing now: the next telling starts a new count.
    fn answered(&self, seat: &str) {
        let mut doc = self.doc(seat);
        for key in ["told", "state", "unchanged", "paged"] {
            doc.remove(key);
        }
        self.write(seat, &doc);
    }

    /// The helpers this seat's Starts launched, oldest first. One helper is written as the bare object releases before
    /// multi-helper look support wrote, so each side of a release or a rollback reads the other's live handle.
    pub fn started(&self, seat: &str) -> Vec<Started> {
        started_from_doc(&self.doc(seat))
    }

    /// Write the helpers that run, and what `more` adds. Err: it is not on disk, so a restart could not know them.
    fn record_started(&self, seat: &str, helpers: &[Started], more: impl FnOnce(&mut Map<String, Value>)) -> Result<(), String> {
        let mut doc = self.doc(seat);
        let line = |h: &Started| json!({"row": h.row, "at": h.at, "handle": h.handle, "rev": h.rev});
        match helpers {
            [] => doc.remove("started"),
            [only] => doc.insert("started".into(), line(only)),
            many => doc.insert("started".into(), many.iter().map(line).collect()),
        };
        more(&mut doc);
        self.try_write(seat, &doc)
    }

    /// Whether `row` was already started at this revision: it is not started again until it changes.
    fn tried(&self, seat: &str, row: &str, rev: Option<&String>) -> bool {
        rev.is_some_and(|rev| self.doc(seat).get("tried").and_then(|t| t.get(row)?.get("rev")?.as_str().map(|was| unmoved(was, rev))).unwrap_or(false))
    }

    /// When lane-fill last started a helper of this seat on `row`, as far back as its ledger keeps; None: it never did.
    /// A helper that still runs, or a line with no time, reads as never past ([`f64::INFINITY`]).
    pub fn ran_on(&self, seat: &str, row: &str) -> Option<f64> {
        let doc = self.doc(seat);
        if started_from_doc(&doc).iter().any(|h| h.row == row) {
            return Some(f64::INFINITY);
        }
        doc.get("tried")?.get(row).map(|t| t.get("at").and_then(Value::as_f64).unwrap_or(f64::INFINITY))
    }

    /// When the last helper of `seat` on `row` was started, where it was a trial (`super::blockend`) that ended with nothing moved.
    pub(super) fn trial_left_nothing(&self, seat: &str, row: &str) -> Option<f64> {
        let doc = self.doc(seat);
        let tried = doc.get("tried")?.get(row)?;
        (tried.get("trial") == Some(&Value::Bool(true)) && tried.get("empty") == Some(&Value::Bool(true))).then(|| tried.get("at")?.as_f64()).flatten()
    }

    /// Whether the last helper of `seat` on `row` was a trial.
    fn tried_a_trial(&self, seat: &str, row: &str) -> bool {
        self.doc(seat).get("tried").and_then(|t| t.get(row)?.get("trial")).is_some_and(|t| *t == Value::Bool(true))
    }

    /// What the ledger keeps of the starts on `row`: `{at, empty}` of the last one, and `rest`, the revision it rests at.
    fn ran(&self, seat: &str, row: &str) -> Option<Value> {
        self.doc(seat).get("ran")?.get(row).cloned()
    }

    /// Whether `row` rests at this revision. 0 in `lanefill.rest_after_empty` turns resting off for resting rows too.
    fn rests(&self, seat: &str, row: &str, rev: Option<&String>) -> bool {
        if super::values_arc(&self.global).get(REST_KEY).and_then(Value::as_u64) == Some(0) {
            return false;
        }
        let rest = self.ran(seat, row).and_then(|r| r.get("rest")?.as_str().map(str::to_owned));
        rest.zip(rev).is_some_and(|(was, rev)| unmoved(&was, rev))
    }

    fn record_rest(&self, seat: &str, row: &str, rest: Value) -> Result<(), String> {
        let mut doc = self.doc(seat);
        keep(&mut doc, "ran", row, rest);
        self.try_write(seat, &doc)
    }

    pub fn standing_lanes_checked(
        &self,
        seat: &str,
        only_rows: Option<&[String]>,
        helpers: Option<&Helpers>,
        lane_state: Option<&LaneState>,
    ) -> Result<StandingLanes, String> {
        self.standing_lanes_with_owners(seat, only_rows, helpers, None, lane_state)
    }

    /// [`Self::standing_lanes_checked`] with an explicit [`HelperOwners`] reader (e.g. front's planner-backed census).
    pub fn standing_lanes_with_owners(
        &self,
        seat: &str,
        only_rows: Option<&[String]>,
        helpers: Option<&Helpers>,
        active_helpers: Option<&HelperOwners>,
        lane_state: Option<&LaneState>,
    ) -> Result<StandingLanes, String> {
        with_pass(|pass| {
            let now = crate::clock::now();
            let rows = pass.grants(&self.global)?;
            let filter: Option<BTreeSet<&str>> = only_rows.map(|r| r.iter().map(String::as_str).collect());
            let mut out = StandingLanes::default();
            let mut active = pass.active(&self.global, seat, now, active_helpers)?;
            if let Some(read) = helpers {
                for id in pass.helpers(seat, read)? {
                    active.entry(id).or_insert_with(|| format!("headless helper of {seat}"));
                }
            }
            // Seed `standing.living` with the combined set so `grant_landed_sha` sees both headless and in-agent helpers.
            pass.standing.living.insert(seat.to_ascii_lowercase(), Ok(active.keys().cloned().collect()));
            for (id, who) in active {
                if filter.as_ref().is_none_or(|want| want.contains(id.as_str())) {
                    out.active.insert(id, who);
                }
            }
            for (resource, val) in rows.iter() {
                if resource == crate::custody::FENCE {
                    continue;
                }
                let Some(grant) = val.as_object() else { continue };
                if !crate::custody::Grants::end(grant).is_some_and(|end| end > now) {
                    continue;
                }
                if !grant.get("holder").and_then(Value::as_str).is_some_and(|h| h.eq_ignore_ascii_case(seat)) {
                    continue;
                }
                let Some(lane) = crate::custody::worktree_lane(resource) else { continue };
                let repo = grant.get("repo").and_then(Value::as_str);
                let grant_ts = grant.get("ts").and_then(fleetd_bones::seat_passes::parse_ts_epoch);
                for id in crate::custody::grant_task_ids(lane, grant.get("task").and_then(Value::as_str)) {
                    if let Some(want) = &filter {
                        if !want.contains(id.as_str()) {
                            continue;
                        }
                    }
                    match grant_landed_status(&self.global, now, &id, lane, seat, repo, grant_room(grant), helpers, lane_state, grant_ts, &mut pass.standing) {
                        GrantStatus::Released(sha) => {
                            let landed = out.landed.entry(id).or_default();
                            let item = LandedLane { lane: lane.to_owned(), sha };
                            if !landed.contains(&item) {
                                landed.push(item);
                            }
                        }
                        GrantStatus::Settling { sha, until_s } => {
                            let lanes = out.blocking.entry(id.clone()).or_default();
                            let already_blocked = lanes.iter().any(|l| l == lane)
                                && !out.settling.get(&id).is_some_and(|s| s.iter().any(|x| x.lane == lane));
                            if !lanes.iter().any(|l| l == lane) {
                                lanes.push(lane.to_owned());
                            }
                            if !already_blocked {
                                let settling = out.settling.entry(id).or_default();
                                let item = SettlingLane { lane: lane.to_owned(), sha, until_s };
                                if !settling.iter().any(|s| s.lane == item.lane) {
                                    settling.push(item);
                                }
                            }
                        }
                        GrantStatus::Blocked => {
                            if let Some(left) = left_lane(&self.global, now, &id, lane, seat, grant, helpers, lane_state, &mut pass.standing) {
                                out.left.insert(id, left);
                                continue;
                            }
                            let lanes = out.blocking.entry(id.clone()).or_default();
                            if !lanes.iter().any(|l| l == lane) {
                                lanes.push(lane.to_owned());
                            }
                            if let Some(settling) = out.settling.get_mut(&id) {
                                settling.retain(|s| s.lane != lane);
                            }
                        }
                    }
                }
            }
            let living = pass.standing.living(&self.global, seat, now, helpers)?.clone();
            for id in living {
                if let Some(want) = &filter {
                    if !want.contains(id.as_str()) {
                        continue;
                    }
                }
                out.landed.remove(&id);
                out.settling.remove(&id);
                out.left.remove(&id);
                let lanes = out.blocking.entry(id).or_default();
                if lanes.is_empty() {
                    lanes.push("living helper".to_owned());
                }
            }
            for lanes in out.blocking.values_mut() {
                lanes.sort();
            }
            for settling in out.settling.values_mut() {
                settling.sort_by(|a, b| a.lane.cmp(&b.lane).then_with(|| a.until_s.cmp(&b.until_s)).then_with(|| a.sha.cmp(&b.sha)));
            }
            for landed in out.landed.values_mut() {
                landed.sort_by(|a, b| a.lane.cmp(&b.lane).then_with(|| a.sha.cmp(&b.sha)));
            }
            Ok(out)
        })
    }

    fn standing_lane_repos(&self, seat: &str, now: f64) -> Result<BTreeMap<String, Vec<(String, String)>>, String> {
        let rows = with_pass(|pass| pass.grants(&self.global))?;
        let mut by_task: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for (resource, val) in rows.iter() {
            if resource == crate::custody::FENCE {
                continue;
            }
            let Some(grant) = val.as_object() else { continue };
            if !crate::custody::Grants::end(grant).is_some_and(|end| end > now) {
                continue;
            }
            if !grant.get("holder").and_then(Value::as_str).is_some_and(|h| h.eq_ignore_ascii_case(seat)) {
                continue;
            }
            let (Some(lane), Some(repo)) = (
                crate::custody::worktree_lane(resource),
                grant.get("repo").and_then(Value::as_str).filter(|r| !r.is_empty()),
            ) else {
                continue;
            };
            for id in crate::custody::grant_task_ids(lane, grant.get("task").and_then(Value::as_str)) {
                let lanes = by_task.entry(id).or_default();
                if !lanes.iter().any(|(l, _)| l == lane) {
                    lanes.push((lane.to_owned(), repo.to_owned()));
                }
            }
        }
        for lanes in by_task.values_mut() {
            lanes.sort();
        }
        Ok(by_task)
    }

    /// Forget the lane-left ledger's lanes `keep` does not name: a released lane, or one whose row left the queue,
    /// starts its next left episode on its own clock. Err: the write did not land.
    fn lane_left_prune(&self, seat: &str, keep: &BTreeSet<String>) -> Result<(), String> {
        let mut doc = self.doc(seat);
        let Some(left) = doc.get("lane_left").and_then(Value::as_object).cloned() else { return Ok(()) };
        if left.keys().all(|lane| keep.contains(lane)) {
            return Ok(());
        }
        let kept: Map<String, Value> = left.into_iter().filter(|(lane, _)| keep.contains(lane)).collect();
        doc.insert("lane_left".into(), Value::Object(kept));
        self.try_write(seat, &doc)
    }

    /// Whether `lane`'s left state is due its tell of `tip` at `now`: the lane's first sight is kept (written when
    /// new, the oldest dropped past [`LANE_LEFT_KEPT`]), a tip already told is never due again, and `tell_s` seconds
    /// must have passed since the first sight. Err: the ledger did not write.
    fn lane_left_due(&self, seat: &str, lane: &str, tip: &str, now: f64, tell_s: f64) -> Result<bool, String> {
        let mut doc = self.doc(seat);
        let mut left = doc.get("lane_left").and_then(Value::as_object).cloned().unwrap_or_default();
        let fresh = !left.contains_key(lane);
        let entry = left.entry(lane.to_owned()).or_insert_with(|| json!({"first": now, "told": {}}));
        if entry.get("first").and_then(Value::as_f64).is_none() {
            if let Some(e) = entry.as_object_mut() {
                e.insert("first".into(), json!(now));
            }
        }
        let first = entry.get("first").and_then(Value::as_f64).unwrap_or(now);
        let told = entry.get("told").and_then(Value::as_object).is_some_and(|t| t.contains_key(tip));
        if !fresh {
            return Ok(!told && now - first >= tell_s);
        }
        while left.len() > LANE_LEFT_KEPT {
            let at = |v: &Value| v.get("first").and_then(Value::as_f64).unwrap_or(0.0);
            let Some(oldest) = left.iter().min_by(|a, b| at(a.1).total_cmp(&at(b.1))).map(|(lane, _)| lane.clone()) else { break };
            left.remove(&oldest);
        }
        doc.insert("lane_left".into(), Value::Object(left));
        self.try_write(seat, &doc)?;
        Ok(!told && now - first >= tell_s)
    }

    /// The tell for `lane`'s `tip` landed or the door already held it: that tip is never due again (the oldest told
    /// tips dropped past [`LANE_LEFT_TIPS`]). Err: the ledger did not write.
    fn lane_left_mark(&self, seat: &str, lane: &str, tip: &str, now: f64) -> Result<(), String> {
        let mut doc = self.doc(seat);
        let mut left = doc.get("lane_left").and_then(Value::as_object).cloned().unwrap_or_default();
        let entry = left.entry(lane.to_owned()).or_insert_with(|| json!({"first": now, "told": {}}));
        let mut told = entry.get("told").and_then(Value::as_object).cloned().unwrap_or_default();
        told.insert(tip.to_owned(), json!(now));
        while told.len() > LANE_LEFT_TIPS {
            let at = |v: &Value| v.as_f64().unwrap_or(0.0);
            let Some(oldest) = told.iter().min_by(|a, b| at(a.1).total_cmp(&at(b.1))).map(|(tip, _)| tip.clone()) else { break };
            told.remove(&oldest);
        }
        if let Some(e) = entry.as_object_mut() {
            e.insert("told".into(), Value::Object(told));
        }
        doc.insert("lane_left".into(), Value::Object(left));
        self.try_write(seat, &doc)
    }

    /// Whether `row` is due its passed-over tell at `now`: named once, then again only when it still stands after
    /// [`PASSED_OVER_RETOLD_S`]. The first sight is kept so a row that never got told is still due; a row told inside
    /// the day is not due again however often looked at. Err: the ledger did not write.
    fn passed_over_due(&self, seat: &str, row: &str, now: f64) -> Result<bool, String> {
        let mut doc = self.doc(seat);
        let mut over = doc.get("passed_over").and_then(Value::as_object).cloned().unwrap_or_default();
        let fresh = !over.contains_key(row);
        let entry = over.entry(row.to_owned()).or_insert_with(|| json!({"first": now}));
        if entry.get("first").and_then(Value::as_f64).is_none() {
            if let Some(e) = entry.as_object_mut() {
                e.insert("first".into(), json!(now));
            }
        }
        let told = entry.get("told").and_then(Value::as_f64).unwrap_or(0.0);
        let due = told == 0.0 || now - told >= PASSED_OVER_RETOLD_S;
        if fresh {
            doc.insert("passed_over".into(), Value::Object(over));
            self.try_write(seat, &doc)?;
        }
        Ok(due)
    }

    /// Whether `row` is due its tell to a seat on another computer at `now`: named once, then again only when its
    /// revision moved or after `tell_s`. Err: the ledger did not write.
    fn far_due(&self, seat: &str, row: &str, rev: Option<&str>, now: f64, tell_s: f64) -> Result<bool, String> {
        let mut doc = self.doc(seat);
        let mut told = doc.get("far_told").and_then(Value::as_object).cloned().unwrap_or_default();
        let entry = told.entry(row.to_owned()).or_insert_with(|| json!({"at": 0.0}));
        let at = entry.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        let moved = rev.is_some_and(|rev| entry.get("rev").and_then(Value::as_str).is_none_or(|was| was != rev));
        let due = at == 0.0 || moved || now - at >= tell_s;
        if due {
            doc.insert("far_told".into(), Value::Object(told));
            self.try_write(seat, &doc)?;
        }
        Ok(due)
    }

    /// The tell of `row` to a seat on another computer landed: when, and at which revision. Err: the ledger did not write.
    fn far_mark(&self, seat: &str, row: &str, rev: Option<&str>, now: f64) -> Result<(), String> {
        let mut doc = self.doc(seat);
        let mut told = doc.get("far_told").and_then(Value::as_object).cloned().unwrap_or_default();
        let entry = told.entry(row.to_owned()).or_insert_with(|| json!({}));
        if let Some(e) = entry.as_object_mut() {
            e.insert("at".into(), json!(now));
            if let Some(rev) = rev {
                e.insert("rev".into(), json!(rev));
            }
        }
        doc.insert("far_told".into(), Value::Object(told));
        self.try_write(seat, &doc)
    }

    /// When `row` was last told to a seat on another computer, or None when it never was.
    fn far_told(&self, seat: &str, row: &str) -> Option<f64> {
        self.doc(seat)
            .get("far_told")?
            .get(row)?
            .get("at")?
            .as_f64()
            .filter(|at| *at > 0.0)
    }

    /// The passed-over tell for `row` landed or the door already held it: it is not due again until a day passes.
    /// Err: the ledger did not write.
    fn passed_over_mark(&self, seat: &str, row: &str, now: f64) -> Result<(), String> {
        let mut doc = self.doc(seat);
        let mut over = doc.get("passed_over").and_then(Value::as_object).cloned().unwrap_or_default();
        let entry = over.entry(row.to_owned()).or_insert_with(|| json!({"first": now}));
        if let Some(e) = entry.as_object_mut() {
            e.insert("told".into(), json!(now));
        }
        doc.insert("passed_over".into(), Value::Object(over));
        self.try_write(seat, &doc)
    }

    /// Those of `rows` a helper may start on: no helper runs on them (ledger, headless, in-agent brief, or in-flight),
    /// no live lane of `seat` stands for them, they moved since their last one and do not rest.
    fn fresh(&self, seat: &str, rows: &[String], row: &LaneFillRow, running: &[Started], standing: &StandingLanes) -> Vec<String> {
        rows.iter()
            .filter(|id| {
                !running.iter().any(|h| h.row == **id)
                    && !standing.active.contains_key(*id)
                    && !standing.blocking.contains_key(*id)
                    && !self.tried(seat, id, row.revs.get(*id))
                    && !self.rests(seat, id, row.revs.get(*id))
            })
            .cloned()
            .collect()
    }

    fn could_start(&self, seat: &str, row: &LaneFillRow, standing: &StandingLanes) -> usize {
        let running = self.started(seat);
        let fresh = |rows: &[String]| self.fresh(seat, rows, row, &running, standing).len();
        // A seat whose sample names no startable rows: only the named ones can be judged.
        row.startable.as_deref().map_or_else(|| row.queued_n.saturating_sub(row.rows.len() - fresh(&row.rows)), fresh)
    }

    /// The seat's rows that stand as their last helper left them, each (row, that helper's start, why it waits, whether that
    /// is a reading still owed). A row whose helper runs is not one.
    fn waits(&self, seat: &str, row: &LaneFillRow) -> Vec<(String, f64, String, bool)> {
        let doc = self.doc(seat);
        let running = self.started(seat);
        let resting = doc.get("ran").and_then(Value::as_object).into_iter().flatten().filter_map(|(id, ran)| {
            let why = if ran.get("looked") == Some(&Value::Bool(true)) {
                "on main, and a helper that looked named nothing missing: its lead closes it or says what is".to_owned()
            } else {
                format!("{} helpers in a row brought nothing to main", ran.get("empty")?)
            };
            self.rests(seat, id, row.revs.get(id)).then(|| (id.clone(), 0.0, why, false))
        });
        doc.get("tried").and_then(Value::as_object).into_iter().flatten().filter_map(|(id, tried)| {
            let (was, now) = (tried.get("rev")?.as_str()?, row.revs.get(id)?);
            if !unmoved(was, now) || running.iter().any(|h| h.row == *id) || self.rests(seat, id, Some(now)) {
                return None;
            }
            let unread = tried.get("unread").and_then(Value::as_str);
            let why = unread.map_or_else(
                || if was == now || !was.contains('/') { "last helper left nothing".to_owned() } else { "last helper only commented".to_owned() },
                |why| format!("whether its last helper left work did not read ({why})"));
            Some((id.clone(), tried.get("at").and_then(Value::as_f64).unwrap_or(0.0), why, unread.is_some()))
        }).chain(resting).collect()
    }

    /// When refilling stopped for the seat's empty helpers and when it went on, the last [`STOPS_KEPT`] times: `held` alone is
    /// gone with the next launch, so nobody could count the hours a stop cost.
    fn record_stop(&self, seat: &str, at: f64, stopped: bool) {
        let doc = self.doc(seat);
        let mut stops = doc.get("stops").and_then(Value::as_array).cloned().unwrap_or_default();
        match (stops.last_mut().filter(|s| s["until"].is_null()), stopped) {
            (None, true) => stops.push(json!({"at": at, "until": null})),
            (Some(open), false) => open["until"] = json!(at),
            _ => return,
        }
        stops.drain(..stops.len().saturating_sub(STOPS_KEPT));
        let mut doc = Map::clone(&doc);
        doc.insert("stops".into(), Value::Array(stops));
        self.write(seat, &doc);
    }

    /// Why nothing starts for the seat, kept until something does.
    fn record_held(&self, seat: &str, at: f64, why: &str) {
        let mut doc = self.doc(seat);
        if doc.get("held").and_then(|h| h.get("why")).and_then(Value::as_str) != Some(why) {
            doc.insert("held".into(), json!({"at": at, "why": why}));
            self.write(seat, &doc);
        }
    }

    /// The active 10-minute `[fleet hand]` hold written by `rules/lead_hand.ts` for `seat`'s current session, if any.
    fn read_hand_hold(&self, seat: &str, now: f64) -> Option<HandHold> {
        let vals = super::values_arc(&self.global);
        let mut sids: Vec<String> = Vec::new();
        let memo_path = crate::lane_census::slots_memo_path(&self.global, &vals, seat);
        if let Ok(bytes) = fleetd_infra::filecache::read_bounded(&memo_path, 65536) {
            if let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) {
                if let Some(sid) = doc.pointer("/subagents/session_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                    sids.push(sid.to_owned());
                }
            }
        }
        let records_dir = self.global.join("fleetd-front/seats");
        if let Ok(Some(rec)) = fleetd_seats::record::record_read_in_dir(&records_dir, seat) {
            if let Some(sid) = rec.get("session").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                if !sids.iter().any(|s| s == sid) {
                    sids.push(sid.to_owned());
                }
            }
        }
        let dir = self.global.join(".state/hooks/session-state/lead-hand");
        let mut best: Option<HandHold> = None;
        for sid in sids {
            let safe: String = sid
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
                .collect();
            let path = dir.join(format!("{safe}.json"));
            let Ok(bytes) = fleetd_infra::filecache::read_bounded(&path, 65536) else { continue };
            let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else { continue };
            let Some(state) = doc.get("state").and_then(Value::as_object) else { continue };
            if !state.get("seat").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case(seat)) {
                continue;
            }
            let Some(hold) = state.get("hold").and_then(Value::as_object) else { continue };
            let Some(at) = hold.get("at").and_then(Value::as_f64).filter(|n| n.is_finite()) else { continue };
            let raw_until = hold.get("until").and_then(Value::as_f64).filter(|n| n.is_finite()).unwrap_or(at + HAND_HOLD_S);
            let until = raw_until.min(at + HAND_HOLD_S);
            if at > now + 60.0 || now >= until {
                continue;
            }
            let list = |k: &str| -> Vec<String> {
                hold.get(k)
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            };
            let (asks, rows) = (list("asks"), list("rows"));
            if asks.is_empty() && rows.is_empty() {
                continue;
            }
            if best.as_ref().is_none_or(|prev| at > prev.at) {
                best = Some(HandHold { at, until, asks, rows });
            }
        }
        best
    }

    /// If an `[ACT]` or P0/P1 order addressed to `seat` and named in its `[fleet hand]` hint still waits inside its
    /// 10-minute window, returns the instant `until` that one free place is kept for the seat's own hand.
    fn hand_hold(
        &self,
        seat: &str,
        row: Option<&LaneFillRow>,
        running: &[Started],
        standing: Option<&StandingLanes>,
        now: f64,
    ) -> Option<f64> {
        let hold = self.read_hand_hold(seat, now)?;
        if !hold.asks.is_empty() {
            let open = with_pass(|pass| pass.fresh_acts(&self.global, seat, now));
            if hold.asks.iter().any(|id| open.contains(id)) {
                return Some(hold.until);
            }
        }
        if !hold.rows.is_empty() {
            if let Some(r) = row {
                let in_queue = |id: &str| {
                    r.rows.iter().any(|x| x == id)
                        || r.startable.as_ref().is_some_and(|s| s.iter().any(|x| x == id))
                };
                let worked = |id: &str| {
                    running.iter().any(|h| h.row == id)
                        || standing.is_some_and(|s| s.active.contains_key(id) || s.blocking.contains_key(id))
                };
                if hold.rows.iter().any(|id| in_queue(id) && !worked(id)) {
                    return Some(hold.until);
                }
            }
        }
        None
    }
}

/// Put `row`'s entry into the map `key` of the ledger, the oldest by `at` dropped past [`TRIED_KEPT`].
fn keep(doc: &mut Map<String, Value>, key: &str, row: &str, entry: Value) {
    let mut kept = doc.get(key).and_then(Value::as_object).cloned().unwrap_or_default();
    kept.insert(row.to_owned(), entry);
    while kept.len() > TRIED_KEPT {
        let at = |v: &Value| v.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        let Some(oldest) = kept.iter().min_by(|a, b| at(a.1).total_cmp(&at(b.1))).map(|(row, _)| row.clone()) else { break };
        kept.remove(&oldest);
    }
    doc.insert(key.to_owned(), Value::Object(kept));
}

/// A launch that took: the cadence moves with it, the seat is being filled, and its row waits for a change. `empty`: the
/// starts on the row in a row before this one that brought nothing. `trial`: time alone ended the row's block (`super::blockend`).
/// `look`: what the row asked ([`asked_of`]) when its helper was told that it is on main.
fn launched(doc: &mut Map<String, Value>, helper: &Started, many: bool, empty: u64, trial: bool, look: Option<&str>) {
    doc.insert("at".into(), json!(helper.at));
    let said = |mut entry: Value| {
        if trial {
            entry["trial"] = json!(true);
        }
        entry
    };
    let mut ran = said(json!({"at": helper.at, "empty": empty}));
    if let Some(look) = look {
        ran["look"] = json!(look);
    }
    keep(doc, "ran", &helper.row, ran);
    doc.remove("held");
    doc.remove("told");
    if !many {
        return;
    }
    doc.insert("filled_at".into(), json!(helper.at));
    keep(doc, "tried", &helper.row, said(json!({"rev": helper.rev, "at": helper.at})));
}

fn seat_state(running: Option<i64>, queued_set: Option<&str>, rows: &[String]) -> Value {
    lanefill_seat_state(running, queued_set, rows)
}

/// A project that owes a seat a reading: the first-rank changes nobody of another family has read that this seat's family
/// may read, and how long a reader has one to itself.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Owed {
    pub project: String,
    pub changes: Vec<String>,
    pub hold_s: f64,
    /// Where the seat's family stands in `lanefill.unread_readers`: the lowest is asked first.
    pub place: usize,
}

/// What a seat is owed to read, by its own checkout's projects. Err: why its family or the count gives it nothing.
pub type ReadingOwed = Arc<dyn Fn(&str) -> Result<Vec<Owed>, String> + Send + Sync>;

pub struct Nudge {
    pub ledger: Ledger,
    pub waker: Option<Waker>,
    pub tell: Tell,
    pub lead: Lead,
    /// Launches one headless helper for a row on `LaneFillDecision::Start`; None: Start is a named failure.
    pub launch: Option<Launch>,
    /// Whether a launched helper's handle is still alive (never a second helper for a row while one runs).
    pub alive: Option<Alive>,
    /// Asked before a Start where `headless_per_look` is over 1: Err is a reading that did not read (a hold, one
    /// helper owed), None there is no reader bound at all (a wiring fault, said as a failure).
    pub hold: Option<Hold>,
    /// Asked of a helper that ended with its row unmoved; None reads as unread.
    pub worked: Option<Worked>,
    /// Asked before a row is started again; None: no row rests.
    pub brought: Option<Brought>,
    pub helpers: Option<Helpers>,
    pub active_helpers: Option<HelperOwners>,
    pub lane_state: Option<LaneState>,
    pub passed_over: Option<PassedOver>,
}

/// What one look did about reading: each seat's line, what failed, and whether a helper was started.
#[derive(Debug, Default)]
pub struct Reading {
    pub said: BTreeMap<String, String>,
    pub failed: Vec<String>,
    pub started: bool,
}

/// Whether `told` is owed its follow-up: no look since found a helper more, and the lead was not paged for it.
fn unanswered(row: &LaneFillRow, told: Option<&Told>) -> bool {
    told.is_some_and(|t| row.answer_s > 0.0 && !t.paged && row.alive.is_some_and(|n| n <= t.running) && row.at - t.at >= row.answer_s)
}

impl Nudge {
    /// Close the tellings the last looks answered: more helpers run than when the seat was told, or nothing is owed it.
    fn settle(&self, state: &LaneFillState, now: f64) {
        for (seat, running) in &state.running {
            if self.ledger.told(seat).is_some_and(|t| *running > t.running || !state.seats.contains_key(seat) || self.draining_fresh_start(seat, now)) {
                self.ledger.answered(seat);
            }
        }
    }

    fn hand_hold_for_row(&self, seat: &str, row: &LaneFillRow, running: &[Started], now: f64) -> Option<f64> {
        let hold = self.ledger.read_hand_hold(seat, now)?;
        if !hold.asks.is_empty() {
            let open = with_pass(|pass| pass.fresh_acts(&self.ledger.global, seat, now));
            if hold.asks.iter().any(|id| open.contains(id)) {
                return Some(hold.until);
            }
        }
        if !hold.rows.is_empty() {
            let standing = self
                .ledger
                .standing_lanes_with_owners(seat, Some(&hold.rows), self.helpers.as_ref(), self.active_helpers.as_ref(), self.lane_state.as_ref())
                .ok();
            let in_queue = |id: &str| {
                row.rows.iter().any(|x| x == id)
                    || row.startable.as_ref().is_some_and(|s| s.iter().any(|x| x == id))
            };
            let worked = |id: &str| {
                running.iter().any(|h| h.row == id)
                    || standing.as_ref().is_some_and(|s| s.active.contains_key(id) || s.blocking.contains_key(id))
            };
            if hold.rows.iter().any(|id| in_queue(id) && !worked(id)) {
                return Some(hold.until);
            }
        }
        None
    }

    pub fn due(&self, state: &LaneFillState, now: f64, window: f64) -> (Vec<String>, Option<f64>) {
        self.settle(state, now);
        let (mut keys, mut wake) = (Vec::new(), None::<f64>);
        for (seat, row) in &state.seats {
            let start = self.ledger.nudged_at(seat).unwrap_or(row.since);
            let draining = self.draining_fresh_start(seat, now);
            let mut hold_tag = "";
            if !draining && row.headless_helpers {
                let fill = self.filling(seat, row, now, window);
                if let Some(until) = self.hand_hold_for_row(seat, row, &fill.running, now) {
                    wake = Some(wake.map_or(until, |w| w.min(until)));
                    if let (Some(cap), Some(lanes)) = (row.cap, row.running) {
                        let raw_free = row.free.unwrap_or(cap - lanes) - since_sample(row, &fill.running);
                        if raw_free <= 1 {
                            hold_tag = "@hand";
                        }
                    }
                }
            }
            if !draining && (unanswered(row, self.ledger.told(seat).as_ref()) || self.owed_since(seat, row)) {
                keys.push(format!("{seat}@look@{}{hold_tag}", (row.at * 1e6).round() as i64));
            }
            let epoch = ((now - start) / window).floor() as i64;
            let at = if epoch >= 1 {
                if !draining {
                    keys.push(format!("{seat}@{}@{epoch}{hold_tag}", (start * 1e6).round() as i64));
                }
                start + (epoch + 1) as f64 * window
            } else {
                start + window
            };
            wake = Some(wake.map_or(at, |w| w.min(at)));
        }
        (keys, wake)
    }

    /// Whether `seat` is paused for a queued fresh start (memory or node bound) inside `seats.fresh_start_drain_h`.
    fn draining_fresh_start(&self, seat: &str, now: f64) -> bool {
        drain_why(&self.ledger.global, seat, now).is_some()
    }

    /// Whether a helper ended, or a row was freed, after the seat was last told ([`LaneFillRow::owed_at`]).
    fn owed_since(&self, seat: &str, row: &LaneFillRow) -> bool {
        row.owed_at.is_some_and(|owed| self.ledger.nudged_at(seat).is_none_or(|at| at < owed))
    }

    /// Page the seat's lead once for the telling at `anchor`; Some is why the lead was not told.
    fn page_lead(&self, seat: &str, text: &str, anchor: f64, now: f64) -> Option<String> {
        let key = format!("lanefill-stopped/{seat}/{}", (anchor * 1e6).round() as i64);
        let why = match (self.lead)(seat) {
            Err(e) => Some(format!("its lead did not read ({e})")),
            Ok(None) => Some("no lead is bound for it".to_owned()),
            Ok(Some(lead)) => (self.tell)(&lead, &super::page(&lead, &format!("lanefill:{seat}"), text, &key), &key).err().filter(|e| !reused(e)),
        };
        if why.is_none() {
            self.ledger.record_page(seat, now);
        }
        why
    }

    /// Whether `h` still runs: a live handle, or a launch a crash cut short less than a window ago (its helper may be up with
    /// its handle unwritten).
    fn runs(&self, h: &Started, now: f64, window: f64) -> bool {
        if h.handle.is_empty() { now - h.at < window } else { self.alive.as_ref().is_some_and(|a| a(&h.handle)) }
    }

    fn filling(&self, seat: &str, row: &LaneFillRow, now: f64, window: f64) -> Filling {
        let mut running = self.ledger.started(seat);
        // One that ended is still the refill's to replace.
        let filled = !running.is_empty();
        running.retain(|h| self.runs(h, now, window));
        let doc = self.ledger.doc(seat);
        let active = filled || doc.get("filled_at").and_then(Value::as_f64).is_some_and(|at| at >= row.since);
        Filling { running, active, fails: doc.get("fails").and_then(Value::as_u64).unwrap_or(0) }
    }

    /// A seat that allows headless helpers and keeps a place free reads what landed unread: one helper a project, on the path rows take, and never a second while it lives.
    pub fn reading(&self, owed: &ReadingOwed, samples: &BTreeMap<String, Value>, state: &LaneFillState, now: f64, window: f64) -> Reading {
        let mut out = Reading::default();
        let mut seats: Vec<_> = samples.iter()
            .filter(|(_, sample)| sample["headless_helpers"] == true && sample.get("far").is_none())
            .map(|(seat, sample)| (seat, sample, owed(seat)))
            .collect();
        seats.sort_by_key(|(.., due)| due.iter().flatten().map(|o| o.place).min());
        for (seat, sample, due) in seats {
            let line = match self.read_one(due, seat, sample, state.seats.get(seat), now, window, &mut out) {
                Ok(line) => line,
                Err(why) => format!("not started: {why}"),
            };
            out.said.insert(seat.clone(), format!("reading: {line}"));
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn read_one(&self, due: Result<Vec<Owed>, String>, seat: &str, sample: &Value, row: Option<&LaneFillRow>, now: f64, window: f64, out: &mut Reading) -> Result<String, String> {
        let due: Vec<Owed> = due?.into_iter().filter(|o| !o.changes.is_empty()).collect();
        if due.is_empty() {
            return Ok(format!("no first-rank change is owed to {seat}"));
        }
        if !self.open(seat, now)? {
            return Ok(format!("not started: {seat} is walled, a test seat or waiting for its restart"));
        }
        let int = |key: &str| sample[key].as_i64();
        let mut running = self.ledger.started(seat);
        running.retain(|h| self.runs(h, now, window));
        let (Some(cap), Some(lanes)) = (int("cap"), int("running")) else { return Err("its budget or its lane count did not read".into()) };
        let raw_free = int("free").unwrap_or(cap - lanes) - (running.len() as i64 - int("helpers").unwrap_or(0)).max(0);
        if raw_free <= 0 {
            return Ok(format!("not started: no place of {seat} is free"));
        }
        let standing = if let Some(row) = row {
            if sample["startable_unread"] == true {
                return Err("which of its own rows can start did not read".into());
            }
            let ready = row.startable.as_ref().unwrap_or(&row.rows);
            Some(self.ledger.standing_lanes_with_owners(seat, Some(ready), self.helpers.as_ref(), self.active_helpers.as_ref(), self.lane_state.as_ref())?)
        } else {
            None
        };
        // A `[fleet hand]` hold keeps one place for the seat's own hand: with one place free the reader waits.
        if let Some(until) = self.ledger.hand_hold(seat, row, &running, standing.as_ref(), now) {
            if raw_free <= 1 {
                return Ok(format!("not started: {}", hand_hold_phrase(until)));
            }
        }
        match self.hold.as_ref().map(|hold| hold(seat, now)) {
            Some(Ok(None)) => {}
            Some(Ok(Some(why))) | Some(Err(why)) => return Ok(format!("not started: {why}")),
            None => return Err("no hold reader is bound here".into()),
        }
        let launch = self.launch.as_ref().ok_or("no helper launcher is bound here")?;
        let (mut waits, mut refused) = (Vec::new(), 0);
        for o in due {
            let (project, n) = (&o.project, o.changes.len());
            let kept = format!("unread-{project}");
            let last = self.ledger.started(&kept).into_iter().next();
            let by = self.ledger.doc(&kept).get("by").and_then(Value::as_str).unwrap_or("?").to_owned();
            let mut ids = o.changes.clone();
            ids.sort();
            let set = fleetd_infra::crypto::sha256_hex(ids.join("\n").as_bytes());
            if let Some(last) = last {
                if self.runs(&last, now, window) {
                    waits.push(format!("{n} first-rank changes of {project}: the reading helper of {by} runs"));
                    continue;
                }
                if last.rev == set && now - last.at < o.hold_s {
                    waits.push(format!("{n} first-rank changes of {project}: the helper of {by} read none, the next is due after its hold"));
                    continue;
                }
            }
            let mut helper = Started { row: format!("{}{project}", fleetd_seats::duty::READING_ROW), at: now, handle: String::new(), rev: set };
            // On disk before the launch, as for a row.
            let put = |helper: &[Started]| self.ledger.record_started(&kept, helper, |doc| drop(doc.insert("by".into(), json!(seat))));
            put(std::slice::from_ref(&helper))?;
            match launch(seat, &helper.row, None) {
                Ok(handle) => {
                    helper.handle = handle;
                    put(std::slice::from_ref(&helper))?;
                    invalidate_pass_seat(seat);
                    out.started = true;
                    return Ok(format!("{n} first-rank changes of {project} for {seat}"));
                }
                // Another start took the place: it stays due.
                Err(e) if e == NO_LANE => {
                    put(&[])?;
                    return Ok(format!("not started: {e}"));
                }
                // A rule's no is a decision: said on the seat's line, no failure of the look.
                Err(e) if e.ends_with(SEAT_HELD_NOT_STARTING) || is_row_skip_refusal(&e) => waits.push(format!("{project}: not started: {e}")),
                // The record stays, so a door that keeps refusing is asked once a window and not every look. One project's
                // refusal never stops the next; two are the door's answer and end the look, as for rows.
                Err(e) => {
                    out.failed.push(format!("{seat} (reading {project}: {e})"));
                    refused += 1;
                    if refused == 2 {
                        return Err(e);
                    }
                    waits.push(format!("{project}: not started: {e}"));
                }
            }
        }
        Ok(waits.join("; "))
    }

    pub fn refill(&self, state: &LaneFillState, now: f64, window: f64, look: f64) -> Result<(), String> {
        let mut failed = Vec::new();
        for (seat, row) in state.seats.iter().filter(|(_, row)| row.headless_helpers && row.far.is_none() && row.headless_per_look > 1) {
            // Rows that did not read judge no helper and offer none.
            let Some(startable) = &row.startable else { continue };
            match self.open_start(seat, now) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(why) => {
                    failed.push(why);
                    continue;
                }
            }
            let held = self.ledger.started(seat);
            let mut fill = self.filling(seat, row, now, window);
            let ended = fill.running.len() < held.len();
            let owed = self.ledger.waits(seat, row).into_iter().filter(|(.., unread)| *unread).map(|(id, at, ..)| (id, at));
            let mut stuck: Vec<(String, f64)> = owed.collect();
            for h in held.iter().filter(|h| !fill.running.contains(h)) {
                if row.revs.get(&h.row).is_some_and(|rev| unmoved(&h.rev, rev) || now - h.at < 2.0 * look) {
                    stuck.push((h.row.clone(), h.at));
                } else {
                    fill.fails = 0;
                }
            }
            if ended || !stuck.is_empty() {
                let left: Vec<(String, Result<bool, String>)> = stuck.into_iter().map(|(id, at)| {
                    let worked = self.worked.as_ref().map_or_else(|| Err("no reader of it is bound here".to_owned()), |worked| worked(seat, &id, at));
                    match worked {
                        Ok(true) => fill.fails = 0,
                        Ok(false) if self.ledger.tried_a_trial(seat, &id) => {}
                        Ok(false) => fill.fails += 1,
                        Err(_) => {}
                    }
                    (id, worked)
                }).collect();
                fill.active = true;
                if let Err(e) = self.ledger.record_started(seat, &fill.running, |doc| {
                    doc.insert("filled_at".into(), json!(now));
                    doc.insert("fails".into(), json!(fill.fails));
                    let Some(tried) = doc.get_mut("tried").and_then(Value::as_object_mut) else { return };
                    for (id, worked) in left {
                        if worked == Ok(true) {
                            tried.remove(&id);
                        } else if let Some(row) = tried.get_mut(&id).and_then(Value::as_object_mut) {
                            row.remove("unread");
                            row.insert("empty".into(), json!(worked == Ok(false)));
                            row.extend(worked.err().map(|why| ("unread".to_owned(), json!(why))));
                        }
                    }
                }) {
                    failed.push(format!("{seat} (lanefill refill: its ledger line did not write: {e})"));
                    continue;
                }
            }
            self.ledger.record_stop(seat, now, fill.fails >= row.headless_fail_stop);
            if !fill.active {
                continue;
            }
            if fill.fails >= row.headless_fail_stop {
                let why = format!("{} helpers in a row ended or were refused with nothing moved: refilling stops until one gets somewhere", fill.fails);
                self.ledger.record_held(seat, now, &why);
                continue;
            }
            let standing = match self.ledger.standing_lanes_with_owners(seat, Some(startable), self.helpers.as_ref(), self.active_helpers.as_ref(), self.lane_state.as_ref()) {
                Ok(s) => s,
                Err(why) => {
                    failed.push(format!("{seat} (lanefill refill: standing lanes did not read: {why})"));
                    continue;
                }
            };
            if !self.ledger.fresh(seat, startable, row, &fill.running, &standing).is_empty() {
                let before_started = fill.running.len();
                failed.extend(self.start(seat, None, row, fill, &standing, now, &mut None));
                if self.ledger.started(seat).len() > before_started {
                    invalidate_pass_seat(seat);
                }
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("lane-fill refill: {}", failed.join("; "))) }
    }

    pub fn lane_left(&self, state: &LaneFillState, now: f64, tell_s: f64) -> Result<(), String> {
        if tell_s <= 0.0 {
            return Ok(());
        }
        let (Some(helpers), Some(lane_state)) = (&self.helpers, &self.lane_state) else { return Ok(()) };
        let mut failed = Vec::new();
        for (seat, row) in &state.seats {
            if !row.headless_helpers {
                continue;
            }
            if self.draining_fresh_start(seat, now) {
                continue;
            }
            // The rows this seat could be holding behind a lane: its queue and what may start.
            let known: BTreeSet<&str> = row.rows.iter().chain(row.startable.iter().flatten()).map(String::as_str).collect();
            let standing = match self.ledger.standing_lane_repos(seat, now) {
                Ok(s) => s,
                Err(why) => {
                    failed.push(format!("{seat} (standing lanes did not read: {why})"));
                    continue;
                }
            };
            let living = match with_pass(|pass| pass.helpers(seat, helpers)) {
                Ok(l) => l,
                Err(why) => {
                    failed.push(format!("{seat} (its living helpers did not read: {why})"));
                    continue;
                }
            };
            // A lane is a candidate while its row has no living helper; every lane still standing for a known row
            // keeps its ledger entry, so a told tip is never told twice however the helper comes and goes.
            let mut candidates = Vec::new();
            let mut keep = BTreeSet::new();
            let mut seen = BTreeSet::new();
            for (id, lanes) in &standing {
                if !known.contains(id.as_str()) {
                    continue;
                }
                for (lane, repo) in lanes {
                    keep.insert(lane.clone());
                    if !living.contains(id) && seen.insert(lane.clone()) {
                        candidates.push((id.clone(), lane.clone(), repo.clone()));
                    }
                }
            }
            if let Err(e) = self.ledger.lane_left_prune(seat, &keep) {
                failed.push(format!("{seat} (its lane-left ledger did not write: {e})"));
                continue;
            }
            for (id, lane, repo) in candidates {
                let tip = match with_pass(|pass| pass.standing.tip(self.ledger.global(), &repo, &lane, Some(lane_state)).map(|t| t.cloned())) {
                    Ok(tip) => tip,
                    Err(why) => {
                        failed.push(format!("{seat} ({lane}: {why})"));
                        continue;
                    }
                };
                // Landed, or a branch that never was: nothing to land and nothing to say.
                let Some(tip) = tip.filter(|t| !t.on_main) else { continue };
                match self.ledger.lane_left_due(seat, &lane, &tip.sha, now, tell_s) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        failed.push(format!("{seat} ({lane}: its lane-left ledger did not write: {e})"));
                        continue;
                    }
                }
                let key = format!("lanefill-left:{seat}:{lane}:{}", tip.sha);
                let text = lane_left_line(seat, &id, &lane, tip.ahead);
                match (self.tell)(seat, &text, &key) {
                    Ok(()) => {
                        if let Err(e) = self.ledger.lane_left_mark(seat, &lane, &tip.sha, now) {
                            failed.push(format!("{seat} ({lane}: its lane-left ledger did not write: {e})"));
                        }
                    }
                    Err(e) if reused(&e) => {
                        if let Err(e) = self.ledger.lane_left_mark(seat, &lane, &tip.sha, now) {
                            failed.push(format!("{seat} ({lane}: its lane-left ledger did not write: {e})"));
                        }
                    }
                    Err(e) => failed.push(format!("{seat} ({lane}: {e})")),
                }
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("lane-left: {}", failed.join("; "))) }
    }

    /// Every headless seat's rows that no helper will be started on again — whose last helper left nothing, only commented, or two brought nothing to main — are named ONCE to the seat with the reason and the form that frees it (the row's `next` step when it names a file and line, else its end).
    pub fn passed_over_tell(&self, state: &LaneFillState, now: f64, tell_s: f64) -> Result<(), String> {
        if tell_s <= 0.0 {
            return Ok(());
        }
        let mut failed = Vec::new();
        for (seat, row) in &state.seats {
            if !row.headless_helpers {
                continue;
            }
            if self.draining_fresh_start(seat, now) {
                continue;
            }
            // A row a living helper or a standing lane holds is being worked, not passed over; the projection and the
            // tell name the same rows, so the same held set is skipped here.
            let query_rows: Vec<String> = row.rows.iter().chain(row.startable.iter().flatten()).cloned().collect();
            let standing = match self.ledger.standing_lanes_with_owners(seat, Some(&query_rows), self.helpers.as_ref(), self.active_helpers.as_ref(), self.lane_state.as_ref()) {
                Ok(s) => s,
                Err(why) => {
                    failed.push(format!("{seat} (standing lanes did not read: {why})"));
                    continue;
                }
            };
            let mut held = BTreeSet::new();
            for id in row.rows.iter().chain(row.startable.iter().flatten()) {
                if standing.active.contains_key(id) || standing.blocking.contains_key(id) {
                    held.insert(id.as_str());
                }
            }
            for (id, _at, why, _unread) in self.ledger.waits(seat, row) {
                if held.contains(id.as_str()) {
                    continue;
                }
                match self.ledger.passed_over_due(seat, &id, now) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        failed.push(format!("{seat} ({id}: its passed-over ledger did not write: {e})"));
                        continue;
                    }
                }
                let key = format!("lanefill-passed-over:{seat}:{id}");
                let text = passed_over_line(seat, &id, &why, &self.freed(&id, &why));
                match (self.tell)(seat, &text, &key) {
                    Ok(()) => {
                        if let Err(e) = self.ledger.passed_over_mark(seat, &id, now) {
                            failed.push(format!("{seat} ({id}: its passed-over ledger did not write: {e})"));
                        }
                    }
                    Err(e) if reused(&e) => {
                        if let Err(e) = self.ledger.passed_over_mark(seat, &id, now) {
                            failed.push(format!("{seat} ({id}: its passed-over ledger did not write: {e})"));
                        }
                    }
                    Err(e) => failed.push(format!("{seat} ({id}: {e}")),
                }
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("passed-over: {}", failed.join("; "))) }
    }

    pub fn far_tell(&self, state: &LaneFillState, now: f64, tell_s: f64) -> Result<(), String> {
        if tell_s <= 0.0 {
            return Ok(());
        }
        let mut failed = Vec::new();
        for (seat, row) in &state.seats {
            let Some(node) = row.far.as_ref() else { continue };
            if !self.open(seat, now)? {
                continue;
            }
            // A row a living lane or helper holds is being worked, not free to be started there.
            let standing = match self.ledger.standing_lanes_with_owners(seat, Some(&row.rows), self.helpers.as_ref(), self.active_helpers.as_ref(), self.lane_state.as_ref()) {
                Ok(s) => s,
                Err(why) => {
                    failed.push(format!("{seat} (standing lanes did not read: {why})"));
                    continue;
                }
            };
            for id in &row.rows {
                if standing.active.contains_key(id) || standing.blocking.contains_key(id) {
                    continue;
                }
                let rev = row.revs.get(id).map(String::as_str);
                match self.ledger.far_due(seat, id, rev, now, tell_s * 6.0) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        failed.push(format!("{seat} ({id}: its far ledger did not write: {e})"));
                        continue;
                    }
                }
                let record = self.passed_over.as_ref().and_then(|read| read(id).ok().flatten());
                let key = format!("lanefill-far:{seat}:{id}");
                let text = far_line(seat, node, id, record.as_ref());
                match (self.tell)(seat, &text, &key) {
                    Ok(()) => {
                        if let Err(e) = self.ledger.far_mark(seat, id, rev, now) {
                            failed.push(format!("{seat} ({id}: its far ledger did not write: {e})"));
                        }
                    }
                    Err(e) if reused(&e) => {
                        if let Err(e) = self.ledger.far_mark(seat, id, rev, now) {
                            failed.push(format!("{seat} ({id}: its far ledger did not write: {e})"));
                        }
                    }
                    Err(e) => failed.push(format!("{seat} ({id}: {e}")),
                }
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("far: {}", failed.join("; "))) }
    }

    /// The form that frees a passed-over row, answered by the reason its last helper left it (`why`, the words [`Ledger::waits`] already gives): a row left with nothing, only commented, or two that brought nothing is freed by a new next step that names a file and line; a row that waits on another row or party by the end of that wait; a row that needs a brief by the brief labels still missing.
    fn freed(&self, id: &str, why: &str) -> String {
        if why.contains("left nothing") || why.contains("only commented") || why.contains("brought nothing") {
            return format!("a new next step that names a file and line: fleet step {id} --act 'path:line, what to change' --recheck 6h, or its close with a full sha");
        }
        if why.contains("waits on") {
            return "the end of that wait, named in the line".to_owned();
        }
        if why.contains("needs a brief") {
            return "the brief labels still missing".to_owned();
        }
        // A reason that fits none of the three reads as its end.
        "close it".to_owned()
    }

    /// The starts on `next` in a row that brought nothing, read before another; None: the row rests, and its lead was told
    /// when it began to. A reading that fails counts nothing and is said. A row with no revision never rests: nothing could
    /// end that. One start is enough for a row on main whose helper named nothing missing, unless it left a lane (`left`).
    fn empty_starts(&self, seat: &str, next: &str, rev: Option<&String>, left: bool, now: f64, failed: &mut Vec<String>) -> Option<u64> {
        let Some(ran) = self.ledger.ran(seat, next) else { return Some(0) };
        if ran.get("rest").is_some() {
            let rested_at = ran.get("at").and_then(Value::as_f64).unwrap_or(0.0);
            let row = self.passed_over.as_ref().and_then(|read| read(next).ok().flatten());
            let woke = row
                .as_ref()
                .map(|row| comment_wakes_look(&self.ledger.global, &self.ledger.global, row, rested_at))
                .unwrap_or(false);
            return (!self.ledger.rests(seat, next, rev) || woke).then_some(0);
        }
        let settings = super::values_arc(&self.ledger.global);
        let looked = !left
            && ran.get("look").and_then(Value::as_str).is_some_and(|asked| {
                let row = self.passed_over.as_ref().and_then(|read| read(next).ok().flatten());
                row.and_then(|row| asked_of(seat, &row)).as_deref() == Some(asked)
            });
        let after = settings.get(REST_KEY).and_then(Value::as_u64).unwrap_or(2).min(if looked { 1 } else { u64::MAX });
        let (Some(brought), Some(rev), Some(at)) = (&self.brought, rev, ran.get("at").and_then(Value::as_f64)) else { return Some(0) };
        let before = ran.get("empty").and_then(Value::as_u64).unwrap_or(0);
        match brought(seat, next, at) {
            Ok(Some(true)) => return Some(0),
            // A trial says nothing about the row: its block comes back by itself.
            Ok(Some(false)) if ran.get("trial") == Some(&Value::Bool(true)) => return Some(before),
            Ok(Some(false)) if after == 0 || before + 1 < after => return Some(before + 1),
            Ok(Some(false)) => {}
            Ok(None) => {
                eprintln!("lane-fill: {seat}: whether {next}'s last helper brought anything is unknown: its project's trunk does not read");
                return Some(before);
            }
            Err(why) => {
                failed.push(format!("{seat} (lanefill: whether {next}'s last helper brought anything did not read: {why})"));
                return Some(before);
            }
        }
        let empty = before + 1;
        let key = format!("lanefill-rests/{seat}/{next}/{}", (at * 1e6).round() as i64);
        let found = if looked { "commits on main name it, and the helper that looked named nothing missing".to_owned() } else { format!("{empty} helpers in a row brought nothing to main") };
        let text = format!("[fleet] lane-fill rests {next} of {seat}: {found}. It starts \
            none on it until somebody other than {seat} changes the row: say what done needs now, or close it.");
        let told = match (self.lead)(seat) {
            Err(e) => Err(format!("its lead did not read ({e})")),
            Ok(None) => {
                failed.push(format!("{seat} ({next} rests and no lead is bound to tell)"));
                Ok(())
            }
            Ok(Some(lead)) => (self.tell)(&lead, &super::page(&lead, &format!("lanefill:{seat}"), &text, &key), &key)
                .or_else(|e| if reused(&e) { Ok(()) } else { Err(e) }),
        };
        // Untold, the rest is not written: the next look judges and tells again, and starts nothing meanwhile.
        if let Err(e) = told.and_then(|()| self.ledger.record_rest(seat, next, json!({"at": now, "empty": empty, "rest": rev, "looked": looked}))) {
            failed.push(format!("{seat} ({next} rests; {e})"));
        }
        None
    }

    /// Start helpers for `seat`: `head` when none runs, then `row.startable`, one per row, one
    /// per free lane, `row.headless_per_look` at most. Above one a look a row already
    /// started at its revision is passed over, and after `lanefill.headless_fail_stop` failures one is tried at a time. One
    /// row's refusal never ends the pass; a second refused launch does: it is the door's answer then, not the row's.
    // The eight arguments are main's own shape and this change added none of them; the door reads a
    // warning in a file it touches as an error, so the count is allowed here rather than reshaped.
    #[allow(clippy::too_many_arguments)]
    fn start(&self, seat: &str, head: Option<&str>, row: &LaneFillRow, fill: Filling, standing: &StandingLanes, now: f64, ruled: &mut Option<String>) -> Vec<String> {
        if row.far.is_some() {
            return Vec::new();
        }
        let mut failed = Vec::new();
        let (per_look, mut helpers, mut fails) = (row.headless_per_look, fill.running, fill.fails);
        let many = per_look > 1;
        let (Some(cap), Some(lanes)) = (row.cap, row.running) else { return failed };
        let raw_free = row.free.unwrap_or(cap - lanes) - since_sample(row, &helpers);
        let kept = i64::from(self.ledger.hand_hold(seat, Some(row), &helpers, Some(standing), now).is_some());
        let free = usize::try_from(raw_free - kept).unwrap_or(0);
        if free == 0 || (!many && !helpers.is_empty()) {
            return failed;
        }
        let one = usize::from(helpers.is_empty());
        let mut owed = per_look.min(free);
        // What the hold reader could not read: kept to record after the launches, a launch clearing `held`.
        let mut unread: Option<String> = None;
        if many {
            match self.hold.as_ref() {
                // No reader at all is no reading that has not arrived: the front cannot know whether helpers may pile on.
                None => {
                    owed = owed.min(one);
                    failed.push(format!("{seat} (lanefill Start: no hold reader is bound here)"));
                }
                Some(hold) => match hold(seat, now) {
                    Ok(None) => {}
                    Ok(Some(why)) => {
                        self.ledger.record_held(seat, now, &why);
                        return failed;
                    }
                    // What did not read permits no extra helper; the first is owed as it always was. That is a HOLD, not a
                    // failed pass: at a release the stack look has not run yet, and a reading that stays missing is the
                    // stack-hub look's own alarm over its hub reading, not this pass's to say.
                    Err(why) => {
                        owed = owed.min(one);
                        unread = Some(why);
                    }
                },
            }
            if fails >= row.headless_fail_stop {
                owed = owed.min(one);
            }
        }
        let Some(launch) = &self.launch else {
            failed.push(format!("{seat} (lanefill Start: no helper launcher is bound here)"));
            return failed;
        };
        let first = head.filter(|_| helpers.is_empty());
        // At one a look the head alone is started unless it rests or is skipped as already worked/ineligible:
        // then the next named row is tried (a real launcher error still stops right after the head).
        let others = if many { row.startable.as_ref() } else { first.map(|_| &row.rows) };
        let extras = others.into_iter().flatten().map(String::as_str).filter(|next| Some(*next) != first);
        let mut refused = 0;
        for next in first.into_iter().chain(extras) {
            if owed == 0 || refused == 2 {
                break;
            }
            let rev = row.revs.get(next);
            if helpers.iter().any(|h| h.row == next)
                || standing.active.contains_key(next)
                || standing.blocking.contains_key(next)
                || (many && self.ledger.tried(seat, next, rev))
            {
                continue;
            }
            let left = standing.left.contains_key(next);
            let Some(empty) = self.empty_starts(seat, next, rev, left, now, &mut failed) else { continue };
            // The launch gives the row's room away: it and the lanes before it are asked afresh, not from a kept answer.
            with_pass(|pass| pass.standing.rooms.clear());
            let only = [next.to_owned()];
            let asked = fleetd_infra::roomstatus::fresh(|| {
                self.ledger.standing_lanes_with_owners(seat, Some(&only), self.helpers.as_ref(), self.active_helpers.as_ref(), self.lane_state.as_ref())
            });
            let now_standing = match asked {
                Ok(s) if !s.blocking.contains_key(next) => s,
                Ok(_) => continue,
                Err(e) => {
                    failed.push(format!("{seat} (lanefill Start for {next}: not started, its lanes did not read: {e})"));
                    continue;
                }
            };
            let record = self.passed_over.as_ref().and_then(|read| read(next).ok().flatten());
            let on_main = record.as_ref().and_then(|row| on_main_note(&self.ledger.global, row));
            let look = on_main.as_ref().and(record.as_ref()).and_then(|row| asked_of(seat, row));
            let note = before_note(next, &now_standing, on_main);
            let last = self.ledger.ran(seat, next).and_then(|r| r.get("at")?.as_f64());
            let trial = record.is_some_and(|row| super::blockend::trial_of(&row, last));
            // On disk before the launch: a front that dies during it must not start this row again when it comes back.
            helpers.push(Started { row: next.to_owned(), at: now, handle: String::new(), rev: rev.cloned().unwrap_or_default() });
            if let Err(e) = self.ledger.record_started(seat, &helpers, |_| ()) {
                failed.push(format!("{seat} (lanefill Start for {next}: not started, its ledger line did not write: {e})"));
                return failed;
            }
            let wrote = match launch(seat, next, note.as_deref()) {
                Ok(handle) => {
                    owed -= 1;
                    let helper = helpers.last_mut().expect("just pushed");
                    helper.handle = handle;
                    let helper = helper.clone();
                    self.ledger.record_started(seat, &helpers, |doc| launched(doc, &helper, many, empty, trial, look.as_deref()))
                }
                // Another start reserved the place first: no failure of the row or the launcher. The row stays ready for
                // the next look, and no place is left for the ones behind it.
                Err(e) if e == NO_LANE => {
                    helpers.pop();
                    owed = 0;
                    self.ledger.record_started(seat, &helpers, |_| ())
                }
                // The row itself became closed, held/dropped, or already worked by another helper between the sample
                // and launch: pop the pending handle, leave `owed`/`refused`/`fails`/`failed` untouched, and advance
                // to the next candidate row instead of failing the timed pass.
                Err(e) if is_row_skip_refusal(&e) => {
                    helpers.pop();
                    self.ledger.record_started(seat, &helpers, |_| ())
                }
                // A rule holds the seat's starts: a decision, kept as the seat's hold, and no other row is asked.
                Err(e) if e.ends_with(SEAT_HELD_NOT_STARTING) => {
                    helpers.pop();
                    owed = 0;
                    let why = e.trim_end_matches(SEAT_HELD_NOT_STARTING);
                    self.ledger.record_held(seat, now, why);
                    *ruled = Some(why.to_owned());
                    self.ledger.record_started(seat, &helpers, |_| ())
                }
                Err(e) if e.contains(crate::work::OFF_LANE) => {
                    helpers.pop();
                    let what = e.split("; nothing claimed").next().unwrap_or(&e);
                    let key = format!("lanefill-folder:{seat}:{}", fleetd_infra::crypto::sha256_hex(what.as_bytes()));
                    let text = format!("@{seat} [fleet] wrong-folder: {next} is not started. {what}. It is left as it is: clear it (commit or land its work, leave the folder, `git switch` to its lane) and the next look starts the row.");
                    match (self.tell)(seat, &text, &key) {
                        Err(why) if !reused(&why) => failed.push(format!("{seat} (lanefill Start for {next}: {what}; the seat was not told: {why})")),
                        _ => {}
                    }
                    self.ledger.record_started(seat, &helpers, |_| ())
                }
                Err(e) => {
                    helpers.pop();
                    refused += 1;
                    fails += 1;
                    failed.push(format!("{seat} (lanefill Start for {next}: {e})"));
                    self.ledger.record_started(seat, &helpers, |doc| {
                        if many {
                            doc.insert("fails".into(), json!(fails));
                        }
                    })
                }
            };
            if let Err(e) = wrote {
                failed.push(format!("{seat} (lanefill Start for {next}: its handle did not write: {e})"));
                return failed;
            }
        }
        // After the launches: `launched` clears `held`, and the seat is still held at one while the reading is missing.
        if let Some(why) = unread {
            self.ledger.record_held(seat, now, &why);
        }
        failed
    }

    /// A WALLED SEAT IS OWED NOTHING (wall tooth fault a): no nudge, no row and no helper start while its rest or the wall
    /// door holds it, nor while the door owes it its resume; each line would be spent as a retry against the wall. The one
    /// wall reader decides, over the global records (lanefill holds no seat record, so a wall park or a freeze is read by the
    /// typer's own hold gate). A lapsed rest the door did not date is read again from its pane by the wall door's pass, which
    /// rests a still-walled seat again.
    fn open(&self, seat: &str, now: f64) -> Result<bool, String> {
        self.open_gate(seat, now, true)
    }

    fn open_start(&self, seat: &str, now: f64) -> Result<bool, String> {
        self.open_gate(seat, now, false)
    }

    /// `held`: whether a drain or a promised restart holds this ask; only the telling gate's checks ask that.
    fn open_gate(&self, seat: &str, now: f64, held: bool) -> Result<bool, String> {
        use fleetd_seats::relaunchqueue::{self as rq, FreshStartDrain};
        use fleetd_seats::walldoor::{wall_state, Records, WallState};
        let records_dir = self.ledger.global.join("fleetd-front/seats");
        if fleetd_seats::record::record_read_in_dir(&records_dir, seat)
            .ok()
            .flatten()
            .is_some_and(|rec| fleetd_seats::record::is_test_seat(&rec))
        {
            return Ok(false);
        }
        if held {
            let bound_h = rq::fresh_start_drain_h(&super::values_arc(&self.ledger.global));
            match rq::fresh_start_drain(&records_dir, seat, now, bound_h) {
                Some(FreshStartDrain::Draining { .. }) => return Ok(false),
                Some(FreshStartDrain::Expired { .. }) => {}
                None if fleetd_seats::helperdoor::pauses(&records_dir, seat) => return Ok(false),
                None => {}
            }
        }
        match wall_state(&Records::global(&self.ledger.global), seat, now) {
            Ok(wall) => Ok(matches!(wall, WallState::Closed | WallState::Due { confirmed: false, .. })),
            Err(why) => Err(format!("{seat} (its wall did not read, so nothing was sent: {why})")),
        }
    }

    pub fn fire(&self, keys: &[String], state: &LaneFillState, now: f64, window: f64, stop_after: u64) -> Result<(), String> {
        let mut failed = Vec::new();
        for key in keys {
            let seat = key.split('@').next().unwrap_or_default();
            let Some(row) = state.seats.get(seat) else { continue };
            if row.far.is_some() {
                continue;
            }
            match self.open(seat, now) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(why) => {
                    failed.push(why);
                    continue;
                }
            }
            let candidates: Vec<String> = row.rows.iter().chain(row.startable.iter().flatten()).cloned().collect();
            let live_lanes = match self.ledger.standing_lanes_with_owners(seat, Some(&candidates), self.helpers.as_ref(), self.active_helpers.as_ref(), self.lane_state.as_ref()) {
                Ok(s) => s,
                Err(why) => {
                    failed.push(format!("{seat} (standing lanes did not read, so nothing was sent: {why})"));
                    continue;
                }
            };
            let held = |id: &String| live_lanes.active.contains_key(id) || live_lanes.blocking.contains_key(id);
            let counted = LaneFillRow { queued_n: self.ledger.could_start(seat, row, &live_lanes), ..row.clone() };
            let row = &counted;
            let mut rows_free: Vec<String> = row.rows.iter().filter(|id| !held(id)).cloned().collect();
            if rows_free.len() < row.rows.len() {
                for id in row.startable.iter().flatten() {
                    if rows_free.len() >= row.rows.len() {
                        break;
                    }
                    if !held(id) && !rows_free.contains(id) {
                        rows_free.push(id.clone());
                    }
                }
            }
            let standing = seat_state(row.alive, row.queued_set.as_deref(), &rows_free);
            let (count, paged) = self.ledger.unchanged(seat, &standing);
            let anchor = self.ledger.nudged_at(seat);
            let told = self.ledger.told(seat);
            let late = stop_after > 0 && unanswered(row, told.as_ref());
            let (paged, told_at) = (paged || told.as_ref().is_some_and(|t| t.paged), told.map(|t| t.at).or(anchor).unwrap_or(0.0));
            let count = if late { count.max(stop_after) } else { count };
            let fill = if row.headless_helpers { self.filling(seat, row, now, window) } else { Filling { running: Vec::new(), active: false, fails: 0 } };
            let window = if late || self.owed_since(seat, row) { 0.0 } else { window };
            let many = row.headless_per_look > 1;
            let running = row.running.map(|n| n + since_sample(row, &fill.running));
            match lanefill_decide(row.cap, running, &rows_free, anchor, now, window, count, stop_after, row.headless_helpers) {
                // The refill owns a seat it fills: telling the seat to start the same rows itself would double them.
                LaneFillDecision::Nudge(_) if many && fill.active && fill.fails < row.headless_fail_stop => {}
                LaneFillDecision::Skip(_) => {}
                LaneFillDecision::Page(rows) => {
                    if paged {
                        continue;
                    }
                    let text = if late { unanswered_line(seat, row, told_at, now, None) } else { lanefill_stopped_line(seat, row.running, row.cap, &rows, count) };
                    if let Some(why) = self.page_lead(seat, &text, if late { told_at } else { anchor.unwrap_or(0.0) }, now) {
                        failed.push(format!("{seat} (stopped after {count} unchanged nudge(s); its lead was not told: {why})"));
                    }
                }
                LaneFillDecision::Start(head) => {
                    let mut ruled = None;
                    let refused = self.start(seat, Some(&head), row, fill, &live_lanes, now, &mut ruled);
                    // No helper of the seat's own and none fleet could start: only its lead can move it.
                    let why: Vec<&str> = refused.iter().chain(&ruled).map(String::as_str).collect();
                    if late && !paged && !why.is_empty() && self.ledger.started(seat).is_empty() {
                        let text = unanswered_line(seat, row, told_at, now, Some(&why.join("; ")));
                        failed.extend(self.page_lead(seat, &text, told_at, now).map(|why| format!("{seat} (its lead was not told: {why})")));
                    }
                    failed.extend(refused);
                }
                LaneFillDecision::Nudge(rows) => {
                    let mut sorted = rows.clone();
                    sorted.sort();
                    // The front has no pane waker, and the chat door drops a key it has seen. Each owed headless nudge is its
                    // own delivery, stable across retries until the ledger advances; for any other seat the same rows are one
                    // delivery until another helper ends. A held row still never counts twice.
                    let key_id = if row.headless_helpers && stop_after > 0 {
                        let at = (anchor.unwrap_or(row.since) * 1e6).round() as i64;
                        format!("lanefill:{seat}:headless:{at}:{}", sorted.join(","))
                    } else {
                        format!("lanefill:{seat}:{}:{}", (row.owed_at.unwrap_or(row.since) * 1e6).round() as i64, sorted.join(","))
                    };
                    let pane_why = match &self.waker {
                        None => "no pane waker is bound here".to_owned(),
                        Some(waker) => match waker(seat, &rows, row.cap) {
                            Ok((status, _)) if status == "sent" || status == "queued" => {
                                self.ledger.record_nudge(seat, now, &rows, &standing, true, None);
                                continue;
                            }
                            Ok((status, detail)) => format!("{status}: {detail}"),
                            Err(e) => e,
                        },
                    };
                    let held = self.ledger.chat_keys(seat).contains(&key_id);
                    let notes: Vec<String> = rows.iter()
                        .filter_map(|id| before_note(id, &live_lanes, None))
                        .collect();
                    let extra = if notes.is_empty() { String::new() } else { format!(" {}", notes.join(" ")) };
                    // A machine's row reaches a seat's conversation only when it names the seat (fleetd_chat deliverable.rs): without
                    // the name every telling lay unread in its inbox and its lead was paged for no answer.
                    match (self.tell)(seat, &format!("@{seat} {}{extra}", line(&rows, row.queued_n, row.cap)), &key_id) {
                        Ok(()) => self.ledger.record_nudge(seat, now, &rows, &standing, !held, Some(&key_id)),
                        Err(e) if reused(&e) => self.ledger.record_nudge(seat, now, &rows, &standing, false, Some(&key_id)),
                        Err(e) => failed.push(format!("{seat} (pane: {pane_why}; chat: {e})")),
                    }
                }
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("lane-fill nudge undelivered: {}", failed.join("; "))) }
    }
}

fn lane_left_line(seat: &str, row: &str, lane: &str, ahead: u64) -> String {
    let commits = if ahead == 1 { "1 commit".to_owned() } else { format!("{ahead} commits") };
    format!("@{seat} [fleet] lane-left: {lane} holds {row} with {commits} not on main and the helper that worked it \
        no longer lives. Three ways on: `fleet land enter` in the lane's room, keep working the lane there, or \
        release the lane and close {row}.")
}

fn far_line(seat: &str, node: &str, row: &str, record: Option<&crate::record::Row>) -> String {
    let word = |key: &str| record.and_then(|rec| rec.get(key)).and_then(Value::as_str)
        .map(str::trim).filter(|w| !w.is_empty()).unwrap_or("not named");
    let ready = fleetd_chat::beaconpass::READY_ON;
    format!("@{seat} {ready}{node}: {row}. Next: {}. Criterion: {}. Start it there; it is named again only \
        when {row} changes or after an hour.", word("next"), word("criteria"))
}

fn passed_over_line(seat: &str, row: &str, why: &str, freed: &str) -> String {
    format!("@{seat} [fleet] passed-over: {row} is not started on again because {why}. It is freed by {freed}. \
        It is named again only when it still stands after a day.")
}

pub fn lane_tip(repo: &str, lane: &str, global: Option<&Path>) -> Result<Option<LaneTip>, String> {
    let checkout = repo.strip_suffix("/.git").unwrap_or(repo);
    let at = Path::new(checkout);
    let git = crate::git::Git { timeout: std::time::Duration::from_secs(60) };
    let rev = |name: &str| git.run(at, &["rev-parse", "--verify", "-q", "--end-of-options", name]);
    // Lane-fill asks this of every held lane on every pass, so no program is started for what has not moved: a full
    // ref name is read from the repository's files, and what git says about two commits is kept by their ids.
    // A missing ref answers empty handed; a repo or ref git could not read answers with its fatal line.
    let resolve = |names: &[String]| -> Result<Option<(String, String)>, String> {
        for name in names {
            let got = rev(name);
            if got.ok() && !got.out.is_empty() {
                return Ok(Some((name.clone(), got.out)));
            }
            if !got.err.is_empty() {
                return Err(format!("git rev-parse {name}: {}", got.err));
            }
        }
        Ok(None)
    };
    let branches = [format!("refs/heads/lane/{lane}"), format!("refs/heads/{lane}")];
    let Some((branch_ref, tip)) = resolve(&branches)? else { return Ok(None) };
    let trunk_name = trunk_name(at, global);
    let trunks = [format!("refs/remotes/origin/{trunk_name}"), format!("refs/heads/{trunk_name}")];
    let Some((_, trunk)) = resolve(&trunks)? else {
        eprintln!("lane-fill: lane {lane} of {checkout} is unknown: no trunk (origin/{trunk_name} or {trunk_name}) resolved");
        return Ok(None);
    };
    let ahead = match ahead_in_one_walk(&git, at, &tip, &trunk) {
        Some(ahead) => ahead,
        None => ahead_asked_alone(&git, at, &tip, &trunk)?,
    };
    let on_main = ahead == 0;
    let own_commit = branch_made_tip(repo, at, &branch_ref, &tip);
    let commit_ts = fleetd_infra::revlist_cache::commit_time(at, &tip, || {
        let how = crate::git::How { read: true, ..Default::default() };
        let ct = git.call(at, &["show", "-s", "--format=%ct", "--end-of-options", &tip], how);
        ct.ok().then(|| ct.out.trim().parse::<i64>().ok()).flatten().ok_or(())
    })
    .ok()
    .map(|t| t as f64);
    Ok(Some(LaneTip { sha: tip, on_main, ahead, own_commit, commit_ts }))
}

pub fn trunk_name(at: &Path, global: Option<&Path>) -> String {
    let default_branch = || {
        let git = crate::git::Git { timeout: std::time::Duration::from_secs(60) };
        let head = git.run(at, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"]);
        head.out.trim().strip_prefix("refs/remotes/origin/").filter(|_| head.ok()).map(str::to_owned)
    };
    global.and_then(|g| catalog_trunk(at, g)).or_else(default_branch).unwrap_or_else(|| "main".to_owned())
}

fn catalog_trunk(at: &Path, global: &Path) -> Option<String> {
    let vals = super::values_arc(global);
    let rows = vals.get("land.next.projects")?.as_array()?;
    let here = fleetd_infra::routeread::project_identity(at);
    for row in rows.iter().filter_map(Value::as_str) {
        let Some((_, spec)) = row.split_once('=') else { continue };
        let Ok(doc) = serde_json::from_str::<Value>(spec.trim()) else { continue };
        let (Some(url), Some(trunk)) = (
            doc.get("url").and_then(Value::as_str),
            doc.get("trunk").and_then(Value::as_str),
        ) else { continue };
        if !url.is_empty() && !trunk.is_empty() && fleetd_infra::routeread::normalize_remote(url) == here {
            return Some(trunk.to_owned());
        }
    }
    None
}

/// One walk's answer for every tip it was given: each commit a tip has that the trunk lacks, with its parents.
#[derive(Default)]
struct Walked {
    /// Every tip ever asked of this checkout: the next walk answers them all.
    asked: HashSet<String>,
    trunk: String,
    covered: HashSet<String>,
    lacked: HashMap<String, Vec<String>>,
}

/// How many commits of `tip` the trunk lacks (0: on the trunk).
fn ahead_in_one_walk(git: &crate::git::Git, at: &Path, tip: &str, trunk: &str) -> Option<u64> {
    static WALKS: std::sync::LazyLock<Mutex<HashMap<PathBuf, Walked>>> = std::sync::LazyLock::new(Default::default);
    if !crate::vcs::full_sha(tip) || !crate::vcs::full_sha(trunk) {
        return None;
    }
    let mut walks = WALKS.lock().unwrap_or_else(|e| e.into_inner());
    let walked = walks.entry(at.to_path_buf()).or_default();
    if walked.trunk != trunk || !walked.covered.contains(tip) {
        // Tips of lanes long gone are dropped with the rest; a live one is asked again on the next pass.
        if walked.asked.len() >= 4096 {
            walked.asked.clear();
        }
        let added = walked.asked.insert(tip.to_owned());
        let tips: String = walked.asked.iter().map(|t| format!("{t}\n")).collect();
        let how = crate::git::How { read: true, stdin: Some(tips.as_bytes()), ..Default::default() };
        let ran = git.call(at, &["rev-list", "--parents", "--stdin", &format!("^{trunk}")], how);
        if !ran.ok() {
            // One unreadable commit fails the whole walk: leave it out, or, when it is not the new one, start over.
            if added {
                walked.asked.remove(tip);
            } else {
                walked.asked.clear();
            }
            return None;
        }
        walked.lacked = ran.out.lines().filter_map(|line| {
            let mut ids = line.split(' ').map(str::to_owned);
            Some((ids.next()?, ids.collect()))
        }).collect();
        walked.covered = walked.asked.clone();
        walked.trunk = trunk.to_owned();
    }
    let (mut seen, mut next, mut ahead) = (HashSet::new(), vec![tip], 0);
    while let Some(id) = next.pop() {
        if let Some(parents) = walked.lacked.get(id) {
            ahead += 1;
            next.extend(parents.iter().map(String::as_str).filter(|p| seen.insert(*p)));
        }
    }
    Some(ahead)
}

/// The two questions about one tip, for the one the walk did not answer: its refusal names what git could not read.
fn ahead_asked_alone(git: &crate::git::Git, at: &Path, tip: &str, trunk: &str) -> Result<u64, String> {
    let on_main = fleetd_infra::revlist_cache::is_ancestor(at, tip, trunk, || {
        let ran = git.run(at, &["merge-base", "--is-ancestor", "--end-of-options", tip, trunk]);
        match ran.code {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(format!("git merge-base --is-ancestor: {}", ran.err)),
        }
    })?;
    let ahead = if on_main {
        0
    } else {
        fleetd_infra::revlist_cache::count_one_way(at, trunk, tip, || {
            let got = git.run(at, &["rev-list", "--count", "--end-of-options", &format!("{trunk}..{tip}")]);
            if !got.ok() {
                return Err(format!("git rev-list: {}", got.err));
            }
            got.out.trim().parse::<u64>().map_err(|_| format!("git rev-list printed no count: {}", got.out))
        })?
    };
    Ok(ahead)
}

/// Whether `branch_ref`'s reflog in the repository common git dir proves `tip` was made as a commit on this branch
/// (not branched off trunk with 0 commits, reset, or fast-forwarded). No reflog reads as `false`.
fn branch_made_tip(repo: &str, checkout: &Path, branch_ref: &str, tip: &str) -> bool {
    let common = {
        let p = Path::new(repo);
        if p.is_dir() && p.join("HEAD").is_file() {
            Some(p.to_path_buf())
        } else {
            crate::vcs::common_of(checkout).map(|(_, c)| c)
        }
    };
    let Some(common) = common else { return false };
    let log_path = common.join("logs").join(branch_ref);
    let Ok(bytes) = crate::retire::read_small(&log_path, 1 << 20, true) else { return false };
    reflog_made_tip(&String::from_utf8_lossy(&bytes), tip)
}

/// Whether the most recent transition into `tip` in a branch reflog (`logs/refs/heads/...`) created a commit on the
/// branch rather than branching off trunk, resetting, or fast-forwarding.
fn reflog_made_tip(text: &str, tip: &str) -> bool {
    let Some(line) = text.lines().rev().find(|line| {
        let Some((head, _)) = line.split_once('\t') else { return false };
        let mut parts = head.split(' ');
        let (old, new) = (parts.next(), parts.next());
        new == Some(tip) && old != Some(tip)
    }) else {
        return false;
    };
    let Some((_, said)) = line.split_once('\t') else { return false };
    reflog_action_committed(said, tip)
}

/// The helpers started since `row` was sampled: its running count holds those that ran then, and must not be spent twice.
fn since_sample(row: &LaneFillRow, helpers: &[Started]) -> i64 {
    (helpers.len() as i64 - row.helpers).max(0)
}

/// What a seat's lead is told when its telling went unanswered; `refused` is why fleet could start no helper for it either.
fn unanswered_line(seat: &str, row: &LaneFillRow, told_at: f64, now: f64, refused: Option<&str>) -> String {
    let count = |n: Option<i64>| n.map_or_else(|| "?".to_owned(), |n| n.to_string());
    let why = refused.map_or_else(String::new, |why| format!(" Fleet could start none for it: {why}."));
    format!("{seat} was told {} min ago to start helpers and runs none more ({}/{} lanes; {} rows queued, first: {}).{why} It is paged \
        once until it starts one. Read the seat: its turn may be long or hung, or its rows wait on someone (`fab task comment <id> \
        'BLOCKED: <why>'` takes a row out).", ((now - told_at) / 60.0).round() as i64, count(row.running), count(row.cap), row.queued_n, row.rows.join(", "))
}

/// `fleet q lane-fill --hours N`: each seat's helpers against its width, and ready rows beside a free place by hour,
/// over the ledger's last N hours.
fn use_lines(global: &Path, hours: &str, now: f64) -> Vec<String> {
    let Some(n) = hours.parse::<f64>().ok().filter(|n| n.is_finite() && *n > 0.0) else {
        return vec![format!("lane-fill: --hours wants a number of hours over 0, not {hours:?}")];
    };
    let path = global.join(".state").join(lanecap_sample::LEDGER);
    let text = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) => return vec![format!("lane-fill: UNKNOWN, {} did not read ({e})", path.display())],
    };
    let since = now - n * 3600.0;
    let seats = lanecap_sample::helper_use(&text, since);
    let mut out = vec![format!("lane-fill: {} seat(s), helpers run of the width each may run, over the last {n} h", seats.len())];
    out.extend(seats.iter().map(|(seat, u)| {
        let mean = |sum: i64| sum as f64 / u.samples as f64;
        format!("  {seat:<28} {:.1} of {:.1} helpers; none in {:.0}% of {} samples, all in {}", mean(u.helpers), mean(u.width),
            100.0 * u.at_none as f64 / u.samples as f64, u.samples, u.at_width)
    }));
    let by_hour = lanecap_sample::free_beside_hours(&text, since);
    out.push(format!("lane-fill: ready rows beside a free place by hour, over the last {n} h"));
    let mut grouped: BTreeMap<i64, Vec<&lanecap_sample::ProjectHour>> = BTreeMap::new();
    for ph in &by_hour {
        grouped.entry(ph.at).or_default().push(ph);
    }
    for (hour_at, rows) in grouped {
        let when = fleetd_bones::health_passes::clock_day_hm(hour_at as f64);
        let hits: Vec<&&lanecap_sample::ProjectHour> = rows.iter().filter(|r| r.ready_beside_free_min > 0).collect();
        // A minute that did not read is on neither side of the share; an hour with none read has no share.
        let share = |count: u64, minutes: u64, unknown: u64| {
            let left = if unknown > 0 { format!(" ({unknown} min UNKNOWN, left out)") } else { String::new() };
            match minutes.saturating_sub(unknown) {
                0 => (format!("UNKNOWN, none of {minutes} min read"), String::new()),
                read => (format!("{count}/{read} min ({:.0}%)", 100.0 * count as f64 / read as f64), left),
            }
        };
        if hits.is_empty() {
            let label = if rows.len() == 1 { rows[0].project.as_str() } else { "all projects" };
            let unknown = rows.iter().map(|r| r.unknown).max().unwrap_or(0);
            let (said, left) = share(0, rows[0].minutes, unknown);
            out.push(format!("  {when}  {label:<20} {said}, longest wait 0 min{left}"));
        } else {
            for r in hits {
                let (said, left) = share(r.ready_beside_free_min, r.minutes, r.unknown);
                out.push(format!("  {when}  {:<20} {said}, peak {} ready, longest wait {} min{left}", r.project, r.peak_ready, r.longest_wait_min));
            }
        }
    }
    out
}

/// The chat door's reused-key refusal: the row is already on disk, so it is delivered.
fn reused(err: &str) -> bool {
    err.contains("reused") || err.contains("already used")
}

#[derive(Default)]
struct Shared {
    state: LaneFillState,
    /// Each named seat's last sample, and what the last look did about reading for it.
    samples: BTreeMap<String, Value>,
    reading: BTreeMap<String, String>,
    fired: BTreeSet<String>,
    /// When every named seat is next read; a look woken for one seat leaves it standing.
    next_look: f64,
}

enum Job {
    Tick(Names, Read),
    Nudge(Arc<Nudge>, Option<ReadingOwed>),
    Query(crate::books::BookReader),
}

struct Part {
    job: Job,
    held: Arc<Mutex<Shared>>,
    root: PathBuf,
}

impl Body for Part {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let k = match Knobs::of(&values(&self.root)) {
            Ok(k) => k,
            Err(e) => return Outcome::Failed(e),
        };
        let now = secs(ctx.now);
        match &self.job {
            Job::Query(_) => Outcome::Unchanged,
            Job::Tick(names, read) => {
                if !k.enabled {
                    ctx.wake_in(super::safe_duration(k.look_s));
                    return Outcome::Unchanged;
                }
                let freed: BTreeSet<String> = ctx.events().iter().filter_map(|e| e.data["seat"].as_str().map(str::to_owned)).collect();
                let due = hold(&self.held).next_look;
                let woken = ctx.trigger.starts_with("event:") && now < due;
                let next = if woken { due } else { now + k.look_s };
                ctx.wake_in(super::safe_duration(next - now));
                let (names_got, names_spent) = fleetd_bones::clock::Spent::of(|| names(&k.families));
                if let Some(bytes) = names_spent.read {
                    ctx.note_read("lane_names", bytes);
                }
                let mut seats = match names_got {
                    Ok(seats) => seats,
                    Err(why) => return Outcome::Failed(why),
                };
                seats.sort();
                let mut s = hold(&self.held);
                s.next_look = next;
                if seats.is_empty() && s.state.seats.is_empty() {
                    return Outcome::Unchanged;
                }
                let mut look_read = 0u64;
                for seat in seats.iter().filter(|seat| !woken || freed.contains(*seat)) {
                    let (mut doc, seat_spent) = fleetd_bones::clock::Spent::of(|| read(seat, now));
                    look_read = look_read.saturating_add(seat_spent.read.unwrap_or(0));
                    if freed.contains(seat) {
                        doc["freed"] = json!(true);
                    }
                    // Half a look early, so the look that is due is never missed by the pass's own jitter.
                    doc["answer_s"] = json!((k.answer_looks - 0.5).max(0.0) * k.look_s);
                    s.state.apply(now, &doc);
                    s.samples.insert(seat.clone(), doc.clone());
                    ctx.emit("seat.lanefill", &format!("{seat}@{}", (now * 1e6).round() as i64), doc);
                }
                if look_read > 0 {
                    ctx.note_read("lane_look", look_read);
                }
                s.samples.retain(|seat, _| seats.contains(seat));
                s.reading.retain(|seat, _| seats.contains(seat));
                s.state.seats.retain(|seat, _| seats.contains(seat));
                s.state.running.retain(|seat, _| seats.contains(seat));
                Outcome::Changed
            }
            Job::Nudge(nudge, owed) => {
                if !k.enabled {
                    return Outcome::Unchanged;
                }
                let state = hold(&self.held).state.clone();
                let _pass = PassScope::enter();
                let mut bad = Vec::new();
                let mut changed = false;
                if let Some(owed) = owed {
                    let samples = hold(&self.held).samples.clone();
                    let (read, spent) = fleetd_bones::clock::Spent::of(|| nudge.reading(owed, &samples, &state, now, k.window_s));
                    if let Some(bytes) = spent.read {
                        ctx.note_read("nudge_reading", bytes);
                    }
                    bad.extend(read.failed);
                    changed |= read.started;
                    hold(&self.held).reading = read.said;
                }
                let (filled, spent) = fleetd_bones::clock::Spent::of(|| nudge.refill(&state, now, k.window_s, k.look_s));
                if let Some(bytes) = spent.read {
                    ctx.note_read("nudge_refill", bytes);
                }
                let (left, spent) = fleetd_bones::clock::Spent::of(|| nudge.lane_left(&state, now, k.lane_left_tell_s));
                if let Some(bytes) = spent.read {
                    ctx.note_read("nudge_lane_left", bytes);
                }
                let (over, spent) = fleetd_bones::clock::Spent::of(|| nudge.passed_over_tell(&state, now, k.passed_over_tell_s));
                if let Some(bytes) = spent.read {
                    ctx.note_read("nudge_passed_over", bytes);
                }
                let (far, spent) = fleetd_bones::clock::Spent::of(|| nudge.far_tell(&state, now, k.passed_over_tell_s));
                if let Some(bytes) = spent.read {
                    ctx.note_read("nudge_far", bytes);
                }
                for r in [filled, left, over, far] {
                    if let Err(e) = r {
                        bad.push(e);
                    }
                }
                let ((keys, wake), spent) = fleetd_bones::clock::Spent::of(|| nudge.due(&state, now, k.window_s));
                if let Some(bytes) = spent.read {
                    ctx.note_read("nudge_due", bytes);
                }
                if let Some(at) = wake {
                    ctx.wake_in(super::safe_duration((at - now).max(0.0) + 0.001));
                }
                let fresh: Vec<String> = {
                    let mut s = hold(&self.held);
                    s.fired.retain(|f| keys.contains(f));
                    keys.into_iter().filter(|key| s.fired.insert(key.clone())).collect()
                };
                changed |= !fresh.is_empty();
                let fired = fleetd_bones::clock::Spent::of(|| nudge.fire(&fresh, &state, now, k.window_s, k.stop_after));
                if let Some(bytes) = fired.1.read {
                    ctx.note_read("nudge_fire", bytes);
                }
                if let Err(e) = fired.0 {
                    bad.push(e);
                }
                match (bad.is_empty(), changed) {
                    (false, _) => Outcome::Failed(bad.join("; ")),
                    (true, true) => Outcome::Changed,
                    (true, false) => Outcome::Unchanged,
                }
            }
        }
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        match &self.job {
            Job::Query(reader) => Some(reader(args)),
            _ => None,
        }
    }
}

/// What the composition binds.
pub struct Binds {
    pub names: Names,
    pub read: Read,
    pub waker: Option<Waker>,
    pub tell: Tell,
    pub lead: Lead,
    pub launch: Option<Launch>,
    pub alive: Option<Alive>,
    pub hold: Option<Hold>,
    pub worked: Option<Worked>,
    pub brought: Option<Brought>,
    pub helpers: Option<Helpers>,
    pub active_helpers: Option<HelperOwners>,
    pub lane_state: Option<LaneState>,
    pub passed_over: Option<PassedOver>,
    /// The task rows `fleet q lane-fill` counts freed work from (`resident::after::freed_line`); None: no line.
    pub freed: Option<super::Rows>,
    /// The landed changes a seat is owed to read; None: nobody is started to read.
    pub owed: Option<ReadingOwed>,
}

fn headless_last_touched(global: &Path, seat: &str) -> BTreeMap<String, String> {
    let state_root = global.join("fleetd-front");
    let Ok(snap) = pass_headless(global, &state_root) else {
        return BTreeMap::new();
    };
    snap.helpers(Some(seat))
        .into_iter()
        .filter_map(|h| h.age().map(|age| (h.row, age)))
        .collect()
}

pub fn mount(bones: &Bones, global: &Path, b: Binds) -> Result<(), String> {
    let root = bones.state_root().to_path_buf();
    let held: Arc<Mutex<Shared>> = Arc::default();
    let part = |job| Box::new(Part { job, held: Arc::clone(&held), root: root.clone() });
    let mount = |inputs, at_start, doc: &str, body: Box<dyn Body>| Mount { inputs, due_in: None, at_start, doc: doc.into(), body };
    let reader: crate::books::BookReader = {
        let (held, global, ledger, helpers, active_helpers, lane_state) = (
            Arc::clone(&held),
            global.to_path_buf(),
            Ledger::under(global),
            b.helpers.clone(),
            b.active_helpers.clone(),
            b.lane_state.clone(),
        );
        let freed = b.freed.clone();
        let held_helpers = b.active_helpers.clone();
        Arc::new(move |args: &[String]| match args.iter().position(|a| a == "--hours") {
            Some(i) => use_lines(&global, args.get(i + 1).map_or("", String::as_str), secs(std::time::SystemTime::now())),
            None if args.iter().any(|a| a == "--helpers") => {
                let _pass = PassScope::enter();
                let seats: Vec<String> = hold(&held).state.seats.keys().cloned().collect();
                let mut out = Vec::new();
                for seat in &seats {
                    let owners = match held_helpers.as_ref().and_then(|read| read(seat).ok()) {
                        Some(owners) => owners,
                        None => {
                            out.push(format!("  {seat:<20} living headless helpers did not read"));
                            continue;
                        }
                    };
                    let touched = headless_last_touched(&global, seat);
                    for (row, who) in owners {
                        out.push(format!("  {seat:<20} {who}  {row}, last touched {}", touched.get(row.as_str()).map(String::as_str).unwrap_or("UNKNOWN")));
                    }
                }
                out.sort();
                if out.is_empty() {
                    vec!["lane-fill: no living headless helper of any seat".into()]
                } else {
                    out
                }
            }
            None => {
                let _pass = PassScope::enter();
                let now = secs(std::time::SystemTime::now());
                let (state, samples, reading) = {
                    let s = hold(&held);
                    (s.state.clone(), s.samples.clone(), s.reading.clone())
                };
                let (mut counted, mut out) = (state.clone(), Vec::new());
                let mut hand_shown = BTreeSet::new();
                for (seat, row) in &state.seats {
                    let mut standing_ids = BTreeSet::new();
                    let query_rows: Vec<String> = row.rows.iter().chain(row.startable.iter().flatten()).cloned().collect();
                    let standing_res = ledger.standing_lanes_with_owners(seat, Some(&query_rows), helpers.as_ref(), active_helpers.as_ref(), lane_state.as_ref());
                    let running = ledger.started(seat);
                    if let Some(until) = ledger.hand_hold(seat, Some(row), &running, standing_res.as_ref().ok(), now) {
                        hand_shown.insert(seat.clone());
                        out.push(format!("  {seat:<20} {}", hand_hold_phrase(until)));
                    }
                    match standing_res {
                        Ok(standing) => {
                            if let Some(counted) = counted.seats.get_mut(seat) {
                                counted.queued_n = ledger.could_start(seat, row, &standing);
                            }
                            let mut seen = BTreeSet::new();
                            for id in row.rows.iter().chain(row.startable.iter().flatten()) {
                                if !seen.insert(id.as_str()) {
                                    continue;
                                }
                                if let Some(who) = standing.active.get(id) {
                                    standing_ids.insert(id.as_str());
                                    out.push(format!("  {seat:<20} waits: {who}, {id}"));
                                } else if let Some(lanes) = standing.blocking.get(id) {
                                    standing_ids.insert(id.as_str());
                                    if let Some(reason) = settle_hold_reason(&standing, id) {
                                        out.push(format!("  {seat:<20} waits: {reason}, {id}"));
                                    } else {
                                        let noun = if lanes.len() == 1 { "standing lane" } else { "standing lanes" };
                                        out.push(format!("  {seat:<20} waits: {noun} {}, {id}", lanes.join(", ")));
                                    }
                                }
                            }
                        }
                        Err(why) => out.push(format!("  {seat:<20} waits: standing lanes did not read ({why})")),
                    }
                    out.extend(ledger.waits(seat, row).into_iter()
                        .filter(|(id, ..)| !standing_ids.contains(id.as_str()))
                        .map(|(id, _, why, _)| format!("  {seat:<20} waits: {why}, {id}")));
                    if let Some(node) = row.far.as_ref() {
                        out.extend(row.rows.iter().filter_map(|id| ledger.far_told(seat, id).map(|at| {
                            format!("  {seat:<20} told on {node}, {}, {id}", fleetd_infra::time::age_m_hm(now - at))
                        })));
                    }
                }
                out.splice(0..0, counted.query());
                for (seat, sample) in &samples {
                    if !hand_shown.contains(seat) {
                        let free = sample["free"].as_i64().or_else(|| Some(sample["cap"].as_i64()? - sample["running"].as_i64()?));
                        if free.is_some_and(|n| n > 0) {
                            let running = ledger.started(seat);
                            if let Some(until) = ledger.hand_hold(seat, None, &running, None, now) {
                                out.push(format!("  {seat:<20} {}", hand_hold_phrase(until)));
                            }
                        }
                    }
                    if let Some(held_brief) = sample.get("brief_held").and_then(Value::as_array) {
                        let items: Vec<String> = held_brief
                            .iter()
                            .filter_map(|item| {
                                let id = item.get("id").and_then(Value::as_str)?;
                                let owed = item.get("owed_by").and_then(Value::as_str).filter(|s| !s.is_empty());
                                Some(match owed {
                                    Some(who) => format!("{id} (owed by {who})"),
                                    None => id.to_owned(),
                                })
                            })
                            .collect();
                        if !items.is_empty() {
                            out.push(format!("  {seat:<20} held for a brief: {}", items.join(", ")));
                        }
                    }
                }
                out.extend(reading.iter().map(|(seat, line)| format!("  {seat:<20} {line}")));
                if let Some(rows) = &freed {
                    let rules = super::offer::Rules::of_root(&global);
                    let because = |id: &str, task: &Map<String, Value>| {
                        if let Some(why) = rules.held_why(task, now) {
                            return why;
                        }
                        let owner = task.get("owner").and_then(Value::as_str).unwrap_or("");
                        let Some(sample) = samples.get(owner) else {
                            return if owner.is_empty() { "it has no owner".to_owned() } else { format!("the starter reads no seat {owner}") };
                        };
                        if let Some(owed) = sample.get("brief_held").and_then(Value::as_array).and_then(|arr| {
                            arr.iter()
                                .find(|it| it.get("id").and_then(Value::as_str) == Some(id))
                                .map(|it| it.get("owed_by").and_then(Value::as_str).unwrap_or(""))
                        }) {
                            return if owed.is_empty() {
                                "held for a brief".to_owned()
                            } else {
                                format!("held for a brief (owed by {owed})")
                            };
                        }
                        if sample["under"] != true {
                            let why = sample["why"].as_str().map_or_else(String::new, |why| format!(" ({why})"));
                            return format!("{owner} has no free helper place{why}");
                        }
                        if let Some(why) = drain_why(&global, owner, now) {
                            return format!("{owner} takes no new row: {why}");
                        }
                        let ids = [id.to_owned()];
                        let standing = match ledger.standing_lanes_with_owners(owner, Some(&ids), helpers.as_ref(), active_helpers.as_ref(), lane_state.as_ref()) {
                            Ok(standing) => standing,
                            Err(why) => return format!("standing lanes did not read ({why})"),
                        };
                        if let Some(who) = standing.active.get(id) {
                            return format!("{who} works it with no start stamp");
                        }
                        if let Some(lanes) = standing.blocking.get(id) {
                            return format!("it stands on lane {}", lanes.join(", "));
                        }
                        state.seats.get(owner).and_then(|seat| ledger.waits(owner, seat).into_iter().find(|w| w.0 == id)).map_or_else(
                            || format!("{owner} has a free place and has started no helper on it"),
                            |w| w.2,
                        )
                    };
                    out.push(match rows() {
                        Ok(rows) => super::after::freed_line(&rows, now, &because),
                        Err(why) => format!("freed work: UNKNOWN, the task rows did not read ({why})"),
                    });
                }
                out
            }
        })
    };
    crate::books::register(bones.state_root(), "lane-fill", &reader);
    bones.project("lane-fill", 8, mount(Vec::new(), false, "seats under their lane budget with owned rows queued [--hours N: each seat's helpers of its width]", part(Job::Query(reader))))?;
    let nudge = Arc::new(Nudge { ledger: Ledger::under(global), waker: b.waker, tell: b.tell, lead: b.lead, launch: b.launch, alive: b.alive, hold: b.hold, worked: b.worked, brought: b.brought, helpers: b.helpers, active_helpers: b.active_helpers, lane_state: b.lane_state, passed_over: b.passed_over });
    bones.mount(SUB, mount(vec![Input::Job(TICK.into())], false, "each seat a window past its last nudge, typed or posted once",
        part(Job::Nudge(nudge, b.owed))))?;
    bones.mount(TICK, mount(vec![Input::Event(super::after::FREED.into())], true, "each named vendor-CLI seat's lane budget, running lanes and queued rows",
        part(Job::Tick(b.names, b.read))))
}

#[cfg(all(test, target_os = "linux"))]
mod ledger_cache_tests {
    use super::*;

    /// danger: reached-people: the hub's plan-lead-tick stalled when ran_on re-read every settled ledger doc uncached (tens of MB and seconds of JSON parsing per tick).
    #[test]
    fn the_ledger_answers_rows_written_and_a_row_written_after_the_read() {
        let root = std::env::temp_dir().join(format!("g5-lanefill-doccache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ledger = Ledger::under(&root);
        let seats = ["seat-a", "seat-b", "seat-c", "seat-d"];
        let mut tried = Map::new();
        for k in 0..8usize {
            tried.insert(format!("task/{k}"), json!({"at": 1_798_000_000.0 + k as f64, "rev": format!("rev-{k:04}")}));
        }
        let mut doc = Map::new();
        doc.insert("tried".into(), Value::Object(tried));
        for seat in seats {
            ledger.try_write(seat, &doc).unwrap();
        }

        // A row written before the read answers for every seat; a row never written answers none.
        for seat in seats {
            assert!(ledger.ran_on(seat, "task/3").is_some());
            assert!(ledger.ran_on(seat, "task/99").is_none());
        }

        // A row written after the read answers at once.
        doc.insert("started".into(), json!({"row": "task/999", "at": 1_798_001_000.0, "handle": "h1", "rev": "r1"}));
        ledger.try_write("seat-a", &doc).unwrap();
        assert_eq!(ledger.ran_on("seat-a", "task/999"), Some(f64::INFINITY));
        assert!(ledger.ran_on("seat-b", "task/999").is_none(), "a row written for one seat answers only that seat");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: stuck: a single `lane-fill-nudge` pass previously called `active_helpers`, `helpers`, and
    /// `lane_state` separately inside `refill`, `lane_left`, and `fire` without sharing results across the
    /// tick, multiplying helper-dir scans and git spawns by 3-5x per call.
    #[test]
    fn nudge_pass_shares_helpers_grants_and_lane_tips_across_refill_lane_left_and_fire() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let root = std::env::temp_dir().join(format!("g5-lanefill-passshare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("chat")).unwrap();
        let now = crate::clock::now();
        std::fs::write(
            root.join("chat/.claims.json"),
            json!({
                "worktree:/tmp/repo/.git:seat-lane-101": {
                    "holder": "seat-a",
                    "repo": "/tmp/repo/.git",
                    "task": "task/101",
                    "exp_wall": now + 3600.0,
                    "ts": crate::clock::iso(now - 60.0),
                }
            })
            .to_string(),
        )
        .unwrap();
        let ledger = Ledger::under(&root);
        let mut ldoc = Map::new();
        ldoc.insert("filled_at".into(), json!(now));
        ldoc.insert("told".into(), json!({"at": now - 10_000.0, "running": 0}));
        ledger.try_write("seat-a", &ldoc).unwrap();

        let active_calls = Arc::new(AtomicUsize::new(0));
        let helpers_calls = Arc::new(AtomicUsize::new(0));
        let tip_calls = Arc::new(AtomicUsize::new(0));
        let launch_calls = Arc::new(AtomicUsize::new(0));
        let (ac, hc, tc, lc) = (
            Arc::clone(&active_calls),
            Arc::clone(&helpers_calls),
            Arc::clone(&tip_calls),
            Arc::clone(&launch_calls),
        );
        let nudge = Nudge {
            ledger,
            waker: None,
            tell: Arc::new(|_, _, _| Ok(())),
            lead: Arc::new(|_| Ok(None)),
            launch: Some(Arc::new(move |_, _, _| {
                lc.fetch_add(1, Ordering::SeqCst);
                Err(NO_LANE.to_owned())
            })),
            alive: Some(Arc::new(|_| false)),
            hold: Some(Arc::new(|_, _| Ok(None))),
            worked: Some(Arc::new(|_, _, _| Ok(false))),
            brought: Some(Arc::new(|_, _, _| Ok(Some(false)))),
            helpers: Some(Arc::new(move |_| {
                hc.fetch_add(1, Ordering::SeqCst);
                Ok(BTreeSet::new())
            })),
            active_helpers: Some(Arc::new(move |_| {
                ac.fetch_add(1, Ordering::SeqCst);
                Ok(BTreeMap::new())
            })),
            lane_state: Some(Arc::new(move |_, _| {
                tc.fetch_add(1, Ordering::SeqCst);
                Ok(Some(LaneTip {
                    sha: "a".repeat(40),
                    on_main: false,
                    ahead: 1,
                    own_commit: true,
                    commit_ts: Some(now - 60.0),
                }))
            })),
            passed_over: None,
        };
        let mut state = LaneFillState::default();
        state.apply(
            now,
            &json!({
                "seat": "seat-a",
                "cap": 4,
                "running": 0,
                "alive": 0,
                "free": 4,
                "queued": true,
                "under": true,
                "rows": ["task/101", "task/102"],
                "startable": ["task/101", "task/102"],
                "revs": {"task/101": "r1", "task/102": "r2"},
                "headless_helpers": true,
                "headless_per_look": 4,
                "headless_fail_stop": 3,
                "answer_s": 60.0,
                "why": null,
            }),
        );

        let _pass = PassScope::enter();
        assert_eq!(nudge.refill(&state, now, 60.0, 300.0), Ok(()));
        assert_eq!(nudge.lane_left(&state, now, 300.0), Ok(()));
        let (keys, _) = nudge.due(&state, now, 60.0);
        assert!(!keys.is_empty(), "expected fire() key to be due");
        assert_eq!(nudge.fire(&keys, &state, now, 60.0, 3), Ok(()));
        drop(_pass);
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(launch_calls.load(Ordering::SeqCst), 2, "both refill and fire must exercise start()");
        assert_eq!(active_calls.load(Ordering::SeqCst), 1, "active_helpers must run once across refill+fire");
        assert_eq!(helpers_calls.load(Ordering::SeqCst), 1, "helpers must run once across refill+lane_left+fire");
        assert_eq!(tip_calls.load(Ordering::SeqCst), 1, "lane_state must run once across refill+lane_left+fire");
    }

    /// danger: reached-people: the hub's lane-spawn tick stalled when AGY child heads were re-read uncached (~5.6 MB/tick).
    #[test]
    fn the_agy_census_answers_the_children_it_names_and_a_rewritten_head_answers_the_new_row() {
        let root = std::env::temp_dir().join(format!("g5-lanefill-agyhead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let brain = root.join(".gemini/antigravity-cli/brain");
        let parent_id = "11111111-1111-1111-1111-111111111111";
        let parent_dir = brain.join(parent_id);
        let parent_tx = parent_dir.join(".system_generated/logs/transcript.jsonl");
        std::fs::create_dir_all(parent_tx.parent().unwrap()).unwrap();
        std::fs::create_dir_all(parent_dir.join(".system_generated/subagents")).unwrap();
        std::fs::create_dir_all(root.join(".state")).unwrap();

        let mut parent_lines = String::new();
        let pad = "p".repeat(100 * 1024);
        let mut child0_base = String::new();
        for i in 0..8usize {
            let cid = format!("22222222-2222-2222-2222-{i:012}");
            let envelope = json!({"conversationId": cid});
            let spawn = json!({
                "type": "GENERIC",
                "content": format!("Created the following subagent:\n{envelope}")
            });
            parent_lines.push_str(&format!("{spawn}\n"));
            let child_tx = brain.join(&cid).join(".system_generated/logs/transcript.jsonl");
            std::fs::create_dir_all(child_tx.parent().unwrap()).unwrap();
            let brief = json!({
                "type": "USER_INPUT",
                "content": format!("Work on task/{} {pad}", 30000 + i),
            });
            let active = json!({"type": "TOOL_CALL", "content": "working"});
            let body = format!("{brief}\n{active}\n");
            if i == 0 {
                child0_base = body.clone();
            }
            std::fs::write(&child_tx, &body).unwrap();
        }
        std::fs::write(&parent_tx, &parent_lines).unwrap();
        let now = crate::clock::now();
        std::fs::write(
            root.join(".state/stopguard-slots-seat-agy.json"),
            json!({"v": 1, "seat": "seat-agy", "at": now, "subagents": {"transcript_path": parent_tx}}).to_string(),
        )
        .unwrap();

        let cold = crate::lane_census::living_in_app_helper_rows(&root, "seat-agy", now + 10.0, None).unwrap();
        assert_eq!(cold.len(), 8);
        for _ in 0..3 {
            let warm = crate::lane_census::living_in_app_helper_rows(&root, "seat-agy", now + 10.0, None).unwrap();
            assert_eq!(warm.len(), 8, "an unmoved estate answers the same rows");
        }

        // Appending a new line to an active child does not lose the row.
        let cid0 = "22222222-2222-2222-2222-000000000000";
        let child0 = brain.join(cid0).join(".system_generated/logs/transcript.jsonl");
        let appended = format!("{child0_base}{}\n", json!({"type": "TOOL_CALL", "content": "step 2"}));
        std::fs::write(&child0, &appended).unwrap();
        let after_append = crate::lane_census::living_in_app_helper_rows(&root, "seat-agy", now + 10.0, None).unwrap();
        assert!(after_append.contains("task/30000"));

        // Rewriting byte 0 with a new brief answers the new row and not the old.
        let brief_new = json!({"type": "USER_INPUT", "content": "Work on task/39999"});
        let active = json!({"type": "TOOL_CALL", "content": "working"});
        std::fs::write(&child0, format!("{brief_new}\n{active}\n")).unwrap();
        let after_rewrite = crate::lane_census::living_in_app_helper_rows(&root, "seat-agy", now + 10.0, None).unwrap();
        assert!(after_rewrite.contains("task/39999"), "a rewritten head must answer the new row: {after_rewrite:?}");
        assert!(!after_rewrite.contains("task/30000"));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: stuck: plan-lead-tick and lane-fill-nudge call active_helper_owners_for_seat_with_census across
    /// every seat; without sharing HeadlessSnapshot and spawnreserve::takes inside a PassScope, each seat re-walks
    /// headless panes twice and spawnreserve once (62 pane walks per plan-lead-tick).
    #[cfg(target_os = "linux")]
    #[test]
    fn pass_scope_shares_headless_snapshot_and_spawn_takes_across_seats() {
        let root = std::env::temp_dir().join(format!("g5lf-pass-headless-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join("fleetd-front");
        let panes = state.join("panes");
        let hooks = root.join(".state/hooks");
        let takes_path = fleetd_infra::spawnreserve::path(&hooks);
        std::fs::create_dir_all(&panes).unwrap();
        std::fs::create_dir_all(takes_path.parent().unwrap()).unwrap();
        std::fs::write(
            root.join("settings.json"),
            json!({"seats.headless_state_root": state.to_string_lossy()}).to_string(),
        )
        .unwrap();

        let self_pid = i64::from(std::process::id());
        let self_start = fleetd_infra::proc::process_starttime(std::process::id()).unwrap();
        for i in 0..20usize {
            let log = panes.join(format!("pane_live_{i:02}.log"));
            std::fs::write(&log, b"").unwrap();
            std::fs::write(
                panes.join(format!("pane_live_{i:02}.json")),
                json!({
                    "handle": format!("pane_live_{i:02}"),
                    "title": format!("seat-{i:02} helper task/{}", 50000 + i),
                    "cwd": root.join(format!("room-{i:02}")).to_string_lossy(),
                    "pid": self_pid,
                    "start": self_start,
                    "log": log.to_string_lossy(),
                })
                .to_string(),
            )
            .unwrap();
        }
        let now = crate::clock::now();
        let mut takes_map = Map::new();
        for i in 0..10usize {
            takes_map.insert(
                format!("tok_{i:02}"),
                json!({
                    "at": now,
                    "session": Value::Null,
                    "seat": format!("seat-{i:02}"),
                    "root": Value::Null,
                    "rows": [format!("task/{}", 60000 + i)],
                    "kind": "lane-fill",
                }),
            );
        }
        std::fs::write(
            &takes_path,
            json!({"version": fleetd_infra::spawnreserve::VERSION, "takes": takes_map}).to_string(),
        )
        .unwrap();

        PASS_HEADLESS_READS.with(|c| c.set(0));
        PASS_SPAWN_TAKES_READS.with(|c| c.set(0));
        // Control outside PassScope: each call walks headless panes and reads spawnreserve takes.
        for seat in ["seat-00", "seat-01"] {
            let uncached = active_helper_owners_for_seat_with_census(&root, &state, seat, now, None, None).unwrap();
            assert!(uncached.contains_key("task/50000"));
            assert!(uncached.contains_key("task/60000"));
        }
        assert_eq!(
            PASS_HEADLESS_READS.with(|c| c.get()),
            2,
            "without PassScope, 2 seats must execute 2 headless snapshot walks"
        );
        assert_eq!(
            PASS_SPAWN_TAKES_READS.with(|c| c.get()),
            2,
            "without PassScope, 2 seats must execute 2 spawnreserve reads"
        );

        PASS_HEADLESS_READS.with(|c| c.set(0));
        PASS_SPAWN_TAKES_READS.with(|c| c.set(0));
        {
            let _scope = PassScope::enter();
            for i in 0..20usize {
                let seat = format!("seat-{i:02}");
                let got = active_helper_owners_for_seat_with_census(&root, &state, &seat, now, None, None).unwrap();
                assert!(got.contains_key(&format!("task/{}", 50000 + i)), "missing own helper row for {seat}: {got:?}");
                assert!(got.contains_key(&format!("task/{}", 60000 + (i % 10))), "missing spawnreserve row for {seat}: {got:?}");
            }
            assert_eq!(
                PASS_HEADLESS_READS.with(|c| c.get()),
                1,
                "20 seats inside one PassScope must walk headless panes once, not per seat"
            );
            assert_eq!(
                PASS_SPAWN_TAKES_READS.with(|c| c.get()),
                1,
                "20 seats inside one PassScope must read spawnreserve takes once, not per seat"
            );
            // Invalidation after a launch must re-read freshly added panes immediately.
            let log_new = panes.join("pane_live_new.log");
            std::fs::write(&log_new, b"").unwrap();
            std::fs::write(
                panes.join("pane_live_new.json"),
                json!({
                    "handle": "pane_live_new",
                    "title": "seat-00 helper task/59999",
                    "cwd": root.join("room-new").to_string_lossy(),
                    "pid": self_pid,
                    "start": self_start,
                    "log": log_new.to_string_lossy(),
                })
                .to_string(),
            )
            .unwrap();
            invalidate_pass_seat("seat-00");
            let after = active_helper_owners_for_seat_with_census(&root, &state, "seat-00", now, None, None).unwrap();
            assert!(after.contains_key("task/59999"), "invalidate_pass_seat must refresh headless snapshot: {after:?}");
            assert_eq!(
                PASS_HEADLESS_READS.with(|c| c.get()),
                2,
                "invalidate_pass_seat must trigger exactly 1 headless snapshot refresh walk"
            );
            assert_eq!(
                PASS_SPAWN_TAKES_READS.with(|c| c.get()),
                2,
                "invalidate_pass_seat must trigger exactly 1 spawnreserve refresh read"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: stuck: `standing_lanes_with_owners` called both `active_helpers` and `helpers`, running
    /// `living_in_app_helper_rows` / `claude_census` twice per Claude seat on every `lane-fill-nudge` tick.
    #[test]
    fn standing_lanes_reuses_seat_living_helper_rows_inside_pass_scope() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-lanefill-inapp-share-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join("fleetd-front");
        let sub_dir = root.join("proj/sess-1/subagents");
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::create_dir_all(root.join("chat")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(root.join("chat/.claims.json"), "{}").unwrap();
        let tx = root.join("proj/sess-1.jsonl");
        std::fs::write(&tx, b"").unwrap();
        let now = crate::clock::now();
        std::fs::write(
            root.join(".state/stopguard-slots-seat-c.json"),
            json!({
                "v": 1,
                "seat": "seat-c",
                "at": now,
                "subagents": {"session_id": "sess-1", "transcript_path": tx.to_string_lossy()}
            })
            .to_string(),
        )
        .unwrap();

        let census_calls = Arc::new(AtomicUsize::new(0));
        let cc = Arc::clone(&census_calls);
        let claude_census: Arc<fleetd_seats::helperdoor::SubagentCensus> = Arc::new(Arc::new(move |_dir: &Path| {
            cc.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }));
        let (r1, s1, c1) = (root.clone(), state.clone(), Arc::clone(&claude_census));
        let helpers: Helpers = Arc::new(move |seat: &str| {
            seat_living_helper_rows(&r1, &s1, seat, now, Some(c1.as_ref()))
        });
        let (r2, s2, c2) = (root.clone(), state.clone(), Arc::clone(&claude_census));
        let active_helpers: HelperOwners = Arc::new(move |seat: &str| {
            active_helper_owners_for_seat_with_census(&r2, &s2, seat, now, None, Some(c2.as_ref()))
        });

        let ledger = Ledger::under(&root);
        let _pass = PassScope::enter();
        let _ = ledger
            .standing_lanes_with_owners("seat-c", None, Some(&helpers), Some(&active_helpers), None)
            .unwrap();
        assert_eq!(
            census_calls.load(Ordering::SeqCst),
            1,
            "active_helpers + helpers inside one PassScope must call claude_census only once"
        );
        invalidate_pass_seat("seat-c");
        let _ = ledger
            .standing_lanes_with_owners("seat-c", None, Some(&helpers), Some(&active_helpers), None)
            .unwrap();
        assert_eq!(
            census_calls.load(Ordering::SeqCst),
            2,
            "invalidate_pass_seat must clear cached in-app helper rows"
        );
        drop(_pass);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod lane_tip_git_tests {
    // danger: stuck: every held lane is asked on every pass, and a program per question starved the machine of starts.
    #[test]
    fn a_lane_that_has_not_moved_starts_no_git() {
        let dir = std::env::temp_dir().join(format!("g5lf-kept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |at: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(at).args(["-c", "user.email=t@t", "-c", "user.name=t"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&dir, &["init", "-b", "main"]);
        git(&dir, &["commit", "--allow-empty", "-m", "one"]);
        git(&dir, &["checkout", "-b", "lane/kept"]);
        git(&dir, &["commit", "--allow-empty", "-m", "two"]);
        // goal/12: the live checkout's shape — `extensions.worktreeConfig`, a linked sparse worktree, packed
        // refs and a config fat with `branch.*` keys — must still answer from the repository's files.
        git(&dir, &["checkout", "main"]);
        git(&dir, &["config", "extensions.worktreeConfig", "true"]);
        let mut bulk = String::new();
        for i in 0..400 {
            bulk.push_str(&format!("[branch \"lane/bulk-{i}\"]\n\tfabLeaseHolder = seat-x\n\tfabLeaseId = {i:08x}\n"));
        }
        let cfg = dir.join(".git/config");
        std::fs::write(&cfg, std::fs::read_to_string(&cfg).unwrap() + &bulk).unwrap();
        let wt = dir.join("room-wt");
        git(&dir, &["worktree", "add", "-b", "lane/room", wt.to_str().unwrap(), "main"]);
        git(&wt, &["config", "--worktree", "core.sparseCheckout", "true"]);
        git(&dir, &["pack-refs", "--all"]);
        git(&dir, &["checkout", "lane/kept"]);

        let repo = format!("{}/.git", dir.display());
        let first = super::lane_tip(&repo, "kept", None).unwrap().unwrap();
        let before = crate::git::thread_git_execs();
        let again = super::lane_tip(&repo, "kept", None).unwrap().unwrap();
        assert_eq!(crate::git::thread_git_execs() - before, 0, "a second look at an unmoved lane started git");
        assert_eq!(format!("{first:?}"), format!("{again:?}"));
        assert!(!again.on_main && again.ahead == 1 && again.commit_ts.is_some(), "{again:?}");

        let wt_repo = format!("{}/.git", wt.display());
        super::lane_tip(&wt_repo, "room", None).unwrap();
        let before = crate::git::thread_git_execs();
        super::lane_tip(&wt_repo, "room", None).unwrap();
        assert_eq!(crate::git::thread_git_execs() - before, 0, "a linked worktree's unmoved lane spawned git");

        git(&dir, &["commit", "--allow-empty", "-m", "three"]);
        assert_eq!(super::lane_tip(&repo, "kept", None).unwrap().unwrap().ahead, 2, "a moved ref is read again");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod comment_wakes_look_tests {
    use serde_json::json;

    // danger: reached-people: a resting starter that ignores an owner's or lead's comment never picks the work up, so the owner's word goes unanswered and the row stalls.
    #[test]
    fn a_new_comment_by_owner_lead_or_row_owner_wakes_a_resting_starter() {
        let dir = std::env::temp_dir().join(format!("g5lf-wake-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo-alpha");
        std::fs::create_dir_all(&repo).unwrap();
        let p = repo.to_string_lossy().to_string();
        std::fs::write(dir.join("settings.json"), json!({"chat.owner_names": ["Boss"]}).to_string()).unwrap();
        std::fs::write(dir.join("registry.json"), json!({"version": 1, "projects": {"alpha": {"name": "alpha", "path": p}}}).to_string()).unwrap();
        std::fs::write(dir.join("registry-authored.json"), json!({"projects": {"alpha": {"path": p, "team": {"v": 1, "members": [{"seat": "alpha-lead", "family": "claude", "role": "lead"}], "shares": {"claude": 100}}}}}).to_string()).unwrap();
        // (by, at, must wake): owner, project lead and the row's own owner wake; a third agent, `fleetd`, or a
        // comment written before the rest does not.
        for (by, at, wakes) in [("Boss", 1500.0, true), ("alpha-lead", 1500.0, true), ("seat-a", 1500.0, true),
                                ("random-peer", 1500.0, false), ("fleetd", 1500.0, false), ("Boss", 500.0, false)] {
            let row = json!({"id": "task/9999", "owner": "seat-a", "project": "alpha", "comments": [{"by": by, "at": at, "text": "note"}]});
            assert_eq!(super::comment_wakes_look(&dir, &dir, row.as_object().unwrap(), 1000.0), wakes, "{by} at {at}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod room_kept_tests {
    // danger: lost-data: a room with unsaved work is taken for clean
    #[test]
    fn a_kept_clean_answer_never_hides_work_from_a_hand_over() {
        let dir = std::env::temp_dir().join(format!("g5lf-room-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&dir).args(["-c", "user.email=t@t", "-c", "user.name=t"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-b", "main"]);
        git(&["commit", "--allow-empty", "-m", "one"]);
        assert!(super::room_is_clean(&dir).unwrap());
        // goal/12: the periodic standing-lane reads get the kept answer — no git while the stat key stands.
        let before = crate::git::thread_git_execs();
        assert!(super::room_is_clean(&dir).unwrap());
        assert_eq!(crate::git::thread_git_execs() - before, 0, "an unmoved room started git again");
        assert_eq!(fleetd_seats::duty::room_changed_at_kept(&dir).unwrap(), None);
        // A new file moves neither the index nor HEAD.
        std::fs::write(dir.join("new"), "unsaved").unwrap();
        assert!(fleetd_seats::duty::room_changed_at_kept(&dir).unwrap().is_some(), "the next helper was given a room with work as a clean one");
        assert!(!fleetd_infra::roomstatus::fresh(|| super::room_is_clean(&dir)).unwrap(), "asked at a hand-over, the kept answer was used");
        std::fs::remove_file(dir.join("new")).unwrap();
        assert!(fleetd_infra::roomstatus::fresh(|| super::room_is_clean(&dir)).unwrap());
        std::fs::write(dir.join("staged"), "unsaved").unwrap();
        git(&["add", "staged"]);
        let before = crate::git::thread_git_execs();
        assert!(!super::room_is_clean(&dir).unwrap(), "the index moved and the kept answer stood");
        assert_eq!(crate::git::thread_git_execs() - before, 1, "the moved index was not asked again");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
