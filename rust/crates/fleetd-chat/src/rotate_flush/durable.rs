//! One clock for all dirty chat journals. Keep the actual file, not today's name:
//! midnight and replacement can both leave more than one inode to sync.
use std::collections::BTreeMap;
use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(1);
type Key = (u64, u64);
type Batch = BTreeMap<Key, Dirty>;

struct Dirty {
    file: File,
    journal: File,
    estate: File,
}

impl Dirty {
    fn new(path: &Path, file: File) -> io::Result<Self> {
        fn directory(path: &Path) -> io::Result<File> {
            let dir = fleetd_infra::fs::open_no_follow(path, OpenOptions::new().read(true), true)?;
            if !dir.metadata()?.is_dir() { return Err(io::ErrorKind::NotADirectory.into()); }
            Ok(dir)
        }
        let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        Ok(Self { file, journal: directory(dir)?, estate: directory(dir.parent().unwrap_or(Path::new(".")))? })
    }

    fn sync(&self) -> io::Result<()> {
        #[cfg(test)]
        if FAIL_SYNC.get() { return Err(io::Error::other("injected journal sync failure")); }
        self.file.sync_data()?;
        // Even an existing name may just have been created by another poster,
        // or a retry may be here precisely because a directory sync failed.
        self.journal.sync_all()?;
        self.estate.sync_all()
    }
}

#[cfg(test)]
thread_local! { pub(super) static FAIL_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

#[derive(Default)]
struct State {
    pending: Batch,
    deadline: Option<Instant>,
    flushing: bool,
    writes: u64,
}

impl State {
    fn take(&mut self) -> Batch {
        self.deadline = None;
        self.flushing = true;
        std::mem::take(&mut self.pending)
    }
}

#[derive(Default)]
struct Queue {
    state: Mutex<State>,
    changed: Condvar,
}

impl Queue {
    fn enqueue(&self, key: Key, dirty: Dirty, written: Instant) {
        let mut state = self.state.lock().unwrap();
        state.writes = state.writes.wrapping_add(1);
        let due = written + WINDOW;
        if state.deadline.is_none_or(|d| due < d) {
            state.deadline = Some(due);
            self.changed.notify_one();
        }
        // Drop redundant descriptors outside the lock, too.
        if let std::collections::btree_map::Entry::Vacant(e) = state.pending.entry(key) {
            e.insert(dirty);
        }
    }

    fn flush(&self, batch: Batch) -> io::Result<()> {
        let mut error = None;
        for (key, dirty) in batch {
            if let Err(e) = dirty.sync() {
                self.enqueue(key, dirty, Instant::now());
                error = Some(e);
            }
        }
        self.state.lock().unwrap().flushing = false;
        self.changed.notify_all();
        error.map_or(Ok(()), Err)
    }

    fn next_batch(&self) -> Batch {
        let mut state = self.state.lock().unwrap();
        loop {
            state = self.changed.wait_while(state, |s| s.flushing || s.deadline.is_none()).unwrap();
            let wait = state.deadline.unwrap().saturating_duration_since(Instant::now());
            if wait.is_zero() {
                // Detach BEFORE sync. A post during fsync gets a fresh deadline
                // and cannot be erased by completion of this generation.
                return state.take();
            }
            state = self.changed.wait_timeout(state, wait).unwrap().0;
        }
    }

    fn run(&self) {
        loop {
            if let Err(e) = self.flush(self.next_batch()) {
                eprintln!("fleet chat: journal sync failed, retrying: {e}");
            }
        }
    }

    fn drain(&self) -> io::Result<()> {
        loop {
            let mut state = self.changed.wait_while(self.state.lock().unwrap(), |s| s.flushing).unwrap();
            if state.pending.is_empty() { return Ok(()); }
            let batch = state.take();
            drop(state);
            self.flush(batch)?;
        }
    }
}

fn queue() -> &'static Queue {
    static QUEUE: OnceLock<Queue> = OnceLock::new();
    QUEUE.get_or_init(Queue::default)
}

pub(crate) fn drain() -> io::Result<()> { queue().drain() }

pub(super) fn written(path: &Path, file: File, meta: &Metadata, immediate: bool) -> io::Result<()> {
    let written = Instant::now();
    let key = (meta.dev(), meta.ino());
    let q = queue();
    if immediate {
        // Leave the original deadline and stop drain armed even if the critical
        // sync stalls. Retire its pending work only if nobody wrote meanwhile.
        let before = q.state.lock().unwrap().writes;
        Dirty::new(path, file)?.sync()?;
        let mut state = q.state.lock().unwrap();
        if state.writes == before {
            let earlier = state.pending.remove(&key);
            if earlier.is_some() && state.pending.is_empty() {
                state.deadline = None;
                q.changed.notify_all();
            }
            drop(state);
            drop(earlier);
        }
        return Ok(());
    }
    {
        let mut state = q.state.lock().unwrap();
        if state.pending.contains_key(&key) {
            state.writes = state.writes.wrapping_add(1);
            return Ok(());
        }
    }
    let dirty = Dirty::new(path, file)?;
    static STARTED: OnceLock<bool> = OnceLock::new();
    if !*STARTED.get_or_init(|| std::thread::Builder::new().name("chat-journal".into()).spawn(|| queue().run()).is_ok()) {
        return dirty.sync();
    }
    q.enqueue(key, dirty, written);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: lost-data: clearing a concurrent post with the preceding sync can leave its only journal copy in volatile cache until power loss.
    #[test]
    fn dirty_only_first_deadline_overlap_midnight_and_drain() {
        let dir = std::env::temp_dir().join(format!("chat-journal-sync-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let q = Queue::default();
        let post = |name: &str, when| {
            let path = dir.join(name);
            let file = OpenOptions::new().append(true).create(true).open(&path).unwrap();
            let m = file.metadata().unwrap();
            q.enqueue((m.dev(), m.ino()), Dirty::new(&path, file).unwrap(), when);
        };
        let first = Instant::now() - WINDOW;
        post("yesterday", first);
        post("yesterday", Instant::now());
        post("today", Instant::now());
        assert_eq!(q.state.lock().unwrap().deadline, Some(first + WINDOW));
        let batch = q.next_batch();
        assert_eq!(batch.len(), 2);
        // A different writer can post the same inode during the disk stall.
        std::thread::scope(|s| { s.spawn(|| post("today", Instant::now())); });
        q.flush(batch).unwrap();
        assert_eq!(q.state.lock().unwrap().pending.len(), 1);
        FAIL_SYNC.set(true);
        assert!(q.drain().is_err());
        assert_eq!(q.state.lock().unwrap().pending.len(), 1);
        FAIL_SYNC.set(false);
        q.drain().unwrap();
        FAIL_SYNC.set(true);
        q.drain().unwrap(); // clean: no sync, no timer
        assert_eq!(q.state.lock().unwrap().deadline, None);
        FAIL_SYNC.set(false);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
