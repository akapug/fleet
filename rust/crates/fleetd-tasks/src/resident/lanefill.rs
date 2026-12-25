//!   tick `lane-fill`              every `bones.lanefill.look_s`, one `seat.lanefill` event per named seat (`Binds.names`:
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
//! look one per free lane that has a ready row, at most `lanefill.headless_per_look` (4), its own live helpers counted as
//! running, and none while [`Hold`] answers. [`Nudge::refill`] goes on at the next look with no telling between. The ledger
//! holds one entry per ROW a helper was started on, written before the launch, so neither a telling, a changed queue nor a
//! restart starts a second helper on a row. A row is started once until somebody other than the seat changes it or its
//! state moves ([`row_rev`]: the seat's own comment is no change), unless its helper left a commit or a job ([`Worked`]);
//! `fleet q lane-fill` names each row that waits so and why. And `lanefill.headless_fail_stop`
//! helpers in a row that moved nothing end the refilling: the seat is back to its tellings, and each due Start tries one
//! helper until one gets somewhere. At 1 a look, one helper runs at a time, as before.
//!
//! A ROW RESTS after [`REST_KEY`] starts in a row that brought nothing to main ([`Brought`]), a commit on a lane or a job
//! aside, until its revision is one somebody other than the seat made; its lead is told once. 0 turns it off.

use super::{secs, values, Tell};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::lane_passes::{lanefill_decide, lanefill_stopped_line, LaneFillDecision, LaneFillRow, LaneFillState};
use fleetd_bones::{lanecap_sample, Bones};
use fleetd_infra::filecache::FileStamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const LEDGER_DOC_CACHE_MAX: usize = 256;

type LedgerDocEntry = (FileStamp, Arc<Map<String, Value>>, u64);

#[derive(Default)]
struct LedgerDocCache {
    tick: u64,
    entries: HashMap<PathBuf, LedgerDocEntry>,
}

static LEDGER_DOC_CACHE: OnceLock<Mutex<LedgerDocCache>> = OnceLock::new();

fn ledger_doc_cache() -> &'static Mutex<LedgerDocCache> {
    LEDGER_DOC_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new("tasks.lanefill.ledger_docs", "lanefill.rs:LEDGER_DOC_CACHE", "stamp-keyed lanefill seat ledger cache")
                .bound(LEDGER_DOC_CACHE_MAX);
            let Some(held) = LEDGER_DOC_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.entries.len()))])
        });
        Mutex::new(LedgerDocCache::default())
    })
}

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
/// How many starts in a row on one row may bring nothing to main before the row rests.
pub const REST_KEY: &str = "lanefill.rest_after_empty";
const LANE_LEFT_KEPT: usize = 64;
const LANE_LEFT_TIPS: usize = 8;

pub type Names = Arc<dyn Fn(&[String]) -> Vec<String> + Send + Sync>;
pub type Read = Arc<dyn Fn(&str, f64) -> Value + Send + Sync>;
pub type Waker = Arc<dyn Fn(&str, &[String], Option<i64>) -> Result<(String, String), String> + Send + Sync>;
pub type Lead = Arc<dyn Fn(&str) -> Result<Option<String>, String> + Send + Sync>;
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

/// Whether a commit naming the row reached main since the helper started on it at that instant. Err names what did not read.
pub type Brought = Arc<dyn Fn(&str, &str, f64) -> Result<bool, String> + Send + Sync>;

pub type Helpers = Arc<dyn Fn(&str) -> Result<BTreeSet<String>, String> + Send + Sync>;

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
}

/// Setting key for the settle window a landed standing lane still holds its row (`shipped_fleet.json` default 900 s;
/// live estates configure 3600 s).
const MOVE_SETTLE_KEY: &str = "runnext.move_settle_s";
const MOVE_SETTLE_DEFAULT_S: f64 = 900.0;

