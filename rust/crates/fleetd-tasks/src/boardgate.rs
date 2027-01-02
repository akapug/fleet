//! A `fab work list` never walks on the front's thread. Its walk runs on a thread of its own, through the resident's kept
//! git answers (`crate::kept`), yielding the resident lock between worktrees (and during every per-worktree subprocess)
//! so no reader is stalled for a whole multi-worktree scan. At most ONE refill runs at a time across the gate; concurrent
//! reads either join the in-flight walk for the same question or serve their last kept board marked STALE with its age.

use crate::board::{self, Env, Resident};
use crate::git::{Git, How, Ran};
use crate::kept::{Begin, Dep, PendingRun, Saved};
use crate::settings::Settings;
use fleetd_infra::fs::{create_private_dirs, read_no_follow, replace_unsynced, ReplaceOptions};
use fleetd_infra::pyjson::{self, PyJson};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const KEEP_MAX: usize = 64;
/// The stride a reader waiting for the resident checks it again.
const POLL: Duration = Duration::from_millis(5);
/// Maximum time a refill yields at a worktree boundary when a foreground reader is waiting on the resident lock.
const REFILL_YIELD_MAX: Duration = Duration::from_millis(50);
/// Persisted board snapshot version and bounded read size. 3: one entry per question carrying BOTH renderings,
/// keyed by the checkout and its scope; a 2 file's entries are one rendering each and are not read back.
const DISK_VERSION: u32 = 3;
const DISK_FILE: &str = "board-cache.json";
const DISK_READ_MAX: u64 = 16 << 20;
/// The kept git answers about named commits (`crate::kept::Saved`), beside it.
const SETTLED_FILE: &str = "board-settled.ckpt";

use fleetd_infra::heap::locked as lock;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Answer {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

impl Answer {
    pub(crate) fn of(say: &crate::verbs::Say) -> Answer {
        Answer { stdout: say.stdout(), stderr: say.stderr(), code: say.code }
    }

    fn fail(code: i32, line: &str) -> Answer {
        Answer { stdout: String::new(), stderr: format!("{line}\n"), code }
    }

    fn seen_by(mut self, duty: &Env, st: &Settings, json: bool, actor: Option<&str>, lane: Option<&str>) -> Answer {
        if self.stdout.is_empty() {
            return self;
        }
        let Ok(grants) = crate::custody::Book::open(duty.root(), st).read() else {
            return Answer::fail(1, board::CLAIMS_UNREAD);
        };
        self.stdout = board::seen_by(&self.stdout, json, actor, &grants);
        if let Some(lane) = lane {
            match board::filter_lane(&self.stdout, json, lane) {
                Ok(filtered) => self.stdout = filtered,
                Err(line) => return Answer::fail(2, &line),
            }
        }
        self
    }
}

/// Who holds the resident: what it is doing, and since when (wall clock for the line, monotonic for its age).
#[derive(Clone)]
struct Holder {
    what: String,
    since: f64,
    at: Instant,
}

/// The resident, held; the holder record goes and waiters are woken when it is let go.
pub(crate) struct Held<'a> {
    guard: Option<MutexGuard<'a, Option<Resident>>>,
    gate: &'a Gate,
}

impl Deref for Held<'_> {
    type Target = Option<Resident>;
    fn deref(&self) -> &Self::Target {
        self.guard.as_ref().expect("guard live until drop")
    }
}

impl DerefMut for Held<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard.as_mut().expect("guard live until drop")
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        *lock(&self.gate.holder) = None;
        // Release the resident mutex BEFORE notifying waiters so a woken caller acquires immediately.
        self.guard.take();
        let _w = lock(&self.gate.wait_mu);
        self.gate.released.notify_all();
    }
}

/// RAII waiter count so foreground `hold_within` callers always get priority at refill worktree boundaries.
struct WaiterCount<'a>(&'a Gate);

impl Drop for WaiterCount<'_> {
    fn drop(&mut self) {
        let prev = self.0.waiters.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            let _w = lock(&self.0.wait_mu);
            self.0.released.notify_all();
        }
    }
}

/// One board walk, which the read that started it and any read that joins it wait on.
#[derive(Default)]
struct Build {
    done: Mutex<Option<Board>>,
    ended: Condvar,
}

