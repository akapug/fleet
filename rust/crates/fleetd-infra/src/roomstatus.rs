//! The key is what an add, a commit or a checkout moves ([`stat_key`]). An unstaged edit or a new file moves none of it,
//! so an answer also has an age: [`CLEAN_HOLD`] for "clean" (a room with unsaved work must not stay taken for clean),
//! longer for "dirty", which gives nothing away. Who decides on the answer asks inside [`fresh`]. A read that fails is
//! never kept.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::fs::read_regular;

/// The asks of one room come one to eight seconds apart, so ten seconds answers most of them.
pub const CLEAN_HOLD: Duration = Duration::from_secs(10);

/// The shipped `lane_ledger.dirty_max_age_s`.
pub const DIRTY_HOLD: Duration = Duration::from_secs(60);

/// The most rooms one keeper holds; past it the oldest goes.
const ROOMS_MAX: usize = 512;

/// (dev, inode, size, mtime_ns) of the git dir's `index` and `HEAD` and of the ref HEAD names (or `packed-refs`).
pub type StatKey = [(u64, u64, u64, i128); 3];

/// The worktree's git dir: `.git` itself, or the `gitdir:` a linked worktree's `.git` file names.
fn git_dir_of(worktree: &Path) -> Option<PathBuf> {
    let dot = worktree.join(".git");
    if dot.is_dir() {
        return Some(dot);
    }
    let text = String::from_utf8(read_regular(&dot).ok()?).ok()?;
    let named = text.lines().find_map(|l| l.strip_prefix("gitdir:")).map(str::trim).filter(|s| !s.is_empty())?;
    let named = Path::new(named);
    Some(if named.is_absolute() { named.to_path_buf() } else { worktree.join(named) })
}

/// What an add, a commit or a checkout in `worktree` moves. None: not readable as a worktree.
pub fn stat_key(worktree: &Path) -> Option<StatKey> {
    let dir = git_dir_of(worktree)?;
    let stamp = |path: &Path| {
        std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino(), m.size(), i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec())))
    };
    let head = String::from_utf8(read_regular(&dir.join("HEAD")).ok()?).ok()?;
    // A linked worktree keeps its refs in the common dir its `commondir` file names.
    let common = read_regular(&dir.join("commondir"))
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .map(|c| c.trim().to_owned())
        .filter(|c| !c.is_empty())
        .map(|c| if Path::new(&c).is_absolute() { PathBuf::from(c) } else { dir.join(c) })
        .unwrap_or_else(|| dir.clone());
    let named = head.strip_prefix("ref:").map(str::trim).filter(|r| r.starts_with("refs/"));
    let tip = named.and_then(|r| stamp(&common.join(r))).or_else(|| stamp(&common.join("packed-refs"))).unwrap_or_default();
    Some([stamp(&dir.join("index")).unwrap_or_default(), stamp(&dir.join("HEAD"))?, tip])
}

thread_local! {
    static FRESH: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f` with no kept answer used on this thread: for a decision that gives a room away or ends a lane.
pub fn fresh<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            FRESH.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(FRESH.with(|c| c.replace(true)));
    f()
}

/// The answers of one question, a room each.
pub struct Kept<T>(Mutex<BTreeMap<PathBuf, (StatKey, Instant, T)>>);

impl<T: Clone> Default for Kept<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Clone> Kept<T> {
    pub const fn new() -> Self {
        Kept(Mutex::new(BTreeMap::new()))
    }

    /// The answer for `room`: the kept one while its key stands and it is younger than `hold` of it, else what `ask` says.
    pub fn get<E>(&self, room: &Path, hold: impl Fn(&T) -> Duration, ask: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        // Read before asking: a change made while git runs moves the key past the one kept.
        let key = stat_key(room);
        if !FRESH.with(Cell::get) {
            let held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((was, at, value)) = held.get(room) {
                if Some(was) == key.as_ref() && at.elapsed() < hold(value) {
                    return Ok(value.clone());
                }
            }
        }
        let at = Instant::now();
        let value = ask()?;
        if let Some(key) = key {
            let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if held.len() >= ROOMS_MAX && !held.contains_key(room) {
                if let Some(oldest) = held.iter().min_by_key(|(_, (_, at, _))| *at).map(|(d, _)| d.clone()) {
                    held.remove(&oldest);
                }
            }
            held.insert(room.to_path_buf(), (key, at, value.clone()));
        }
        Ok(value)
    }
}
