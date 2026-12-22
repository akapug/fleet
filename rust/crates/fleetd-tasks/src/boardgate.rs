//! A `fab work list` never walks on the front's thread. Its walk runs on a thread of its own, through the resident's kept
//! git answers (`crate::kept`), yielding the resident lock between worktrees (and during every per-worktree subprocess)
//! so no reader is stalled for a whole multi-worktree scan. At most ONE refill runs at a time across the gate; concurrent
//! reads either join the in-flight walk for the same question or serve their last kept board marked STALE with its age.
//!
//! Completed boards are persisted atomically (unsynced temp + rename, `0o600`) to `<state>/.state/board-cache.json`.
//! On cold start (fresh process with an empty in-memory cache), if a persisted board exists for the question and its
//! walk began within `work.board_kept_s` plus `work.board_stale_max_s` (wall clock), it is served immediately with
//! its measured age while triggering a single background refill to refresh it; an older one is never served.
//! What named commits say is saved beside it, at most once per walk, and the first walk of a process takes it back.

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
/// Persisted board snapshot version and bounded read size.
const DISK_VERSION: u32 = 1;
const DISK_FILE: &str = "board-cache.json";
const DISK_READ_MAX: u64 = 16 << 20;
/// The kept git answers about named commits (`crate::kept::Saved`), beside it.
const SETTLED_FILE: &str = "board-settled.ckpt";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Answer {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

impl Answer {
    fn of(say: &crate::verbs::Say) -> Answer {
        Answer { stdout: say.stdout(), stderr: say.stderr(), code: say.code }
    }

    fn fail(code: i32, line: &str) -> Answer {
        Answer { stdout: String::new(), stderr: format!("{line}\n"), code }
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
    done: Mutex<Option<Answer>>,
    ended: Condvar,
}

impl Build {
    fn wait(&self, wait: Duration) -> Option<Answer> {
        let until = Instant::now() + wait;
        let mut done = lock(&self.done);
        loop {
            if let Some(answer) = done.as_ref() {
                return Some(answer.clone());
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

type Key = (String, Option<String>, Vec<String>);
/// The custody book's identity, `(dev, ino, size, mtime ns, ctime ns)`, None when absent or unreadable.
type BookStat = Option<(u64, u64, u64, i64, i64)>;

/// The last board a question was answered, from a walk that ended exit 0 (in memory or loaded from disk).
#[derive(Clone)]
struct Board {
    answer: Answer,
    /// When its walk began: wall clock for the line and for disk-loaded age.
    as_of: f64,
    /// Monotonic instant when the walk began in this process (not meaningful when `from_disk` is true).
    began: Instant,
    book: BookStat,
    /// True when loaded from `<state>/.state/board-cache.json` and not yet refreshed in this process.
    from_disk: bool,
}

impl Board {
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
    /// Incremented whenever `work.claim` or `work.release` patches the kept snapshot, so an older
    /// in-flight refill cannot overwrite a newer lane mutation.
    mutation_rev: u64,
}

#[derive(Serialize, Deserialize)]
struct DiskCache {
    version: u32,
    entries: Vec<DiskEntry>,
}

#[derive(Serialize, Deserialize)]
struct DiskEntry {
    cwd: String,
    actor: Option<String>,
    args: Vec<String>,
    stdout: String,
    stderr: String,
    code: i32,
    as_of: f64,
    book: BookStat,
}

/// Lane metadata supplied by `work.claim` to update only that lane in the kept snapshot.
pub(crate) struct LaneClaimUpdate<'a> {
    pub root: &'a str,
    pub lane: &'a str,
    pub branch: &'a str,
    pub path: &'a str,
    pub holder: &'a str,
    pub lease: &'a str,
    pub ttl_s: u64,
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
    refill_done: Condvar,
}

fn book_stat_path(root: &Path, st: &Settings) -> BookStat {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(root.join(&st.claims_file)).ok()?;
    Some((
        m.dev(),
        m.ino(),
        m.size(),
        m.mtime() * 1_000_000_000 + m.mtime_nsec(),
        m.ctime() * 1_000_000_000 + m.ctime_nsec(),
    ))
}

fn book_stat(duty: &Env, st: &Settings) -> BookStat {
    book_stat_path(duty.root(), st)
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
        .filter(|e| e.code == 0 && e.as_of.is_finite())
        .map(|e| {
            let key = (e.cwd, e.actor, e.args);
            let board = Board {
                answer: Answer { stdout: e.stdout, stderr: e.stderr, code: e.code },
                as_of: e.as_of,
                began: now,
                book: e.book,
                from_disk: true,
            };
            (key, board)
        })
        .collect()
}

fn snapshot_entries(boards: &HashMap<Key, Board>) -> Vec<DiskEntry> {
    let mut rows: Vec<(&Key, &Board)> = boards.iter().filter(|(_, b)| b.answer.code == 0).collect();
    rows.sort_by(|a, b| b.1.as_of.total_cmp(&a.1.as_of));
    rows.truncate(KEEP_MAX);
    rows.into_iter()
        .map(|((cwd, actor, args), b)| DiskEntry {
            cwd: cwd.clone(),
            actor: actor.clone(),
            args: args.clone(),
            stdout: b.answer.stdout.clone(),
            stderr: b.answer.stderr.clone(),
            code: b.answer.code,
            as_of: b.as_of,
            book: b.book,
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
        let pending = self.with_resident(what, st, |resident| resident.kept(st).begin(cwd, args, deps, how));
        let pending = match pending {
            Begin::Hit(ran) => return ran,
            Begin::Miss(pending) => pending,
        };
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
            None => (git.call(cwd, args, how), true),
        };
        let pending = guard.pending.take().expect("set above");
        self.with_resident(what, st, |resident| resident.kept(st).finish(pending, ran, ran_git))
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
    fn save_settled(&self, root: &Path, what: &str, st: &Settings) {
        let Some(saved) = self.with_resident(what, st, |resident| resident.kept(st).take_unsaved()) else { return };
        if let Ok(payload) = serde_json::to_vec(&saved) {
            // fail-open-allow: an unwritten file costs the next process its questions again, never a wrong answer.
            let _ = fleetd_infra::checkpoint::save(&settled_path(root), "fleetd-tasks::boardgate", &[], &payload);
        }
    }

    /// Reserve the single refill slot (or return the already-active refill). If a new slot was reserved,
    /// returns `(active, Some(walk))` so the caller spawns the thread AFTER releasing `self.book` — avoiding
    /// any re-entrant lock in `Walk::drop` if thread creation fails.
    fn reserve_refill(self: &Arc<Self>, kept: &mut Book, key: &Key) -> (Arc<ActiveRefill>, Option<Walk>) {
        if let Some(active) = kept.active.as_ref() {
            return (Arc::clone(active), None);
        }
        let what = format!(
            "work.list for {} over {}",
            key.1.as_deref().unwrap_or("a caller no seat holds"),
            key.0
        );
        let active = Arc::new(ActiveRefill {
            key: key.clone(),
            what,
            since: crate::clock::now(),
            at: Instant::now(),
            build: Arc::new(Build::default()),
        });
        kept.active = Some(Arc::clone(&active));
        let walk = Walk {
            gate: Arc::clone(self),
            active: Arc::clone(&active),
            start_rev: kept.mutation_rev,
        };
        (active, Some(walk))
    }

    fn spawn_walk(walk: Walk, duty: &Env, st: &Settings) -> bool {
        let (duty, st) = (duty.clone(), st.clone());
        std::thread::Builder::new()
            .name("fleetd-board-walk".into())
            .spawn(move || walk.run(&duty, &st))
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
        if let Some(say) = board::stops(args) {
            return Answer::of(&say);
        }
        let key: Key = (cwd.to_owned(), actor.map(str::to_owned), args.to_vec());
        let book = book_stat(duty, st);
        let json = args.iter().any(|a| a == "--json");

        // Cold start: lazily load persisted boards once, and if a persisted answer exists for this question
        // (or a persisted `--json` board for the same `(cwd, args)` adapted safely without leaking lease tokens),
        // serve it immediately with its measured age while triggering a single background refill.
        self.ensure_disk_loaded(duty.root());
        {
            let mut kept = lock(&self.book);
            let candidate = kept
                .boards
                .get(&key)
                .filter(|b| b.from_disk && b.age() <= st.board.stale_for && (!json || b.book == book))
                .cloned()
                .or_else(|| {
                    json.then(|| find_adapted_json(&kept.boards, cwd, actor, args, book, true, st.board.stale_for)).flatten()
                });
            if let Some(board) = candidate {
                let (active, to_spawn) = self.reserve_refill(&mut kept, &key);
                drop(kept);
                let spawned = to_spawn.is_none_or(|w| Self::spawn_walk(w, duty, st));
                let held_by = if spawned {
                    format!("{}, since {} ({:.1}s)", active.what, crate::clock::iso(active.since), active.at.elapsed().as_secs_f64())
                } else {
                    "cold start background refill".to_owned()
                };
                let age = board.age();
                return stale(&board, age, Duration::ZERO, &held_by);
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
                    self.reserve_refill(&mut kept, &key)
                }
            };
            if let Some(walk) = to_spawn {
                if !Self::spawn_walk(walk, duty, st) {
                    break;
                }
            }
            let rem = until.saturating_duration_since(Instant::now());
            if let Some(answer) = active.build.wait(rem) {
                return answer;
            }
            break;
        }

        let waited = started.elapsed();
        let held_by = self.held_by();
        let kept = lock(&self.book);
        if let Some(board) = kept.boards.get(&key) {
            let age = board.age();
            if age <= st.board.stale_for && (!json || board.book == book) {
                return stale(board, age, waited, &held_by);
            }
        } else if json {
            if let Some(board) = find_adapted_json(&kept.boards, cwd, actor, args, book, false, st.board.stale_for) {
                let age = board.age();
                if age <= st.board.stale_for {
                    return stale(&board, age, waited, &held_by);
                }
            }
        }
        Answer::fail(1, &board::warming(waited, &held_by))
    }

    /// Patch ONLY the claimed lane in kept `--json` boards (in memory and on disk) after `work.claim` succeeds,
    /// without touching the resident mutex or rescanning any other worktree.
    pub(crate) fn record_lane_claim(&self, root: &Path, st: &Settings, update: &LaneClaimUpdate<'_>) {
        self.ensure_disk_loaded(root);
        let new_book = book_stat_path(root, st);
        let entries = {
            let mut kept = lock(&self.book);
            kept.mutation_rev = kept.mutation_rev.wrapping_add(1);
            let mut changed = false;
            for ((_, actor, args), board) in &mut kept.boards {
                if !args.iter().any(|a| a == "--json") {
                    continue;
                }
                let all_flag = args.iter().any(|a| a == "--all");
                if patch_json_claim(board, actor.as_deref(), all_flag, update) {
                    board.book = new_book;
                    changed = true;
                }
            }
            changed.then(|| snapshot_entries(&kept.boards))
        };
        if let Some(entries) = entries {
            save_disk_cache(root, entries);
        }
    }

    /// Patch ONLY the released lane in kept `--json` boards (in memory and on disk) after `work.release` succeeds.
    pub(crate) fn record_lane_release(
        &self,
        root: &Path,
        st: &Settings,
        repo_root: &str,
        lane: &str,
        path: &str,
        retired: bool,
    ) {
        self.ensure_disk_loaded(root);
        let new_book = book_stat_path(root, st);
        let entries = {
            let mut kept = lock(&self.book);
            kept.mutation_rev = kept.mutation_rev.wrapping_add(1);
            let mut changed = false;
            for ((_, _, args), board) in &mut kept.boards {
                if !args.iter().any(|a| a == "--json") {
                    continue;
                }
                let all_flag = args.iter().any(|a| a == "--all");
                if patch_json_release(board, all_flag, repo_root, lane, path, retired) {
                    board.book = new_book;
                    changed = true;
                }
            }
            changed.then(|| snapshot_entries(&kept.boards))
        };
        if let Some(entries) = entries {
            save_disk_cache(root, entries);
        }
    }
}

fn patch_json_claim(board: &mut Board, actor: Option<&str>, all_flag: bool, update: &LaneClaimUpdate<'_>) -> bool {
    let Some(mut doc) = pyjson::loads(board.answer.stdout.trim_end()) else {
        return false;
    };
    let PyJson::Object(ref mut fields) = doc else {
        return false;
    };
    let matches_repo = all_flag
        || fields
            .iter()
            .find(|(k, _)| k == "root")
            .is_some_and(|(_, v)| matches!(v, PyJson::Str(r) if r == update.root));
    if !matches_repo {
        return false;
    }
    let Some((_, PyJson::Array(lanes))) = fields.iter_mut().find(|(k, _)| k == "lanes") else {
        return false;
    };
    let own_lease = if actor == Some(update.holder) {
        PyJson::str(update.lease)
    } else {
        PyJson::Null
    };
    let mut updated = false;
    for entry in lanes.iter_mut() {
        let PyJson::Object(ref mut props) = entry else {
            continue;
        };
        let same_lane = props.iter().any(|(k, v)| k == "lane" && matches!(v, PyJson::Str(s) if s == update.lane));
        let same_path = !all_flag
            || props.iter().any(|(k, v)| k == "path" && matches!(v, PyJson::Str(s) if s == update.path));
        if same_lane && same_path {
            set_field(props, "branch", PyJson::str(update.branch));
            set_field(props, "holder", PyJson::str(update.holder));
            set_field(props, "lease", own_lease.clone());
            set_field(props, "ttl_s", PyJson::Int(update.ttl_s.to_string()));
            set_field(props, "path", PyJson::str(update.path));
            updated = true;
            break;
        }
    }
    if !updated {
        lanes.push(PyJson::Object(vec![
            ("lane".into(), PyJson::str(update.lane)),
            ("branch".into(), PyJson::str(update.branch)),
            ("holder".into(), PyJson::str(update.holder)),
            ("lease".into(), own_lease),
            ("ttl_s".into(), PyJson::Int(update.ttl_s.to_string())),
            ("clean".into(), PyJson::Bool(true)),
            ("section".into(), PyJson::str("GUARDED")),
            ("path".into(), PyJson::str(update.path)),
        ]));
    }
    board.answer.stdout = format!("{}\n", pyjson::dumps_spaced(&doc));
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
    let Some(mut doc) = pyjson::loads(board.answer.stdout.trim_end()) else {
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
        lanes.retain(|e| !matches(e));
    } else if let Some(PyJson::Object(props)) = lanes.iter_mut().find(|e| matches(e)) {
        set_field(props, "holder", PyJson::Null);
        set_field(props, "lease", PyJson::Null);
        set_field(props, "ttl_s", PyJson::Null);
    }
    board.answer.stdout = format!("{}\n", pyjson::dumps_spaced(&doc));
    true
}

fn set_field(props: &mut Vec<(String, PyJson)>, key: &str, value: PyJson) {
    if let Some((_, slot)) = props.iter_mut().find(|(k, _)| k == key) {
        *slot = value;
    } else {
        props.push((key.to_owned(), value));
    }
}

/// Find the newest kept `--json` board for `(cwd, args)` from another actor and adapt it safely for `actor`:
/// rewrites `"seat"` to `actor` and scrubs every lane's `"lease"` to `null` so no other seat's lease token leaks.
fn find_adapted_json(
    boards: &HashMap<Key, Board>,
    cwd: &str,
    actor: Option<&str>,
    args: &[String],
    book: BookStat,
    only_from_disk: bool,
    stale_for: Duration,
) -> Option<Board> {
    let best = boards
        .iter()
        .filter(|((c, _, a), b)| {
            c == cwd && a.as_slice() == args && b.book == book && (!only_from_disk || b.from_disk) && b.age() <= stale_for
        })
        .max_by(|(_, a), (_, b)| a.as_of.total_cmp(&b.as_of))
        .map(|(_, b)| b.clone())?;
    let mut doc = pyjson::loads(best.answer.stdout.trim_end())?;
    let PyJson::Object(ref mut fields) = doc else {
        return None;
    };
    set_field(fields, "seat", PyJson::opt(actor));
    if let Some((_, PyJson::Array(lanes))) = fields.iter_mut().find(|(k, _)| k == "lanes") {
        for lane in lanes.iter_mut() {
            if let PyJson::Object(ref mut props) = lane {
                set_field(props, "lease", PyJson::Null);
            }
        }
    }
    let mut adapted = best;
    adapted.answer.stdout = format!("{}\n", pyjson::dumps_spaced(&doc));
    Some(adapted)
}

/// One walk on its own thread; dropped (ended or panicked), it releases the single refill slot and wakes waiters.
struct Walk {
    gate: Arc<Gate>,
    active: Arc<ActiveRefill>,
    start_rev: u64,
}

impl Walk {
    fn run(&self, duty: &Env, st: &Settings) {
        let (cwd, actor, args) = &self.active.key;
        // Wait for any current resident holder before beginning the walk (then immediately yield the lock
        // so per-worktree steps release it between worktrees and during subprocess I/O).
        drop(self.gate.hold_for_refill(&self.active.what));
        self.gate.restore_settled(duty.root(), &self.active.what, st);
        let (as_of, began, book) = (crate::clock::now(), Instant::now(), book_stat(duty, st));
        let answer = Answer::of(&board::list_gated(
            duty,
            &self.gate,
            &self.active.what,
            st,
            args,
            cwd,
            actor.as_deref(),
        ));
        let mut to_persist = None;
        if answer.code == 0 {
            let mut kept = lock(&self.gate.book);
            // Do not overwrite a newer post-claim/post-release patched board with a pre-mutation walk.
            if kept.mutation_rev == self.start_rev {
                // A board loaded from disk ages by the wall clock and leaves at the same bound as one walked here.
                kept.boards.retain(|_, b| b.age() <= st.board.stale_for);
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
                kept.boards.insert(
                    self.active.key.clone(),
                    Board {
                        answer: answer.clone(),
                        as_of,
                        began,
                        book,
                        from_disk: false,
                    },
                );
                to_persist = Some(snapshot_entries(&kept.boards));
            }
        }
        if let Some(entries) = to_persist {
            save_disk_cache(duty.root(), entries);
        }
        self.gate.save_settled(duty.root(), &self.active.what, st);
        *lock(&self.active.build.done) = Some(answer);
        self.active.build.ended.notify_all();
    }
}

impl Drop for Walk {
    fn drop(&mut self) {
        let mut kept = lock(&self.gate.book);
        if kept.active.as_ref().is_some_and(|a| Arc::ptr_eq(a, &self.active)) {
            kept.active = None;
        }
        self.gate.refill_done.notify_all();
    }
}

/// The last good board, marked STALE: one stderr line, and a `--json` board's own `stale` member.
fn stale(board: &Board, age: Duration, waited: Duration, held_by: &str) -> Answer {
    let as_of = crate::clock::iso(board.as_of);
    let age_s = age.as_secs();
    let line = format!(
        "fab work: lane board STALE — the last board walked for this read, as of {as_of} ({age_s}s old): {held_by} holds the board's kept git answers, and this read's own walk did not end in the {}ms it waited; ask again for a fresh one",
        waited.as_millis()
    );
    let mut answer = board.answer.clone();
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
    answer.stderr.push_str(&line);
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
            answer: Answer { stdout: "{\"seat\": \"seat-x\", \"lanes\": []}\n".into(), stderr: String::new(), code: 0 },
            as_of: 0.0,
            began: Instant::now(),
            book: None,
            from_disk: false,
        };
        let said = stale(&board, Duration::from_secs(7), Duration::from_millis(1400), "work.list for seat-y, since x (7.0s)");
        assert_eq!(said.code, 0);
        assert_eq!(
            said.stdout,
            "{\"seat\": \"seat-x\", \"lanes\": [], \"stale\": {\"as_of\": \"1970-01-01T00:00:00Z\", \"age_s\": 7, \"held_by\": \"work.list for seat-y, since x (7.0s)\"}}\n"
        );
        assert!(said.stderr.contains("STALE") && said.stderr.contains("(7s old)") && said.stderr.contains("1400ms"), "{}", said.stderr);
    }
}
