//! One read-only SQLite pool, written once and used by every seat store that reads one: a bounded cache of
//! `(dev, ino)`-validated handles keyed by normalized path, each checked out for the read and put back after it, so the
//! pool lock is never held across SQLite I/O. The Devin and OpenCode stores read through [`with_cached_db`] with their
//! own static pool, their own connection cap and their own entry type ([`CachedStore`]); each keeps its own error words
//! and its own query cache. A store that is absent or not a regular file leaves no entry in the pool, and a file replaced
//! under its path (a new `(dev, ino)`) or changed (`PRAGMA data_version`) drops the handle or the held queries.

use rusqlite::Connection;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// How long a read waits on a store its writer holds (the stores' own timeout).
pub const STORE_BUSY: std::time::Duration = std::time::Duration::from_secs(2);

/// One caller's entry in a [`Pool`]: the handle, the `(dev, ino)` it was opened from, and the caller's own query cache.
/// The pool reads and validates through these; the caller's own closures reach the entry's fields directly.
pub trait CachedStore {
    /// A fresh entry for the handle opened from `(dev, ino)`.
    fn new(ino: (u64, u64), conn: Connection) -> Self;
    /// The handle a read runs on.
    fn conn(&mut self) -> &mut Connection;
    /// The `(dev, ino)` the handle was opened from: a path replaced under it drops the entry.
    fn ino(&self) -> (u64, u64);
    /// The `PRAGMA data_version` the entry's query cache was validated at; None: not yet validated.
    fn data_version(&self) -> Option<i64>;
    /// Record the `PRAGMA data_version` the query cache was just validated at.
    fn set_data_version(&mut self, dv: i64);
    /// The entry's last touch tick, for the oldest-first eviction.
    fn tick(&self) -> u64;
    /// Record the touch tick the entry was put back with.
    fn set_tick(&mut self, tick: u64);
    /// Drop every held query result: the store changed under the entry.
    fn clear_queries(&mut self);
    /// What the store says when its path is not a regular file.
    fn not_regular(store: &Path) -> String;
    /// What the store says when its stat fails, the error named as the caller's own words do.
    fn stat_error(store: &Path, e: &std::io::Error) -> String;
    /// What the store says when a read would not read, the `PRAGMA data_version` included.
    fn read_error(store: &Path, e: &rusqlite::Error) -> String;
}

/// A caller's pool: the entries it holds and the tick of the last put-back, for the oldest-first eviction.
pub struct Pool<E> {
    tick: u64,
    entries: BTreeMap<PathBuf, E>,
}

impl<E> Default for Pool<E> {
    fn default() -> Self {
        Self { tick: 0, entries: BTreeMap::new() }
    }
}

/// Run a read-only query against a pooled, `(dev, ino)` + `PRAGMA data_version`-validated SQLite handle.
/// Checks out the handle so the pool lock is never held across SQLite I/O; drops the handle on any error.
pub fn with_cached_db<E, T>(
    conns: &Mutex<Pool<E>>,
    cap: usize,
    store: &Path,
    open: fn(&Path) -> Result<Connection, String>,
    f: impl FnOnce(&mut E) -> Result<T, String>,
) -> Result<T, String>
where
    E: CachedStore,
{
    let key = PathBuf::from(crate::pytext::abs_normpath(&store.to_string_lossy()));
    let ino = match stat_regular_ino::<E>(store) {
        Ok(ino) => ino,
        Err(err) => {
            if let Ok(mut pool) = conns.lock() {
                pool.entries.remove(&key);
            }
            return Err(err);
        }
    };
    let cached = conns.lock().ok().and_then(|mut pool| {
        let matches = pool.entries.get(&key).is_some_and(|e| e.ino() == ino);
        if matches {
            pool.entries.remove(&key)
        } else {
            pool.entries.remove(&key);
            None
        }
    });
    let mut db = match cached {
        Some(db) => db,
        None => E::new(ino, open(store)?),
    };
    let dv = db
        .conn()
        .query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
        .map_err(|e| E::read_error(store, &e))?;
    if db.data_version() != Some(dv) {
        db.clear_queries();
        db.set_data_version(dv);
    }
    let out = f(&mut db)?;
    if let Ok(mut pool) = conns.lock() {
        if !pool.entries.contains_key(&key) {
            while pool.entries.len() >= cap {
                let Some(oldest) = pool.entries.iter().min_by_key(|(_, e)| e.tick()).map(|(k, _)| k.clone()) else {
                    break;
                };
                pool.entries.remove(&oldest);
            }
        }
        pool.tick = pool.tick.wrapping_add(1);
        db.set_tick(pool.tick);
        pool.entries.insert(key, db);
    }
    Ok(out)
}

fn stat_regular_ino<E: CachedStore>(store: &Path) -> Result<(u64, u64), String> {
    match std::fs::symlink_metadata(store) {
        Ok(m) if m.file_type().is_file() => Ok((m.dev(), m.ino())),
        Ok(_) => Err(E::not_regular(store)),
        Err(e) => Err(E::stat_error(store, &e)),
    }
}