impl Build {
    /// The finished board's `json` rendering, or its text rendering when the caller asked for text.
    fn wait(&self, wait: Duration, json: bool) -> Option<Answer> {
        let until = Instant::now() + wait;
        let mut done = lock(&self.done);
        loop {
            if let Some(board) = done.as_ref() {
                return Some(board.answer(json).clone());
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            done = self.ended.wait_timeout(done, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

/// The single active refill across the gate.
struct ActiveRefill {
    key: Key,
    what: String,
    since: f64,
    at: Instant,
    build: Arc<Build>,
}

/// The question a board answers: the checkout ("" for `--all`) and its scope (`board::question`).
type Key = (String, bool);

/// The last board a question was answered, from a walk that ended exit 0 (in memory or loaded from disk). Both
/// renderings of one walk, so neither form pays its own walk.
#[derive(Clone)]
struct Board {
    text: Answer,
    json: Answer,
    /// When its walk began: wall clock for the line and for disk-loaded age.
    as_of: f64,
    /// Monotonic instant when the walk began in this process (not meaningful when `from_disk` is true).
    began: Instant,
    /// True when loaded from `<state>/.state/board-cache.json` and not yet refreshed in this process.
    from_disk: bool,
}

impl Board {
    /// The rendering the caller asked for; the other is kept from the same walk, never walked again.
    fn answer(&self, json: bool) -> &Answer {
        if json { &self.json } else { &self.text }
    }

    fn age(&self) -> Duration {
        if self.from_disk {
            let delta = crate::clock::now() - self.as_of;
            let secs = if delta.is_finite() && delta > 0.0 {
                delta.min(u64::MAX as f64) as u64
            } else {
                0
            };
            Duration::from_secs(secs)
        } else {
            self.began.elapsed()
        }
    }
}

#[derive(Default)]
struct Book {
    boards: HashMap<Key, Board>,
    /// Single-flight refill slot: at most one refill thread runs at a time across the gate.
    active: Option<Arc<ActiveRefill>>,
    disk_loaded: bool,
    /// The first walk has taken back the saved git answers.
    settled_loaded: bool,
    /// What `work.claim` and `work.release` changed since the refill in flight began, for the board it ends with.
    changes: Vec<LaneChange>,
}

#[derive(Serialize, Deserialize)]
struct DiskCache {
    version: u32,
    entries: Vec<DiskEntry>,
}

#[derive(Serialize, Deserialize)]
struct DiskEntry {
    root: String,
    /// The scope: false is one checkout, true is `--all`.
    all: bool,
    text: Form,
    json: Form,
    as_of: f64,
}

#[derive(Serialize, Deserialize)]
struct Form {
    stdout: String,
    stderr: String,
    code: i32,
}

/// One lane `work.claim` or `work.release` changed. `moved`: commits ahead of and behind the trunk, "?" where unread.
pub(crate) enum LaneChange {
    Claim { root: String, lane: String, branch: String, path: String, holder: String, ttl_s: u64, moved: (String, String) },
    Release { root: String, lane: String, path: String, retired: bool },
}

impl LaneChange {
    fn patch(&self, (_, all): &Key, board: &mut Board) -> bool {
        let json = match self {
            LaneChange::Claim { .. } => patch_json_claim(board, *all, self),
            LaneChange::Release { root, lane, path, retired } => patch_json_release(board, *all, root, lane, path, *retired),
        };
        let text = match self {
            LaneChange::Claim { root, lane, path, moved, .. } => board::text_with_room(&board.text.stdout, root, lane, path, (&moved.0, &moved.1)),
            LaneChange::Release { path, retired: true, .. } if crate::gone::went(Path::new(path)) => {
                board::text_without_room(&board.text.stdout, path)
            }
            LaneChange::Release { .. } => None,
        };
        let changed = text.is_some();
        if let Some(text) = text {
            board.text.stdout = text;
        }
        json | changed
    }
}

/// The lane board's resident and its walks (one per duty).
#[derive(Default)]
pub(crate) struct Gate {
    resident: Mutex<Option<Resident>>,
    holder: Mutex<Option<Holder>>,
    waiters: AtomicUsize,
    wait_mu: Mutex<()>,
    released: Condvar,
    book: Mutex<Book>,
    disk_io: Mutex<()>,
    refill_done: Condvar,
}

fn cache_path(root: &Path) -> PathBuf {
    root.join(".state").join(DISK_FILE)
}

fn settled_path(root: &Path) -> PathBuf {
    root.join(".state").join(SETTLED_FILE)
}

fn load_disk_cache(root: &Path) -> Vec<(Key, Board)> {
    let path = cache_path(root);
    let Ok((bytes, truncated)) = read_no_follow(&path, DISK_READ_MAX, false) else {
        return Vec::new();
    };
    if truncated {
        return Vec::new();
    }
    let Ok(doc) = serde_json::from_slice::<DiskCache>(&bytes) else {
        return Vec::new();
    };
    if doc.version != DISK_VERSION {
        return Vec::new();
    }
    let now = Instant::now();
    doc.entries
        .into_iter()
        .take(KEEP_MAX)
        .filter(|e| e.text.code == 0 && e.as_of.is_finite())
        .map(|e| {
            let key = (e.root, e.all);
            let board = Board {
                text: Answer { stdout: e.text.stdout, stderr: e.text.stderr, code: e.text.code },
                json: Answer { stdout: e.json.stdout, stderr: e.json.stderr, code: e.json.code },
                as_of: e.as_of,
                began: now,
                from_disk: true,
            };
            (key, board)
        })
        .collect()
}

fn snapshot_entries(boards: &HashMap<Key, Board>) -> Vec<DiskEntry> {
    let mut rows: Vec<(&Key, &Board)> = boards.iter().filter(|(_, b)| b.text.code == 0 && b.json.code == 0).collect();
    rows.sort_by(|a, b| b.1.as_of.total_cmp(&a.1.as_of));
    rows.truncate(KEEP_MAX);
    let form = |a: &Answer| Form { stdout: a.stdout.clone(), stderr: a.stderr.clone(), code: a.code };
    rows.into_iter()
        .map(|((root, all), b)| DiskEntry {
            root: root.clone(),
            all: *all,
            text: form(&b.text),
            json: form(&b.json),
            as_of: b.as_of,
        })
        .collect()
}

fn save_disk_cache(root: &Path, entries: Vec<DiskEntry>) {
    let path = cache_path(root);
    if let Some(parent) = path.parent() {
        if create_private_dirs(parent).is_err() {
            return;
        }
    }
    let doc = DiskCache { version: DISK_VERSION, entries };
    let Ok(bytes) = serde_json::to_vec(&doc) else {
        return;
    };
    let _ = replace_unsynced(&path, &bytes, ReplaceOptions { mode: 0o600 });
}

impl Gate {
    fn mark<'a>(&'a self, guard: MutexGuard<'a, Option<Resident>>, what: &str) -> Held<'a> {
        *lock(&self.holder) = Some(Holder { what: what.to_owned(), since: crate::clock::now(), at: Instant::now() });
        Held { guard: Some(guard), gate: self }
    }

    pub(crate) fn hold_within(&self, wait: Duration, what: &str) -> Result<Held<'_>, String> {
        let until = Instant::now() + wait;
        self.waiters.fetch_add(1, Ordering::AcqRel);
        let _waiter = WaiterCount(self);
        loop {
            match self.resident.try_lock() {
                Ok(guard) => return Ok(self.mark(guard, what)),
                Err(std::sync::TryLockError::Poisoned(p)) => return Ok(self.mark(p.into_inner(), what)),
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(self.held_by());
            }
            let w = lock(&self.wait_mu);
            // Re-check under `wait_mu` so we cannot miss a `notify_all` from `Held::drop`.
            match self.resident.try_lock() {
                Ok(guard) => return Ok(self.mark(guard, what)),
                Err(std::sync::TryLockError::Poisoned(p)) => return Ok(self.mark(p.into_inner(), what)),
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
            let _ = self.released.wait_timeout(w, POLL.min(left));
        }
    }

    /// The resident, waited for as long as it takes (tests or direct callers).
    pub(crate) fn hold(&self, what: &str) -> Held<'_> {
        let guard = self.resident.lock().unwrap_or_else(|e| e.into_inner());
        self.mark(guard, what)
    }

    /// Wait until no walk is in flight. A walk leaves the book after its last write under the state root, so a test that
    /// leaves one behind waits here before it removes that folder.
    #[cfg(test)]
    pub(crate) fn walk_ended(&self) {
        let kept = lock(&self.book);
        drop(self.refill_done.wait_while(kept, |book| book.active.is_some()).unwrap_or_else(|e| e.into_inner()));
    }

    /// Acquire the resident for one bounded step of a background refill, yielding first when a foreground
    /// `hold_within` reader is waiting so the lock is fairly handed back between worktrees.
    fn hold_for_refill(&self, what: &str) -> Held<'_> {
        if self.waiters.load(Ordering::Acquire) > 0 {
            let until = Instant::now() + REFILL_YIELD_MAX;
            let mut w = lock(&self.wait_mu);
            while self.waiters.load(Ordering::Acquire) > 0 {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                w = self.released.wait_timeout(w, POLL.min(left)).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
        self.hold(what)
    }

    /// Run a short operation with the resident lock held, then immediately release it back to waiting readers.
    pub(crate) fn with_resident<T>(&self, what: &str, st: &Settings, f: impl FnOnce(&mut Resident) -> T) -> T {
        let mut held = self.hold_for_refill(what);
        let resident = held.get_or_insert_with(|| Resident::new(st));
        f(resident)
    }

    /// Phase 1 of a kept read yielding the resident lock across nothing but the bookkeeping: a fresh kept answer,
    /// or an armed miss whose [`PendingRun::watched`] says whether the folder watches hold the room — the caller
    /// reads that before choosing what a miss may be answered from (crate::board's `marked_run`).
    pub(crate) fn kept_begin(
        &self,
        what: &str,
        st: &Settings,
        cwd: &Path,
        args: &[&str],
        deps: impl FnOnce() -> Vec<Dep>,
        how: How,
    ) -> Begin {
        self.with_resident(what, st, |resident| resident.kept(st).begin(cwd, args, deps, how))
    }

    /// Phase 2 of a kept read: run a `Begin::Miss` with NO lock held (`gitfiles::answer` or `git.call_exec`),
    /// then commit the result (`Kept::finish`) and release the resident back to waiting readers.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn kept_run_miss(
        &self,
        what: &str,
        st: &Settings,
        git: &Git,
        pending: PendingRun,
        cwd: &Path,
        args: &[&str],
        how: How,
    ) -> Ran {
        struct AbortOnDrop<'a> {
            gate: &'a Gate,
            what: &'a str,
            st: &'a Settings,
            pending: Option<PendingRun>,
        }
        impl Drop for AbortOnDrop<'_> {
            fn drop(&mut self) {
                if let Some(p) = self.pending.take() {
                    self.gate.with_resident(self.what, self.st, |resident| resident.kept(self.st).abort(p));
                }
            }
        }
        let mut guard = AbortOnDrop { gate: self, what, st, pending: Some(pending) };
        let file_bytes = guard.pending.as_ref().expect("set above").file_bytes;
        let (ran, ran_git) = match crate::gitfiles::answer(cwd, args, how, file_bytes) {
            Some(read) => (read, false),
            None => (git.call_exec(cwd, args, how), true),
        };
        let pending = guard.pending.take().expect("set above");
        self.with_resident(what, st, |resident| resident.kept(st).finish(pending, ran, ran_git))
    }

    /// Run one kept git read yielding the resident lock across the actual subprocess/file I/O:
    /// 1. Briefly lock resident to check cache or arm watches (`Kept::begin`), then release.
    /// 2. Execute `gitfiles::answer` or `git.call` with NO lock held.
    /// 3. Briefly lock resident to commit the result (`Kept::finish`), then release.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn kept_run(
        &self,
        what: &str,
        st: &Settings,
        git: &Git,
        cwd: &Path,
        args: &[&str],
        deps: impl FnOnce() -> Vec<Dep>,
        how: How,
    ) -> Ran {
        match self.kept_begin(what, st, cwd, args, deps, how) {
            Begin::Hit(ran) => ran,
            Begin::Miss(pending) => self.kept_run_miss(what, st, git, pending, cwd, args, how),
        }
    }

    /// Who holds the resident (or runs the active refill) now, and since when.
    pub(crate) fn held_by(&self) -> String {
        if let Some(h) = lock(&self.holder).as_ref() {
            return format!("{}, since {} ({:.1}s)", h.what, crate::clock::iso(h.since), h.at.elapsed().as_secs_f64());
        }
        if let Some(r) = lock(&self.book).active.as_ref() {
            return format!("{}, since {} ({:.1}s)", r.what, crate::clock::iso(r.since), r.at.elapsed().as_secs_f64());
        }
        "a reader that has just let go".to_owned()
    }

    /// Lazily load persisted boards once from `<root>/.state/board-cache.json` (never at `Tasks::open`).
    fn ensure_disk_loaded(&self, root: &Path) {
        if lock(&self.book).disk_loaded {
            return;
        }
        let loaded = load_disk_cache(root);
        let mut kept = lock(&self.book);
        if kept.disk_loaded {
            return;
        }
        for (key, board) in loaded {
            kept.boards.entry(key).or_insert(board);
        }
        kept.disk_loaded = true;
    }

    /// Take back the git answers another process saved, once. The file is read before the resident is held.
    fn restore_settled(&self, root: &Path, what: &str, st: &Settings) {
        if std::mem::replace(&mut lock(&self.book).settled_loaded, true) {
            return;
        }
        // fail-open-allow: the file is a copy of what git says; without it git is asked again.
        let Ok(saved) = fleetd_infra::checkpoint::load(&settled_path(root)) else { return };
        let Ok(saved) = serde_json::from_slice::<Saved>(&saved.payload) else { return };
        self.with_resident(what, st, |resident| resident.kept(st).adopt(saved));
    }

    /// Save the git answers a walk added, written after the resident is let go.
    pub(crate) fn save_settled(&self, root: &Path, what: &str, st: &Settings) {
        let Some(saved) = self.with_resident(what, st, |resident| resident.kept(st).take_unsaved()) else { return };
        if let Ok(payload) = serde_json::to_vec(&saved) {
            // fail-open-allow: an unwritten file costs the next process its questions again, never a wrong answer.
            let _ = fleetd_infra::checkpoint::save(&settled_path(root), "fleetd-tasks::boardgate", &[], &payload);
        }
    }

    /// Reserve the single refill slot (or return the already-active refill). If a new slot was reserved,
    /// returns `(active, Some(walk))` so the caller spawns the thread AFTER releasing `self.book` — avoiding
    /// any re-entrant lock in `Walk::drop` if thread creation fails.
    fn reserve_refill(self: &Arc<Self>, kept: &mut Book, key: &Key, actor: Option<&str>) -> (Arc<ActiveRefill>, Option<Walk>) {
        if let Some(active) = kept.active.as_ref() {
            return (Arc::clone(active), None);
        }
        let what = format!(
            "work.list for {} over {}",
            actor.unwrap_or("a caller no seat holds"),
            if key.0.is_empty() { "every project" } else { &key.0 }
        );
        let active = Arc::new(ActiveRefill {
            key: key.clone(),
            what,
            since: crate::clock::now(),
            at: Instant::now(),
            build: Arc::new(Build::default()),
        });
        kept.active = Some(Arc::clone(&active));
        kept.changes.clear();
        let walk = Walk {
            gate: Arc::clone(self),
            active: Arc::clone(&active),
        };
        (active, Some(walk))
    }

    fn spawn_walk(walk: Walk, duty: &Env, st: &Settings) -> bool {
        let (duty, st) = (duty.clone(), st.clone());
        std::thread::Builder::new()
            .name("fleetd-board-walk".into())
            .spawn(move || fleetd_infra::dutyio::fold("fleetd-board-walk", || walk.run(&duty, &st)))
            .is_ok()
    }

    /// `fab work list ARGS` in `cwd` for `actor`, answered within `left` (see the module header).
    pub(crate) fn list(
        self: &Arc<Self>,
        duty: &Env,
        st: &Settings,
        args: &[String],
        cwd: &str,
        actor: Option<&str>,
        left: Duration,
    ) -> Answer {
        let (root, all, json, lane) = match board::question(args, cwd) {
            Ok(question) => question,
            Err(say) => return Answer::of(&say),
        };
        let key: Key = (root, all);
        let seen = |answer: Answer| answer.seen_by(duty, st, json, actor, lane.as_deref());

        // A kept board is the answer at once, whatever its age inside the stale bound: young while its walk is
        // within work.board_kept_s, STALE with its measured age past it, the re-read running behind on the gate's
        // one refill thread. Only a question never walked reaches the wait below.
        self.ensure_disk_loaded(duty.root());
        {
            let mut kept = lock(&self.book);
            if let Some(board) = kept.boards.get(&key).cloned() {
                let age = board.age();
                if age < st.board.fresh_for {
                    drop(kept);
                    return seen(young(&board, age, st, json));
                }
                if board.from_disk || age <= st.board.stale_for {
                    // STALE marks a board that may be old, or one a holder holds up. With work.board_kept_s 0 a
                    // board is never young, yet one walked in this process a moment ago that nobody holds up is
                    // not stale either: it is answered as it is, the mark never wrong in the other direction. A
                    // board from disk keeps its mark, and so does one a holder or a walk in flight holds up. The
                    // slot and the holder are read here, before the refill is reserved: the slot under `kept`, the
                    // holder beside it (never through held_by, which would lock `book` again and deadlock), and
                    // neither after the spawn, whose walk marks the holder at once.
                    let active_none = kept.active.is_none();
                    let holder_none = lock(&self.holder).is_none();
                    let as_it_is = st.board.fresh_for.is_zero()
                        && !board.from_disk
                        && active_none
                        && holder_none
                        && age < st.board.stale_for;
                    let (_, to_spawn) = self.reserve_refill(&mut kept, &key, actor);
                    drop(kept);
                    if let Some(walk) = to_spawn {
                        let _ = Self::spawn_walk(walk, duty, st);
                    }
                    if as_it_is {
                        return seen(young(&board, age, st, json));
                    }
                    return seen(stale_behind(&board, age, &self.held_by(), json));
                }
            }
        }

        let wait = left.saturating_sub(st.board.reply_margin);
        let started = Instant::now();
        let until = started + wait;

        loop {
            let (active, to_spawn) = {
                let mut kept = lock(&self.book);
                if let Some(cur) = kept.active.as_ref() {
                    if cur.key == key {
                        (Arc::clone(cur), None)
                    } else {
                        // Another question's refill is in flight: wait for it to finish within our budget
                        // rather than spawning a second concurrent refill.
                        let rem = until.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        let _ = self.refill_done.wait_timeout(kept, rem);
                        continue;
                    }
                } else {
                    self.reserve_refill(&mut kept, &key, actor)
                }
            };
            if let Some(walk) = to_spawn {
                if !Self::spawn_walk(walk, duty, st) {
                    break;
                }
            }
            let rem = until.saturating_duration_since(Instant::now());
            if let Some(answer) = active.build.wait(rem, json) {
                return seen(answer);
            }
            break;
        }

        let waited = started.elapsed();
        let held_by = self.held_by();
        if let Some(board) = lock(&self.book).boards.get(&key).cloned() {
            return seen(stale(&board, board.age(), waited, &held_by, json));
        }
        Answer::fail(1, &board::warming(waited, &held_by, left))
    }

    /// Persist the latest in-memory boards serialized by `disk_io` (lock order: `disk_io` -> `book`), so an
    /// older walk snapshot can never overwrite a newer `record_lane` write on disk.
    fn persist_boards(&self, root: &Path) {
        let _io = lock(&self.disk_io);
        let entries = snapshot_entries(&lock(&self.book).boards);
        save_disk_cache(root, entries);
    }

    /// Patch only the changed lane in the kept boards (in memory and on disk) after `work.claim` or
    /// `work.release` succeeds, without touching the resident mutex or rescanning any other worktree. The board a refill
    /// in flight ends with gets the same change.
    pub(crate) fn record_lane(&self, root: &Path, change: LaneChange) {
        self.ensure_disk_loaded(root);
        let changed = {
            let mut kept = lock(&self.book);
            let mut changed = false;
            for (key, board) in &mut kept.boards {
                changed |= change.patch(key, board);
            }
            if kept.active.is_some() {
                kept.changes.push(change);
            }
            changed
        };
        if changed {
            self.persist_boards(root);
        }
    }
}

fn patch_json_claim(board: &mut Board, all_flag: bool, claim: &LaneChange) -> bool {
    let LaneChange::Claim { root, lane, branch, path, holder, ttl_s, .. } = claim else { return false };
    let Some(mut doc) = pyjson::loads(board.json.stdout.trim_end()) else {
        return false;
    };
    let PyJson::Object(ref mut fields) = doc else {
        return false;
    };
    let matches_repo = all_flag
        || fields
            .iter()
            .find(|(k, _)| k == "root")
            .is_some_and(|(_, v)| matches!(v, PyJson::Str(r) if r == root));
    if !matches_repo {
        return false;
    }
    let Some((_, PyJson::Array(lanes))) = fields.iter_mut().find(|(k, _)| k == "lanes") else {
        return false;
    };
    let mut updated = false;
    for entry in lanes.iter_mut() {
        let PyJson::Object(ref mut props) = entry else {
            continue;
        };
        let same_lane = props.iter().any(|(k, v)| k == "lane" && matches!(v, PyJson::Str(s) if s == lane));
        let same_path = !all_flag
            || props.iter().any(|(k, v)| k == "path" && matches!(v, PyJson::Str(s) if s == path));
        if same_lane && same_path {
            set_field(props, "branch", PyJson::str(branch));
            set_field(props, "holder", PyJson::str(holder));
            set_field(props, "ttl_s", PyJson::Int(ttl_s.to_string()));
            set_field(props, "path", PyJson::str(path));
            updated = true;
            break;
        }
    }
    if !updated {
        lanes.push(PyJson::Object(vec![
            ("lane".into(), PyJson::str(lane)),
            ("branch".into(), PyJson::str(branch)),
            ("holder".into(), PyJson::str(holder)),
            ("lease".into(), PyJson::Null),
            ("ttl_s".into(), PyJson::Int(ttl_s.to_string())),
            ("clean".into(), PyJson::Bool(true)),
            ("section".into(), PyJson::str("GUARDED")),
            ("path".into(), PyJson::str(path)),
        ]));
    }
    board.json.stdout = format!("{}\n", pyjson::dumps_spaced(&doc));
    true
}

fn patch_json_release(
    board: &mut Board,
    all_flag: bool,
    repo_root: &str,
    lane: &str,
    path: &str,
    retired: bool,
) -> bool {
    let Some(mut doc) = pyjson::loads(board.json.stdout.trim_end()) else {
        return false;
    };
    let PyJson::Object(ref mut fields) = doc else {
        return false;
    };
    let matches_repo = all_flag
        || fields
            .iter()
            .find(|(k, _)| k == "root")
            .is_some_and(|(_, v)| matches!(v, PyJson::Str(r) if r == repo_root));
    if !matches_repo {
        return false;
    }
    let Some((_, PyJson::Array(lanes))) = fields.iter_mut().find(|(k, _)| k == "lanes") else {
        return false;
    };
    let matches = |entry: &PyJson| -> bool {
        let PyJson::Object(props) = entry else {
            return false;
        };
        let same_lane = props.iter().any(|(k, v)| k == "lane" && matches!(v, PyJson::Str(s) if s == lane));
        let same_path = !all_flag || props.iter().any(|(k, v)| k == "path" && matches!(v, PyJson::Str(s) if s == path));
        same_lane && same_path
    };
    if retired {
        if !crate::gone::went(Path::new(path)) {
            return false;
        }
        lanes.retain(|e| !matches(e));
    } else if let Some(PyJson::Object(props)) = lanes.iter_mut().find(|e| matches(e)) {
        set_field(props, "holder", PyJson::Null);
        set_field(props, "lease", PyJson::Null);
        set_field(props, "ttl_s", PyJson::Null);
    }
    board.json.stdout = format!("{}\n", pyjson::dumps_spaced(&doc));
    true
}

fn set_field(props: &mut Vec<(String, PyJson)>, key: &str, value: PyJson) {
    if let Some((_, slot)) = props.iter_mut().find(|(k, _)| k == key) {
        *slot = value;
    } else {
        props.push((key.to_owned(), value));
    }
}

/// One walk on its own thread; dropped (ended or panicked), it releases the single refill slot and wakes waiters.
struct Walk {
    gate: Arc<Gate>,
    active: Arc<ActiveRefill>,
}

impl Walk {
    fn run(&self, duty: &Env, st: &Settings) {
        let (root, all) = &self.active.key;
        // Wait for any current resident holder before beginning the walk (then immediately yield the lock
        // so per-worktree steps release it between worktrees and during subprocess I/O).
        drop(self.gate.hold_for_refill(&self.active.what));
        self.gate.restore_settled(duty.root(), &self.active.what, st);
        let (as_of, began) = (crate::clock::now(), Instant::now());
        // One walk, BOTH renderings: a reader asking for a form no walk had answered does not pay its own walk.
        let walked = board::list_gated(duty, &self.gate, &self.active.what, st, *all, root);
        let mut board = Board { text: walked.text, json: walked.json, as_of, began, from_disk: false };
        if board.text.code == 0 && board.json.code == 0 {
            {
                // `persist_boards` takes `book` again, so this guard ends before it (lock order: disk_io -> book).
                let mut kept = lock(&self.gate.book);
                // A lane claimed or released while the walk ran may have been read before it was.
                for change in std::mem::take(&mut kept.changes) {
                    change.patch(&self.active.key, &mut board);
                }
                if kept.boards.len() >= KEEP_MAX && !kept.boards.contains_key(&self.active.key) {
                    if let Some(oldest) = kept
                        .boards
                        .iter()
                        .min_by(|(_, a), (_, b)| a.as_of.total_cmp(&b.as_of))
                        .map(|(k, _)| k.clone())
                    {
                        kept.boards.remove(&oldest);
                    }
                }
                kept.boards.insert(self.active.key.clone(), board.clone());
            }
            self.gate.persist_boards(duty.root());
        }
        self.gate.save_settled(duty.root(), &self.active.what, st);
        self.finish(board);
    }