fn move_settle_s(global: &Path) -> f64 {
    super::values_arc(global)
        .get(MOVE_SETTLE_KEY)
        .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok())))
        .filter(|n| n.is_finite())
        .unwrap_or(MOVE_SETTLE_DEFAULT_S)
        .max(0.0)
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

    fn tip(&mut self, repo: &str, lane: &str, lane_state: Option<&LaneState>) -> Result<Option<&LaneTip>, String> {
        let key = (repo.to_owned(), lane.to_owned());
        let entry = self.tips.entry(key).or_insert_with(|| match lane_state {
            Some(read) => read(repo, lane),
            None => lane_tip(repo, lane),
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
    let duty = fleetd_seats::duty::SeatsDuty::new(global, state_root, None);
    let mut rows = fleetd_seats::duty::headless_helper_rows(&duty, seat)?;
    let in_app = if state_root != global.join("fleetd-front") && state_root.join("seats").is_dir() {
        crate::lane_census::living_in_app_helper_rows_in(
            global,
            Some(state_root),
            seat,
            now,
            claude_census,
            &fleetd_seats::lifecycle::RealStat::at(Path::new("/proc")),
        )?
    } else {
        crate::lane_census::living_in_app_helper_rows(global, seat, now, claude_census)?
    };
    rows.extend(in_app);
    Ok(rows)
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

/// The landed commit SHA on main from `doc.rows` for `asked_tip`, when present and not taken out.
fn row_commit(doc: &crate::workgc::LandDoc, asked_tip: &str) -> Option<String> {
    let row = doc.rows.get(asked_tip)?;
    if !row.get("out").is_none_or(Value::is_null) {
        return None;
    }
    row.get("commit").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// The landing timestamp (unix seconds) from `doc.rows` for `asked_tip`, checking `at` then `asked_at_ms`.
fn row_land_ts(doc: &crate::workgc::LandDoc, asked_tip: &str) -> Option<f64> {
    let row = doc.rows.get(asked_tip)?;
    if !row.get("out").is_none_or(Value::is_null) {
        return None;
    }
    row.get("at")
        .and_then(fleetd_bones::seat_passes::parse_ts_epoch)
        .or_else(|| {
            row.get("asked_at_ms")
                .and_then(|v| v.as_f64().or_else(|| v.as_i64().map(|n| n as f64)))
                .filter(|ms| ms.is_finite())
                .map(|ms| ms / 1000.0)
        })
        .filter(|ts| ts.is_finite())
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
        if !row.get("out").is_none_or(Value::is_null) {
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

fn landed_sha_for_tip(lane: &str, tip: &LaneTip, doc: &crate::workgc::LandDoc) -> Option<LandedProof> {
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
                if !row.get("out").is_none_or(Value::is_null) {
                    return None;
                }
                let at = row.get("at").and_then(Value::as_str).unwrap_or("");
                let ts = row_land_ts(doc, t);
                let sha = row.get("commit").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(t.as_str()).to_owned();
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
    tip.own_commit.then(|| LandedProof { sha: tip.sha.clone(), land_ts: tip.commit_ts })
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
    let Ok(Some(tip)) = cache.tip(repo, lane, lane_state) else {
        return GrantStatus::Blocked;
    };
    let tip = tip.clone();
    if !tip.on_main {
        return GrantStatus::Blocked;
    }
    let doc = cache.land_doc(global);
    let Some(proof) = landed_sha_for_tip(lane, &tip, &doc) else {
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
    cache: &mut StandingLaneCache,
) -> Option<String> {
    match grant_landed_status(global, now, task_id, lane, holder, repo, explicit_room, helpers, lane_state, cache) {
        GrantStatus::Released(sha) => Some(sha),
        GrantStatus::Settling { .. } | GrantStatus::Blocked => None,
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
            let entry = IndexedGrant { lane: lane.to_owned(), holder, repo, room, end };
            for id in ids {
                by_task.entry(id).or_default().push(entry.clone());
            }
        }
        Self { by_task }
    }
}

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
                Err(_) => blocking.push(("living helpers did not read".to_owned(), holder.to_owned())),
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
        if grant_landed_sha(global, now, task_id, lane, holder, repo, grant_room(grant), None, None, cache).is_some() {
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
                Err(_) => blocking.push(("living helpers did not read".to_owned(), holder.to_owned())),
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
    const STAMPS: [&str; 13] = ["at", "ts", "last_updated", "native_revision", "read_root", "ev", "by", "rev", "note", "touched", "history", "comments", "comment_archives"];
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
        Ok(Knobs {
            enabled,
            answer_looks: int("bones.lanefill.answer_looks", 1, 0, 100)? as f64,
            look_s: int("bones.lanefill.look_s", 300, 60, 3600)? as f64,
            window_s: int("bones.lanefill.window_s", 1200, 300, 21600)? as f64,
            stop_after: int("bones.lanefill.stop_after_unchanged", 2, 0, 100)? as u64,
            families,
            lane_left_tell_s: int("lanefill.lane_left_tell_s", 600, 0, 604800)? as f64,
        })
    }
}

pub fn line(rows: &[String], queued: usize, cap: Option<i64>) -> String {
    let budget = cap.filter(|c| *c != 0).map_or_else(String::new, |c| format!(" ({c})"));
    let them = if queued > rows.len() { format!("these {}", rows.len()) } else { "them".to_owned() };
    format!("[fleet] you are running under your lane budget{budget} and {} owned row(s) are queued. Start {them} as PARALLEL \
        subagents now, one lane each, instead of one at a time: {}.", queued.max(rows.len()), rows.join(", "))
}

fn slug(s: &str) -> String {
    let out: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' }).collect();
    let out: String = out.trim_matches('-').to_lowercase().chars().take(60).collect();
    if out.is_empty() { "default".into() } else { out }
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
    let mut state = LaneFillState::default();
    state.apply(0.0, sample);
    let Some(row) = state.seats.get(seat) else { return said("no row it holds can start now") };
    let ledger = Ledger::under(global);
    let ready = row.startable.as_ref().unwrap_or(&row.rows);
    let standing = ledger.standing_lanes_checked(seat, Some(ready), None, None)
        .map_err(|why| format!("standing lanes did not read ({why})"))?;
    let fresh = ledger.fresh(seat, ready, row, &ledger.started(seat), &standing.blocking);
    if fresh.is_empty() {
        if ready.is_empty() {
            return said("no ready row it holds says what done is");
        }
        let held: Vec<String> = ready.iter()
            .filter_map(|id| standing.blocking.get(id).map(|lanes| format!("{id} on lane {}", lanes.join(", "))))
            .collect();
        if !held.is_empty() {
            return said(&format!("each ready row it holds has a helper, a standing lane ({}), or stands as its last one left it", held.join("; ")));
        }
        return said("each ready row it holds has a helper or stands as its last one left it");
    }
    Ok(fresh)
}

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
        self.dir.join(format!("{}.json", slug(seat)))
    }

    fn doc_cached(&self, seat: &str) -> Arc<Map<String, Value>> {
        let path = self.path(seat);
        let Some(stamp) = FileStamp::of_file(&path) else {
            if let Ok(mut guard) = ledger_doc_cache().lock() {
                guard.entries.remove(&path);
            }
            return Arc::default();
        };
        let settled = stamp.settled();
        if settled {
            if let Ok(mut guard) = ledger_doc_cache().lock() {
                if guard.entries.get(&path).is_some_and(|(s, _, _)| *s == stamp) {
                    guard.tick = guard.tick.wrapping_add(1);
                    let tick = guard.tick;
                    if let Some(entry) = guard.entries.get_mut(&path) {
                        entry.2 = tick;
                        return Arc::clone(&entry.1);
                    }
                }
            }
        }
        let map: Map<String, Value> = fleetd_infra::fs::read_regular(&path)
            .ok()
            .and_then(|b| fleetd_infra::json::decode(&b).ok())
            .unwrap_or_default();
        let arc = Arc::new(map);
        if settled && FileStamp::of_file(&path) == Some(stamp) {
            if let Ok(mut guard) = ledger_doc_cache().lock() {
                if !guard.entries.contains_key(&path) && guard.entries.len() >= LEDGER_DOC_CACHE_MAX {
                    if let Some(oldest) = guard.entries.iter().min_by_key(|(_, (_, _, t))| *t).map(|(k, _)| k.clone()) {
                        guard.entries.remove(&oldest);
                    }
                }
                guard.tick = guard.tick.wrapping_add(1);
                let tick = guard.tick;
                guard.entries.insert(path, (stamp, Arc::clone(&arc), tick));
            }
        }
        arc
    }

    fn doc(&self, seat: &str) -> Map<String, Value> {
        (*self.doc_cached(seat)).clone()
    }

    fn write(&self, seat: &str, doc: &Map<String, Value>) {
        let _ = self.try_write(seat, doc);
    }

    fn try_write(&self, seat: &str, doc: &Map<String, Value>) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let path = self.path(seat);
        let bytes = Value::Object(doc.clone()).to_string();
        let res = fleetd_infra::fs::replace_atomic(&path, bytes.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
            .map(|_| ())
            .map_err(|e| e.to_string());
        if let Ok(mut guard) = ledger_doc_cache().lock() {
            guard.entries.remove(&path);
        }
        res
    }

    pub fn nudged_at(&self, seat: &str) -> Option<f64> {
        self.doc_cached(seat).get("at").and_then(Value::as_f64)
    }

    pub fn unchanged(&self, seat: &str, state: &Value) -> (u64, bool) {
        let doc = self.doc_cached(seat);
        if doc.get("state") != Some(state) {
            return (0, false);
        }
        let paged = doc.get("paged").is_some_and(|p| !p.is_null() && p != &Value::Bool(false));
        (doc.get("unchanged").and_then(Value::as_u64).unwrap_or(0), paged)
    }

    fn chat_keys(&self, seat: &str) -> Vec<String> {
        self.doc_cached(seat).get("chat_keys").and_then(Value::as_array).map_or_else(Vec::new, |a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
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
        let doc = self.doc_cached(seat);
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
    /// `lanefill.headless_per_look` wrote, so each side of a release or a rollback reads the other's live handle.
    pub fn started(&self, seat: &str) -> Vec<Started> {
        started_from_doc(&self.doc_cached(seat))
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
        rev.is_some_and(|rev| self.doc_cached(seat).get("tried").and_then(|t| t.get(row)?.get("rev")?.as_str().map(|was| unmoved(was, rev))).unwrap_or(false))
    }

    /// When lane-fill last started a helper of this seat on `row`, as far back as its ledger keeps; None: it never did.
    /// A helper that still runs, or a line with no time, reads as never past ([`f64::INFINITY`]).
    pub fn ran_on(&self, seat: &str, row: &str) -> Option<f64> {
        let doc = self.doc_cached(seat);
        if started_from_doc(&doc).iter().any(|h| h.row == row) {
            return Some(f64::INFINITY);
        }
        doc.get("tried")?.get(row).map(|t| t.get("at").and_then(Value::as_f64).unwrap_or(f64::INFINITY))
    }

    /// What the ledger keeps of the starts on `row`: `{at, empty}` of the last one, and `rest`, the revision it rests at.
    fn ran(&self, seat: &str, row: &str) -> Option<Value> {
        self.doc_cached(seat).get("ran")?.get(row).cloned()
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
        let rows = crate::custody::read_grants_raw(&self.global)?;
        let grants = crate::custody::Grants { rows, now: crate::clock::now() };
        let filter: Option<BTreeSet<&str>> = only_rows.map(|r| r.iter().map(String::as_str).collect());
        let mut out = StandingLanes::default();
        let mut cache = StandingLaneCache::default();
        for (resource, grant) in grants.all_live() {
            if !grant.get("holder").and_then(Value::as_str).is_some_and(|h| h.eq_ignore_ascii_case(seat)) {
                continue;
            }
            let Some(lane) = crate::custody::worktree_lane(resource) else { continue };
            let repo = grant.get("repo").and_then(Value::as_str);
            for id in crate::custody::grant_task_ids(lane, grant.get("task").and_then(Value::as_str)) {
                if let Some(want) = &filter {
                    if !want.contains(id.as_str()) {
                        continue;
                    }
                }
                match grant_landed_status(&self.global, grants.now, &id, lane, seat, repo, grant_room(grant), helpers, lane_state, &mut cache) {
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
        let living = cache.living(&self.global, seat, grants.now, helpers)?.clone();
        for id in living {
            if let Some(want) = &filter {
                if !want.contains(id.as_str()) {
                    continue;
                }
            }
            out.landed.remove(&id);
            out.settling.remove(&id);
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
    }

    fn standing_lane_repos(&self, seat: &str, now: f64) -> Result<BTreeMap<String, Vec<(String, String)>>, String> {
        let rows = crate::custody::read_grants_raw(&self.global)?;
        let grants = crate::custody::Grants { rows, now };
        let mut by_task: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for (resource, grant) in grants.all_live() {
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

    /// Those of `rows` a helper may start on: no helper runs on them, no live lane of `seat` stands for them,
    /// they moved since their last one and do not rest.
    fn fresh(&self, seat: &str, rows: &[String], row: &LaneFillRow, running: &[Started], standing: &BTreeMap<String, Vec<String>>) -> Vec<String> {
        rows.iter()
            .filter(|id| !running.iter().any(|h| h.row == **id) && !standing.contains_key(*id) && !self.tried(seat, id, row.revs.get(*id)) && !self.rests(seat, id, row.revs.get(*id)))
            .cloned()
            .collect()
    }

    /// The seat's rows that stand as their last helper left them, each (row, that helper's start, why it waits, whether that
    /// is a reading still owed). A row whose helper runs is not one.
    fn waits(&self, seat: &str, row: &LaneFillRow) -> Vec<(String, f64, String, bool)> {
        let doc = self.doc(seat);
        let running = self.started(seat);
        let resting = doc.get("ran").and_then(Value::as_object).into_iter().flatten().filter_map(|(id, ran)| {
            let why = format!("{} helpers in a row brought nothing to main", ran.get("empty")?);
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

    /// Why nothing starts for the seat, kept until something does.
    fn record_held(&self, seat: &str, at: f64, why: &str) {
        let mut doc = self.doc(seat);
        if doc.get("held").and_then(|h| h.get("why")).and_then(Value::as_str) != Some(why) {
            doc.insert("held".into(), json!({"at": at, "why": why}));
            self.write(seat, &doc);
        }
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
/// starts on the row in a row before this one that brought nothing.
fn launched(doc: &mut Map<String, Value>, helper: &Started, many: bool, empty: u64) {
    doc.insert("at".into(), json!(helper.at));
    keep(doc, "ran", &helper.row, json!({"at": helper.at, "empty": empty}));
    doc.remove("held");
    doc.remove("told");
    if !many {
        return;
    }
    doc.insert("filled_at".into(), json!(helper.at));
    keep(doc, "tried", &helper.row, json!({"rev": helper.rev, "at": helper.at}));
}

fn seat_state(running: Option<i64>, queued_set: Option<&str>, rows: &[String]) -> Value {
    let mut named: Vec<&String> = rows.iter().collect();
    named.sort();
    json!([running, queued_set.map_or_else(|| json!(named), |q| json!(q))])
}

pub struct Nudge {
    pub ledger: Ledger,
    pub waker: Option<Waker>,
    pub tell: Tell,
    pub lead: Lead,
    /// Launches one headless helper for a row on `LaneFillDecision::Start`; None: Start is a named failure.
    pub launch: Option<Launch>,
    /// Whether a launched helper's handle is still alive (never a second helper for a row while one runs).
    pub alive: Option<Alive>,
    /// Asked before a Start where `lanefill.headless_per_look` is over 1: Err is a reading that did not read (a hold, one
    /// helper owed), None there is no reader bound at all (a wiring fault, said as a failure).
    pub hold: Option<Hold>,
    /// Asked of a helper that ended with its row unmoved; None reads as unread.
    pub worked: Option<Worked>,
    /// Asked before a row is started again; None: no row rests.
    pub brought: Option<Brought>,
    pub helpers: Option<Helpers>,
    pub lane_state: Option<LaneState>,
}

/// Whether `told` is owed its follow-up: no look since found a helper more, and the lead was not paged for it.
fn unanswered(row: &LaneFillRow, told: Option<&Told>) -> bool {
    told.is_some_and(|t| row.answer_s > 0.0 && !t.paged && row.running.is_some_and(|n| n <= t.running) && row.at - t.at >= row.answer_s)
}

impl Nudge {
    /// Close the tellings the last looks answered: more helpers run than when the seat was told, or nothing is owed it.
    fn settle(&self, state: &LaneFillState) {
        for (seat, running) in &state.running {
            if self.ledger.told(seat).is_some_and(|t| *running > t.running || !state.seats.contains_key(seat)) {
                self.ledger.answered(seat);
            }
        }
    }

    pub fn due(&self, state: &LaneFillState, now: f64, window: f64) -> (Vec<String>, Option<f64>) {
        self.settle(state);
        let (mut keys, mut wake) = (Vec::new(), None::<f64>);
        for (seat, row) in &state.seats {
            let start = self.ledger.nudged_at(seat).unwrap_or(row.since);
            let draining = self.draining_fresh_start(seat, now);
            if !draining && (unanswered(row, self.ledger.told(seat).as_ref()) || self.ended_since(seat, row)) {
                keys.push(format!("{seat}@look@{}", (row.at * 1e6).round() as i64));
            }
            let epoch = ((now - start) / window).floor() as i64;
            let at = if epoch >= 1 {
                if !draining {
                    keys.push(format!("{seat}@{}@{epoch}", (start * 1e6).round() as i64));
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
        let records_dir = self.ledger.global.join("fleetd-front/seats");
        let bound_h = fleetd_seats::relaunchqueue::fresh_start_drain_h(&super::values_arc(&self.ledger.global));
        super::offer::seat_held_out_why(&records_dir, seat, now, bound_h).is_some()
    }

    /// Whether a helper ended after the seat was last told.
    fn ended_since(&self, seat: &str, row: &LaneFillRow) -> bool {
        row.ended_at.is_some_and(|ended| self.ledger.nudged_at(seat).is_none_or(|at| at < ended))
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

    /// Fill the place of each helper that ended since the last look, in every seat this filler already fills: no nudge, the
    /// same holds. A helper got somewhere when its row left the queue, changed under it past its first look, or it left work of
    /// its own (its row may then be started again); one that did not is a failure, one whose work did not read is neither, and
    /// `lanefill.headless_fail_stop` failures in a row leave the seat to its nudges.
    pub fn refill(&self, state: &LaneFillState, now: f64, window: f64, look: f64) -> Result<(), String> {
        let mut failed = Vec::new();
        for (seat, row) in state.seats.iter().filter(|(_, row)| row.headless_helpers && row.headless_per_look > 1) {
            // Rows that did not read judge no helper and offer none.
            let Some(startable) = &row.startable else { continue };
            match self.open(seat, now) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(why) => {
                    failed.push(why);
                    continue;
                }
            }
            let held = self.ledger.started(seat);
            let mut fill = self.filling(seat, row, now, window);
            let was = fill.fails;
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
                            row.extend(worked.err().map(|why| ("unread".to_owned(), json!(why))));
                        }
                    }
                }) {
                    failed.push(format!("{seat} (lanefill refill: its ledger line did not write: {e})"));
                    continue;
                }
            }
            if !fill.active {
                continue;
            }
            if fill.fails >= row.headless_fail_stop {
                let why = format!("{} helpers in a row ended or were refused with nothing moved: refilling stops until one gets somewhere", fill.fails);
                self.ledger.record_held(seat, now, &why);
                if was < row.headless_fail_stop {
                    failed.push(format!("{seat} ({why})"));
                }
                continue;
            }
            let standing = match self.ledger.standing_lanes_checked(seat, Some(startable), self.helpers.as_ref(), self.lane_state.as_ref()) {
                Ok(s) => s,
                Err(why) => {
                    failed.push(format!("{seat} (lanefill refill: standing lanes did not read: {why})"));
                    continue;
                }
            };
            if !self.ledger.fresh(seat, startable, row, &fill.running, &standing.blocking).is_empty() {
                failed.extend(self.start(seat, None, row, fill, &standing, now));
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
            // The rows this seat could be holding behind a lane: its queue and what may start.
            let known: BTreeSet<&str> = row.rows.iter().chain(row.startable.iter().flatten()).map(String::as_str).collect();
            let standing = match self.ledger.standing_lane_repos(seat, now) {
                Ok(s) => s,
                Err(why) => {
                    failed.push(format!("{seat} (standing lanes did not read: {why})"));
                    continue;
                }
            };
            let living = match helpers(seat) {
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
                let tip = match lane_state(&repo, &lane) {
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

    /// The starts on `next` in a row that brought nothing, read before another; None: the row rests, and its lead was told
    /// when it began to. A reading that fails counts nothing and is said. A row with no revision never rests: nothing could
    /// end that.
    fn empty_starts(&self, seat: &str, next: &str, rev: Option<&String>, now: f64, failed: &mut Vec<String>) -> Option<u64> {
        let Some(ran) = self.ledger.ran(seat, next) else { return Some(0) };
        if ran.get("rest").is_some() {
            return (!self.ledger.rests(seat, next, rev)).then_some(0);
        }
        let after = super::values_arc(&self.ledger.global).get(REST_KEY).and_then(Value::as_u64).unwrap_or(2);
        let (Some(brought), Some(rev), Some(at)) = (&self.brought, rev, ran.get("at").and_then(Value::as_f64)) else { return Some(0) };
        let before = ran.get("empty").and_then(Value::as_u64).unwrap_or(0);
        match brought(seat, next, at) {
            Ok(true) => return Some(0),
            Ok(false) if after == 0 || before + 1 < after => return Some(before + 1),
            Ok(false) => {}
            Err(why) => {
                failed.push(format!("{seat} (lanefill: whether {next}'s last helper brought anything did not read: {why})"));
                return Some(before);
            }
        }
        let empty = before + 1;
        let key = format!("lanefill-rests/{seat}/{next}/{}", (at * 1e6).round() as i64);
        let text = format!("[fleet] lane-fill rests {next} of {seat}: {empty} helpers in a row brought nothing to main. It starts \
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
        if let Err(e) = told.and_then(|()| self.ledger.record_rest(seat, next, json!({"at": now, "empty": empty, "rest": rev}))) {
            failed.push(format!("{seat} ({next} rests; {e})"));
        }
        None
    }

    /// Start helpers for `seat`: `head` when none runs, then `row.startable`, one per row, one
    /// per free lane, `lanefill.headless_per_look` at most. Above one a look a row already
    /// started at its revision is passed over, and after `lanefill.headless_fail_stop` failures one is tried at a time. A
    /// second refused launch ends the pass: it is the door's answer then, not the row's.
    fn start(&self, seat: &str, head: Option<&str>, row: &LaneFillRow, fill: Filling, standing: &StandingLanes, now: f64) -> Vec<String> {
        let mut failed = Vec::new();
        let (per_look, mut helpers, mut fails) = (row.headless_per_look, fill.running, fill.fails);
        let many = per_look > 1;
        let (Some(cap), Some(lanes)) = (row.cap, row.running) else { return failed };
        let free = usize::try_from(row.free.unwrap_or(cap - lanes) - since_sample(row, &helpers)).unwrap_or(0);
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
        // At one a look the head alone is started, unless it rests: then the next named row is.
        let others = if many { row.startable.as_ref() } else { first.filter(|head| self.ledger.rests(seat, head, row.revs.get(*head))).map(|_| &row.rows) };
        let extras = others.into_iter().flatten().map(String::as_str).filter(|next| Some(*next) != first);
        let mut refused = 0;
        for next in first.into_iter().chain(extras) {
            if owed == 0 || refused == 2 {
                break;
            }
            let rev = row.revs.get(next);
            if helpers.iter().any(|h| h.row == next) || standing.blocking.contains_key(next) || (many && self.ledger.tried(seat, next, rev)) {
                continue;
            }
            let Some(empty) = self.empty_starts(seat, next, rev, now, &mut failed) else { continue };
            let note = landed_lane_note(next, standing.landed.get(next).map(Vec::as_slice).unwrap_or(&[]));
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
                    self.ledger.record_started(seat, &helpers, |doc| launched(doc, &helper, many, empty))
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
        use fleetd_seats::relaunchqueue::{self as rq, FreshStartDrain};
        use fleetd_seats::walldoor::{wall_state, Records, WallState};
        let records_dir = self.ledger.global.join("fleetd-front/seats");
        let bound_h = rq::fresh_start_drain_h(&super::values_arc(&self.ledger.global));
        match rq::fresh_start_drain(&records_dir, seat, now, bound_h) {
            Some(FreshStartDrain::Draining { .. }) => return Ok(false),
            Some(FreshStartDrain::Expired { .. }) => {}
            None if rq::promised(&records_dir, seat) => return Ok(false),
            None => {}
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
            match self.open(seat, now) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(why) => {
                    failed.push(why);
                    continue;
                }
            }
            let candidates: Vec<String> = row.rows.iter().chain(row.startable.iter().flatten()).cloned().collect();
            let live_lanes = match self.ledger.standing_lanes_checked(seat, Some(&candidates), self.helpers.as_ref(), self.lane_state.as_ref()) {
                Ok(s) => s,
                Err(why) => {
                    failed.push(format!("{seat} (standing lanes did not read, so nothing was sent: {why})"));
                    continue;
                }
            };
            let mut rows_free: Vec<String> = row.rows.iter().filter(|id| !live_lanes.blocking.contains_key(*id)).cloned().collect();
            if rows_free.len() < row.rows.len() {
                for id in row.startable.iter().flatten() {
                    if rows_free.len() >= row.rows.len() {
                        break;
                    }
                    if !live_lanes.blocking.contains_key(id) && !rows_free.contains(id) {
                        rows_free.push(id.clone());
                    }
                }
            }
            let standing = seat_state(row.running, row.queued_set.as_deref(), &rows_free);
            let (count, paged) = self.ledger.unchanged(seat, &standing);
            let anchor = self.ledger.nudged_at(seat);
            let told = self.ledger.told(seat);
            let late = stop_after > 0 && unanswered(row, told.as_ref());
            let (paged, told_at) = (paged || told.as_ref().is_some_and(|t| t.paged), told.map(|t| t.at).or(anchor).unwrap_or(0.0));
            let count = if late { count.max(stop_after) } else { count };
            let fill = if row.headless_helpers { self.filling(seat, row, now, window) } else { Filling { running: Vec::new(), active: false, fails: 0 } };
            let window = if late || self.ended_since(seat, row) { 0.0 } else { window };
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
                    let refused = self.start(seat, Some(&head), row, fill, &live_lanes, now);
                    // No helper of the seat's own and none fleet could start: only its lead can move it.
                    if late && !paged && !refused.is_empty() && self.ledger.started(seat).is_empty() {
                        let text = unanswered_line(seat, row, told_at, now, Some(&refused.join("; ")));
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
                        format!("lanefill:{seat}:{}:{}", (row.ended_at.unwrap_or(row.since) * 1e6).round() as i64, sorted.join(","))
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
                        .filter_map(|id| landed_lane_note(id, live_lanes.landed.get(id).map(Vec::as_slice).unwrap_or(&[])))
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

pub fn lane_tip(repo: &str, lane: &str) -> Result<Option<LaneTip>, String> {
    let checkout = repo.strip_suffix("/.git").unwrap_or(repo);
    let at = Path::new(checkout);
    let git = crate::git::Git { timeout: std::time::Duration::from_secs(60) };
    let rev = |name: &str| git.run(at, &["rev-parse", "--verify", "-q", "--end-of-options", name]);
    // A missing ref answers empty handed; a repo or ref git could not read answers with its fatal line.
    let resolve = |names: &[String]| -> Result<Option<(String, String)>, String> {
        for name in names {
            let got = rev(&format!("{name}^{{commit}}"));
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
    let trunks = ["origin/main".to_owned(), "main".to_owned()];
    let Some((_, trunk)) = resolve(&trunks)? else { return Err("no trunk (origin/main or main) resolved".to_owned()) };
    let ancestor = git.run(at, &["merge-base", "--is-ancestor", "--end-of-options", &tip, &trunk]);
    let on_main = match ancestor.code {
        0 => true,
        1 => false,
        _ => return Err(format!("git merge-base --is-ancestor: {}", ancestor.err)),
    };
    let ahead = if on_main {
        0
    } else {
        let got = git.run(at, &["rev-list", "--count", "--end-of-options", &format!("{trunk}..{tip}")]);
        if !got.ok() {
            return Err(format!("git rev-list: {}", got.err));
        }
        got.out.trim().parse::<u64>().map_err(|_| format!("git rev-list printed no count: {}", got.out))?
    };
    let own_commit = branch_made_tip(repo, at, &branch_ref, &tip);
    let ct = git.call(
        at,
        &["show", "-s", "--format=%ct", "--end-of-options", &tip],
        crate::git::How { read: true, ..Default::default() },
    );
    let commit_ts = ct.ok().then(|| ct.out.trim().parse::<f64>().ok().filter(|t| t.is_finite())).flatten();
    Ok(Some(LaneTip { sha: tip, on_main, ahead, own_commit, commit_ts }))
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
    let said = said.to_ascii_lowercase();
    let tip_lower = tip.to_ascii_lowercase();
    !said.contains("fast-forward")
        && (["commit:", "commit (", "cherry-pick:", "revert:"].iter().any(|w| said.starts_with(w))
            || (said.starts_with("merge ") && said.contains("merge made by"))
            || ["rebase (pick)", "rebase (reword)", "rebase (squash)", "rebase (fixup)", "rebase (continue)"].iter().any(|w| said.starts_with(w))
            || (said.starts_with("rebase (finish):") && !said.ends_with(&tip_lower)))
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

/// `fleet q lane-fill --hours N`: each seat's helpers against its width over the ledger's last N hours.
fn use_lines(global: &Path, hours: &str, now: f64) -> Vec<String> {
    let Some(n) = hours.parse::<f64>().ok().filter(|n| n.is_finite() && *n > 0.0) else {
        return vec![format!("lane-fill: --hours wants a number of hours over 0, not {hours:?}")];
    };
    let path = global.join(".state").join(lanecap_sample::LEDGER);
    let text = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) => return vec![format!("lane-fill: UNKNOWN, {} did not read ({e})", path.display())],
    };
    let seats = lanecap_sample::helper_use(&text, now - n * 3600.0);
    let mut out = vec![format!("lane-fill: {} seat(s), helpers run of the width each may run, over the last {n} h", seats.len())];
    out.extend(seats.iter().map(|(seat, u)| {
        let mean = |sum: i64| sum as f64 / u.samples as f64;
        format!("  {seat:<28} {:.1} of {:.1} helpers; none in {:.0}% of {} samples, all in {}", mean(u.helpers), mean(u.width),
            100.0 * u.at_none as f64 / u.samples as f64, u.samples, u.at_width)
    }));
    out
}

/// The chat door's reused-key refusal: the row is already on disk, so it is delivered.
fn reused(err: &str) -> bool {
    err.contains("reused") || err.contains("already used")
}

#[derive(Default)]
struct Shared {
    state: LaneFillState,
    fired: BTreeSet<String>,
}

enum Job {
    Tick(Names, Read),
    Nudge(Arc<Nudge>),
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
                ctx.wake_in(super::safe_duration(k.look_s));
                if !k.enabled {
                    return Outcome::Unchanged;
                }
                let mut seats = names(&k.families);
                seats.sort();
                let mut s = hold(&self.held);
                if seats.is_empty() && s.state.seats.is_empty() {
                    return Outcome::Unchanged;
                }
                for seat in &seats {
                    let mut doc = read(seat, now);
                    // Half a look early, so the look that is due is never missed by the pass's own jitter.
                    doc["answer_s"] = json!((k.answer_looks - 0.5).max(0.0) * k.look_s);
                    s.state.apply(now, &doc);
                    ctx.emit("seat.lanefill", &format!("{seat}@{}", (now * 1e6).round() as i64), doc);
                }
                s.state.seats.retain(|seat, _| seats.contains(seat));
                s.state.running.retain(|seat, _| seats.contains(seat));
                Outcome::Changed
            }
            Job::Nudge(nudge) => {
                if !k.enabled {
                    return Outcome::Unchanged;
                }
                let state = hold(&self.held).state.clone();
                let filled = nudge.refill(&state, now, k.window_s, k.look_s);
                let left = nudge.lane_left(&state, now, k.lane_left_tell_s);
                let mut bad = Vec::new();
                for r in [filled, left] {
                    if let Err(e) = r {
                        bad.push(e);
                    }
                }
                let (keys, wake) = nudge.due(&state, now, k.window_s);
                if let Some(at) = wake {
                    ctx.wake_in(super::safe_duration((at - now).max(0.0) + 0.001));
                }
                let fresh: Vec<String> = {
                    let mut s = hold(&self.held);
                    s.fired.retain(|f| keys.contains(f));
                    keys.into_iter().filter(|key| s.fired.insert(key.clone())).collect()
                };
                if fresh.is_empty() {
                    return if bad.is_empty() { Outcome::Unchanged } else { Outcome::Failed(bad.join("; ")) };
                }
                if let Err(e) = nudge.fire(&fresh, &state, now, k.window_s, k.stop_after) {
                    bad.push(e);
                }
                if bad.is_empty() { Outcome::Changed } else { Outcome::Failed(bad.join("; ")) }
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
    pub lane_state: Option<LaneState>,
}

pub fn mount(bones: &Bones, global: &Path, b: Binds) -> Result<(), String> {
    let root = bones.state_root().to_path_buf();
    let held: Arc<Mutex<Shared>> = Arc::default();
    let part = |job| Box::new(Part { job, held: Arc::clone(&held), root: root.clone() });
    let mount = |inputs, at_start, doc: &str, body: Box<dyn Body>| Mount { inputs, due_in: None, at_start, doc: doc.into(), body };
    let reader: crate::books::BookReader = {
        let (held, global, ledger, helpers, lane_state) = (
            Arc::clone(&held),
            global.to_path_buf(),
            Ledger::under(global),
            b.helpers.clone(),
            b.lane_state.clone(),
        );
        Arc::new(move |args: &[String]| match args.iter().position(|a| a == "--hours") {
            Some(i) => use_lines(&global, args.get(i + 1).map_or("", String::as_str), secs(std::time::SystemTime::now())),
            None => {
                let state = hold(&held).state.clone();
                let mut out = state.query();
                for (seat, row) in &state.seats {
                    let mut standing_ids = BTreeSet::new();
                    let query_rows: Vec<String> = row.rows.iter().chain(row.startable.iter().flatten()).cloned().collect();
                    match ledger.standing_lanes_checked(seat, Some(&query_rows), helpers.as_ref(), lane_state.as_ref()) {
                        Ok(standing) => {
                            let mut seen = BTreeSet::new();
                            for id in row.rows.iter().chain(row.startable.iter().flatten()) {
                                if !seen.insert(id.as_str()) {
                                    continue;
                                }
                                if let Some(lanes) = standing.blocking.get(id) {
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
                    if row.headless_per_look > 1 {
                        out.extend(ledger.waits(seat, row).into_iter()
                            .filter(|(id, ..)| !standing_ids.contains(id.as_str()))
                            .map(|(id, _, why, _)| format!("  {seat:<20} waits: {why}, {id}")));
                    }
                }
                out
            }
        })
    };
    crate::books::register(bones.state_root(), "lane-fill", &reader);
    bones.project("lane-fill", 8, mount(Vec::new(), false, "seats under their lane budget with owned rows queued [--hours N: each seat's helpers of its width]", part(Job::Query(reader))))?;
    let nudge = Arc::new(Nudge { ledger: Ledger::under(global), waker: b.waker, tell: b.tell, lead: b.lead, launch: b.launch, alive: b.alive, hold: b.hold, worked: b.worked, brought: b.brought, helpers: b.helpers, lane_state: b.lane_state });
    bones.mount(SUB, mount(vec![Input::Job(TICK.into())], false, "each seat a window past its last nudge, typed or posted once",
        part(Job::Nudge(nudge))))?;
    bones.mount(TICK, mount(Vec::new(), true, "each named vendor-CLI seat's lane budget, running lanes and queued rows",
        part(Job::Tick(b.names, b.read))))
}

#[cfg(all(test, target_os = "linux"))]
mod ledger_cache_tests {
    use super::*;
    use std::time::Duration;

    /// danger: stuck: `lanefill::Ledger::ran_on` previously called uncached `read_regular` twice per (seat, row)
    /// inside `rowmove::Clear::ran` (O(open_rows * seats) = tens of MB and seconds of JSON parsing per
    /// `plan-lead-tick`); settled ledger docs must serve from a stamp-keyed cache and invalidate on write.
    #[test]
    fn ledger_ran_on_caches_settled_docs_and_invalidates_on_write() {
        let root = std::env::temp_dir().join(format!("g5-lanefill-doccache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ledger = Ledger::under(&root);
        let seats = ["seat-a", "seat-b", "seat-c", "seat-d"];
        let mut tried = Map::new();
        for k in 0..120usize {
            tried.insert(format!("task/{k}"), json!({"at": 1_798_000_000.0 + k as f64, "rev": format!("rev-{k:04}-{}", "x".repeat(80))}));
        }
        let mut doc = Map::new();
        doc.insert("tried".into(), Value::Object(tried));
        for seat in seats {
            ledger.try_write(seat, &doc).unwrap();
        }
        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));

        for seat in seats {
            assert!(ledger.ran_on(seat, "task/10").is_some());
        }
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for row_i in 0..200usize {
            let id = format!("task/{row_i}");
            for seat in seats {
                let got = ledger.ran_on(seat, &id);
                assert_eq!(got.is_some(), row_i < 120);
            }
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        eprintln!("[METRIC lanefill_ledger_ran_on_800x] warm_rchar={warm_rchar}");
        assert!(
            warm_rchar < 16 * 1024,
            "800x warm Ledger::ran_on over 4 settled ~16 KiB docs must read < 16 KiB, read {warm_rchar} B"
        );

        // Write invalidation: adding a newly started row must be observed immediately.
        doc.insert("started".into(), json!({"row": "task/999", "at": 1_798_001_000.0, "handle": "h1", "rev": "r1"}));
        ledger.try_write("seat-a", &doc).unwrap();
        assert_eq!(ledger.ran_on("seat-a", "task/999"), Some(f64::INFINITY));

        let _ = std::fs::remove_dir_all(&root);
    }
}
