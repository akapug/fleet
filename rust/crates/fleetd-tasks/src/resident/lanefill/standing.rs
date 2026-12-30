//! What one lane-fill pass reads once: the pass cache, the standing-lane cache and the room's cleanness.

use super::*;
use fleetd_infra::roomstatus::{Kept, DIRTY_HOLD};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// Per-pass cache shared across `refill`, `lane_left`, and `fire` inside one `Job::Nudge` tick
/// so grants, helper scans, and branch-tip git reads run at most once per seat/lane per tick and
/// drop at the end of the tick (zero cross-tick staleness).
#[derive(Default)]
pub(crate) struct PassCache {
    pub(crate) grants: Option<Result<Arc<Map<String, Value>>, String>>,
    active_helpers: HashMap<String, Result<BTreeMap<String, String>, String>>,
    helpers: HashMap<String, Result<BTreeSet<String>, String>>,
    fresh_acts: HashMap<String, BTreeSet<String>>,
    pub(crate) standing: StandingLaneCache,
}

impl PassCache {
    pub(crate) fn fresh_acts(&mut self, global: &Path, seat: &str, now: f64) -> BTreeSet<String> {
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
    pub(crate) fn grants(&mut self, global: &Path) -> Result<Arc<Map<String, Value>>, String> {
        self.grants.get_or_insert_with(|| crate::custody::read_grants_raw_arc(global)).clone()
    }

    pub(crate) fn active(&mut self, global: &Path, seat: &str, now: f64, reader: Option<&HelperOwners>) -> Result<BTreeMap<String, String>, String> {
        let key = seat.to_ascii_lowercase();
        self.active_helpers
            .entry(key)
            .or_insert_with(|| match reader {
                Some(read) => read(seat),
                None => active_helper_owners_for_seat(global, seat, now, None),
            })
            .clone()
    }

    pub(crate) fn helpers(&mut self, seat: &str, reader: &Helpers) -> Result<BTreeSet<String>, String> {
        let key = seat.to_ascii_lowercase();
        self.helpers.entry(key).or_insert_with(|| reader(seat)).clone()
    }

    pub(crate) fn invalidate_seat(&mut self, seat: &str) {
        let key = seat.to_ascii_lowercase();
        self.grants = None;
        self.active_helpers.remove(&key);
        self.helpers.remove(&key);
        self.standing.living.remove(&key);
    }
}

type InAppKey = (PathBuf, PathBuf, String, bool);

#[derive(Default)]
pub(crate) struct PassReads {
    pub(crate) headless: HashMap<(PathBuf, PathBuf), Result<Arc<fleetd_seats::duty::HeadlessSnapshot>, String>>,
    pub(crate) spawn_takes: HashMap<(PathBuf, u64), Option<Arc<Vec<fleetd_infra::spawnreserve::Take>>>>,
    pub(crate) living_in_app: HashMap<InAppKey, Result<BTreeSet<String>, String>>,
}

std::thread_local! {
    static ACTIVE_PASS: std::cell::RefCell<Option<PassCache>> = const { std::cell::RefCell::new(None) };
    pub(crate) static ACTIVE_PASS_READS: std::cell::RefCell<Option<PassReads>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static PASS_HEADLESS_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static PASS_SPAWN_TAKES_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) struct PassScope {
    owned: bool,
}

impl PassScope {
    pub(crate) fn enter() -> Self {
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

pub(crate) fn pass_headless(global: &Path, state_root: &Path) -> Result<Arc<fleetd_seats::duty::HeadlessSnapshot>, String> {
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

pub(crate) fn pass_spawn_takes(hooks_root: &Path, ttl: f64, now: f64) -> Option<Arc<Vec<fleetd_infra::spawnreserve::Take>>> {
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

pub(crate) fn with_pass<R>(f: impl FnOnce(&mut PassCache) -> R) -> R {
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

pub(crate) fn invalidate_pass_seat(seat: &str) {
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
    pub(crate) living: HashMap<String, Result<BTreeSet<String>, String>>,
    tips: HashMap<(String, String), Result<Option<LaneTip>, String>>,
    pub(crate) rooms: HashMap<(String, String, Option<String>), Result<bool, String>>,
}

impl StandingLaneCache {
    pub(crate) fn land_doc(&mut self, global: &Path) -> Arc<crate::workgc::LandDoc> {
        Arc::clone(self.land_doc.get_or_insert_with(|| crate::workgc::land_doc_for(global)))
    }

    pub(crate) fn settle_s(&mut self, global: &Path) -> f64 {
        *self.settle_s.get_or_insert_with(|| move_settle_s(global))
    }

    pub(crate) fn living(&mut self, global: &Path, seat: &str, now: f64, helpers: Option<&Helpers>) -> Result<&BTreeSet<String>, String> {
        let key = seat.to_ascii_lowercase();
        let entry = self.living.entry(key).or_insert_with(|| match helpers {
            Some(read) => read(seat),
            None => seat_living_helper_rows(global, &global.join("fleetd-front"), seat, now, None),
        });
        entry.as_ref().map_err(Clone::clone)
    }

    pub(crate) fn tip(&mut self, global: &Path, repo: &str, lane: &str, lane_state: Option<&LaneState>) -> Result<Option<&LaneTip>, String> {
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

    pub(crate) fn room_clean(&mut self, repo: &str, lane: &str, explicit_room: Option<&str>) -> Result<bool, String> {
        let key = (repo.to_owned(), lane.to_owned(), explicit_room.map(str::to_owned));
        let entry = self.rooms.entry(key).or_insert_with(|| lane_room_clean(repo, lane, explicit_room));
        entry.clone()
    }
}

/// Optional explicit room/worktree path recorded directly on a custody grant.
pub(crate) fn grant_room(grant: &Map<String, Value>) -> Option<&str> {
    ["worktree", "room", "path", "dir"]
        .into_iter()
        .find_map(|k| grant.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
}

/// Whether `room` is a readable git worktree directory with zero uncommitted or untracked changes.
/// Fails closed (`Err`) on missing, non-directory, non-worktree, or unreadable rooms (`Unread room = holds`).
pub(crate) fn room_is_clean(room: &Path) -> Result<bool, String> {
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
pub(crate) fn registered_branch_room(common: &Path, bare: &str) -> Result<Option<PathBuf>, String> {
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

pub(crate) fn lane_room_clean(repo: &str, lane: &str, explicit_room: Option<&str>) -> Result<bool, String> {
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