    fn release_active(&self) {
        let mut kept = lock(&self.gate.book);
        if kept.active.as_ref().is_some_and(|a| Arc::ptr_eq(a, &self.active)) {
            kept.active = None;
            self.gate.refill_done.notify_all();
        }
    }

    fn finish(&self, board: Board) {
        // Clear the single-flight slot BEFORE waking `build.wait` callers so a follow-up `work.list`
        // for the same key cannot join an already-finished walk when `Walk::drop` is delayed under load.
        self.release_active();
        *lock(&self.active.build.done) = Some(board);
        self.active.build.ended.notify_all();
    }
}

impl Drop for Walk {
    fn drop(&mut self) {
        self.release_active();
    }
}

/// A board young enough to be the answer, with one stderr line that says when its rooms were read.
fn young(board: &Board, age: Duration, st: &Settings, json: bool) -> Answer {
    let mut answer = board.answer(json).clone();
    answer.stderr.push_str(&format!(
        "fab work: rooms read {} ({}s ago), claims read now; read again {}s after that\n",
        crate::clock::iso(board.as_of),
        age.as_secs(),
        st.board.fresh_for.as_secs()
    ));
    answer
}

/// The last good board, marked STALE: one stderr line, and a `--json` board's own `stale` member.
fn stale(board: &Board, age: Duration, waited: Duration, held_by: &str, json: bool) -> Answer {
    stale_marked(
        board,
        age,
        held_by,
        &format!(
            "fab work: lane board STALE — the last board walked for this read, as of {} ({}s old): {held_by} holds the board's kept git answers, and this read's own walk did not end in the {}ms it waited; ask again for a fresh one",
            crate::clock::iso(board.as_of),
            age.as_secs(),
            waited.as_millis()
        ),
        json,
    )
}

/// A kept board past `work.board_kept_s`, answered at once while its re-read runs behind on the gate's one refill
/// thread: the same STALE mark, saying the fresh walk is the one behind this answer.
fn stale_behind(board: &Board, age: Duration, held_by: &str, json: bool) -> Answer {
    stale_marked(
        board,
        age,
        held_by,
        &format!(
            "fab work: lane board STALE — the last board walked for this question, as of {} ({}s old): {held_by} holds the board's kept git answers, and the walk refreshing it runs behind this answer; ask again once it lands",
            crate::clock::iso(board.as_of),
            age.as_secs(),
        ),
        json,
    )
}

/// The board's answer with its age marked: the `stale` member a `--json` board carries, and `line` on stderr.
fn stale_marked(board: &Board, age: Duration, held_by: &str, line: &str, json: bool) -> Answer {
    let as_of = crate::clock::iso(board.as_of);
    let age_s = age.as_secs();
    let mut answer = board.answer(json).clone();
    if let Some(mut doc) = pyjson::loads(answer.stdout.trim_end()).filter(|d| matches!(d, PyJson::Object(_))) {
        doc.set(
            "stale",
            PyJson::obj([
                ("as_of", PyJson::str(&as_of)),
                ("age_s", PyJson::int(age_s as i64)),
                ("held_by", PyJson::str(held_by)),
            ]),
        );
        answer.stdout = format!("{}\n", pyjson::dumps_spaced(&doc));
    }
    answer.stderr.push_str(line);
    answer.stderr.push('\n');
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_resident_names_its_holder_and_lets_go_of_the_record_when_dropped() {
        let gate = Gate::default();
        let held = gate.hold_within(Duration::ZERO, "work.claim for seat-x").unwrap();
        let why = gate.hold_within(Duration::from_millis(20), "work.list for seat-y").err().unwrap();
        assert!(why.starts_with("work.claim for seat-x, since ") && why.ends_with("s)"), "{why}");
        drop(held);
        assert_eq!(gate.held_by(), "a reader that has just let go");
        assert!(gate.hold_within(Duration::ZERO, "work.list for seat-y").is_ok());
    }

    #[test]
    fn a_stale_json_board_carries_its_age_and_holder_and_every_member_it_had() {
        let board = Board {
            text: Answer { stdout: "GUARDED lane rooms\n".into(), stderr: String::new(), code: 0 },
            json: Answer { stdout: "{\"seat\": \"seat-x\", \"lanes\": []}\n".into(), stderr: String::new(), code: 0 },
            as_of: 0.0,
            began: Instant::now(),
            from_disk: false,
        };
        let said = stale(&board, Duration::from_secs(7), Duration::from_millis(1400), "work.list for seat-y, since x (7.0s)", true);
        assert_eq!(said.code, 0);
        assert_eq!(
            said.stdout,
            "{\"seat\": \"seat-x\", \"lanes\": [], \"stale\": {\"as_of\": \"1970-01-01T00:00:00Z\", \"age_s\": 7, \"held_by\": \"work.list for seat-y, since x (7.0s)\"}}\n"
        );
        assert!(said.stderr.contains("STALE") && said.stderr.contains("(7s old)") && said.stderr.contains("1400ms"), "{}", said.stderr);
    }

    #[test]
    fn walk_clears_active_slot_before_waking_waiters() {
        let gate = Arc::new(Gate::default());
        // A walk is keyed by the question every seat shares, a checkout and its scope; who asked only names its holder.
        let key: Key = ("/repo".into(), false);
        let (active, walk) = {
            let mut kept = lock(&gate.book);
            gate.reserve_refill(&mut kept, &key, Some("seat-a"))
        };
        let walk = walk.expect("first refill reserves the slot");
        let done = || Board {
            text: Answer { stdout: String::new(), stderr: String::new(), code: 0 },
            json: Answer { stdout: "{}".into(), stderr: String::new(), code: 0 },
            as_of: 0.0,
            began: Instant::now(),
            from_disk: false,
        };
        // Finish without dropping `walk` yet (simulating preemption before `Walk::drop` under load).
        walk.finish(done());
        assert!(active.build.wait(Duration::ZERO, false).is_some(), "waiter sees the finished answer");
        assert!(
            lock(&gate.book).active.is_none(),
            "active slot must already be cleared before Walk::drop so a follow-up list starts a fresh walk"
        );
        let (active2, walk2) = {
            let mut kept = lock(&gate.book);
            gate.reserve_refill(&mut kept, &key, Some("seat-a"))
        };
        assert!(walk2.is_some(), "follow-up list must reserve a new walk rather than joining the finished one");
        assert!(!Arc::ptr_eq(&active, &active2));
        // Late Drop of the finished walk must not clear the newer active walk.
        drop(walk);
        assert!(
            lock(&gate.book).active.as_ref().is_some_and(|a| Arc::ptr_eq(a, &active2)),
            "late Walk::drop of finished walk must not disturb a newer active walk"
        );
        drop(walk2);
        assert!(lock(&gate.book).active.is_none());
    }

    #[test]
    fn out_of_order_release_after_claim_does_not_drop_live_room() {
        let dir = std::env::temp_dir().join(format!("boardgate-ooo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        let room = dir.join("proj-wt/room-2");
        std::fs::create_dir_all(&room).unwrap();
        let root = dir.join("proj").display().to_string();
        let room_str = room.display().to_string();
        let now = crate::clock::now();

        let gate = Gate::default();
        let key: Key = (root.clone(), false);
        let initial_json = format!(
            "{}\n",
            serde_json::json!({
                "seat": serde_json::Value::Null,
                "root": root,
                "lanes": [{
                    "lane": "room-2",
                    "branch": "lane/room-2",
                    "holder": "seat-a",
                    "lease": serde_json::Value::Null,
                    "ttl_s": 100,
                    "clean": true,
                    "section": "GUARDED",
                    "path": room_str,
                }]
            })
        );
        let initial_text = format!("GUARDED lane rooms — claims and leases apply (read from {root}):\n");
        {
            let mut kept = lock(&gate.book);
            kept.boards.insert(
                key.clone(),
                Board {
                    text: Answer { stdout: initial_text, stderr: String::new(), code: 0 },
                    json: Answer { stdout: initial_json, stderr: String::new(), code: 0 },
                    as_of: now,
                    began: Instant::now(),
                    from_disk: false,
                },
            );
        }

        // Simulate seat-b's Claim arriving at record_lane before seat-a's earlier Release { retired: true }.
        gate.record_lane(
            &dir,
            LaneChange::Claim {
                root: root.clone(),
                lane: "room-2".into(),
                branch: "lane/room-2".into(),
                path: room_str.clone(),
                holder: "seat-b".into(),
                ttl_s: 600,
                moved: ("2".into(), "1".into()),
            },
        );
        gate.record_lane(
            &dir,
            LaneChange::Release {
                root: root.clone(),
                lane: "room-2".into(),
                path: room_str.clone(),
                retired: true,
            },
        );

        {
            let kept = lock(&gate.book);
            let board = kept.boards.get(&key).expect("kept board");
            let doc: serde_json::Value = serde_json::from_str(&board.json.stdout).unwrap();
            let lanes = doc["lanes"].as_array().unwrap();
            assert_eq!(lanes.len(), 1, "live recreated room must not be dropped from json board: {doc}");
            assert_eq!(lanes[0]["holder"], serde_json::json!("seat-b"), "late release must not wipe live holder: {doc}");

            assert!(
                board.text.stdout.contains("GUARDED room-2") && board.text.stdout.contains("+2/-1"),
                "live recreated room must not be dropped from text board: {}",
                board.text.stdout
            );
        }

        // Once the room is genuinely gone, Release { retired: true } drops it from both boards, its marked folder or not.
        std::fs::remove_dir_all(&room).unwrap();
        crate::gone::leave(Path::new(&root), &room, 24);
        assert!(crate::gone::is(&room));
        gate.record_lane(
            &dir,
            LaneChange::Release {
                root,
                lane: "room-2".into(),
                path: room_str,
                retired: true,
            },
        );
        let kept = lock(&gate.book);
        let board = kept.boards.get(&key).expect("kept board");
        let doc: serde_json::Value = serde_json::from_str(&board.json.stdout).unwrap();
        assert_eq!(doc["lanes"].as_array().unwrap().len(), 0, "actually retired room should be dropped: {doc}");
        assert!(
            !board.text.stdout.contains("GUARDED room-2"),
            "actually retired room should be dropped from text board: {}",
            board.text.stdout
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
