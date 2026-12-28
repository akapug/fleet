//! An OpenCode seat's own store, its read half that says how its newest turn ended. That CLI runs no turn hook (its family
//! row names no hooks), so a hook record never answers for its turn; its store does: each turn closes with an "idle" row
//! naming its outcome, and a refused one its error and the wait it asks ([`wall`]). The store is "<data home>/opencode/opencode.db", the data home the
//! launch line's "XDG_DATA_HOME" names, else the folder fleet's own launch line gives the seat.

use crate::health::WallReset;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// How long a read waits on a store its writer holds.
const STORE_BUSY: std::time::Duration = std::time::Duration::from_secs(2);
/// How many of a session's newest rows are searched for the end of its newest turn: a compaction or an instruction change
/// writes rows after it.
const ROWS_BACK: i64 = 16;
/// Maximum distinct OpenCode SQLite stores kept open read-only in this process.
const OPENCODE_CONN_CAP: usize = 16;
/// Maximum cached query results held per open store at one `PRAGMA data_version`.
const OPENCODE_QUERY_CAP: usize = 256;
/// Conservative per-connection SQLite handle memory estimate for `heap_census`.
const OPENCODE_CONN_ESTIMATE_BYTES: usize = 4096;

/// How a session's newest turn ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Ended {
    /// The turn's error, as the CLI names it ("provider.free-limit: Free usage limit reached. ..."); None: it ended well.
    pub error: Option<String>,
    /// The prompt a failed turn was given, which the CLI puts back in its input box.
    pub prompt: Option<String>,
    /// When the refused turn may be tried again, to the second, by the wait its error names.
    pub retry_at: Option<f64>,
}

struct CachedOpencodeDb {
    ino: (u64, u64),
    conn: Connection,
    data_version: Option<i64>,
    holds: BTreeMap<String, bool>,
    ended: BTreeMap<String, Option<Ended>>,
    tick: u64,
}

impl CachedOpencodeDb {
    fn new(ino: (u64, u64), conn: Connection) -> Self {
        Self {
            ino,
            conn,
            data_version: None,
            holds: BTreeMap::new(),
            ended: BTreeMap::new(),
            tick: 0,
        }
    }

    fn query_count(&self) -> usize {
        self.holds.len() + self.ended.len()
    }

    fn clear_queries(&mut self) {
        self.holds.clear();
        self.ended.clear();
    }

    fn trim_queries_for_insert(&mut self) {
        if self.query_count() >= OPENCODE_QUERY_CAP {
            self.clear_queries();
        }
    }

    fn heap_bytes(&self) -> usize {
        let holds_b: usize = self.holds.keys().map(|k| k.capacity() + 32).sum();
        let ended_b: usize = self
            .ended
            .iter()
            .map(|(k, v)| {
                let val_b = v.as_ref().map_or(0, |e| {
                    e.error.as_ref().map_or(0, String::capacity) + e.prompt.as_ref().map_or(0, String::capacity)
                });
                k.capacity() + val_b + 64
            })
            .sum();
        OPENCODE_CONN_ESTIMATE_BYTES + holds_b + ended_b
    }
}

#[derive(Default)]
struct OpencodeConnPool {
    tick: u64,
    entries: BTreeMap<PathBuf, CachedOpencodeDb>,
}

static OPENCODE_CONNS: OnceLock<Mutex<OpencodeConnPool>> = OnceLock::new();

fn opencode_conns() -> &'static Mutex<OpencodeConnPool> {
    OPENCODE_CONNS.get_or_init(Default::default)
}

/// Heap census reading for the bounded OpenCode SQLite connection + query cache.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    vec![fleetd_infra::heap::Reading::new(
        "seats.opencodestore.conns",
        "opencodestore.rs:OPENCODE_CONNS",
        "OPENCODE_CONN_CAP",
    )
    .bound(OPENCODE_CONN_CAP)
    .read(opencode_conns(), |r, pool| {
        let bytes: usize = pool
            .entries
            .iter()
            .map(|(p, db)| p.as_os_str().len() + db.heap_bytes())
            .sum();
        r.entries(pool.entries.len()).bytes(bytes as u64)
    })]
}

fn stat_regular_ino(store: &Path) -> Result<(u64, u64), String> {
    let shown = store.display();
    match std::fs::symlink_metadata(store) {
        Ok(m) if m.file_type().is_file() => Ok((m.dev(), m.ino())),
        Ok(_) => Err(format!("{shown} is not a regular file")),
        Err(e) => Err(format!("{shown} did not read ({e})")),
    }
}

fn open(store: &Path) -> rusqlite::Result<Connection> {
    let con = Connection::open_with_flags(store, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    con.busy_timeout(STORE_BUSY)?;
    Ok(con)
}

/// Run a read-only query against a pooled, `(dev, ino)` + `PRAGMA data_version`-validated SQLite handle.
/// Checks out the handle so the pool lock is never held across SQLite I/O; drops the handle on any error.
fn with_cached_db<T>(store: &Path, f: impl FnOnce(&mut CachedOpencodeDb) -> Result<T, String>) -> Result<T, String> {
    let key = PathBuf::from(crate::pytext::abs_normpath(&store.to_string_lossy()));
    let ino = match stat_regular_ino(store) {
        Ok(ino) => ino,
        Err(err) => {
            if let Ok(mut pool) = opencode_conns().lock() {
                pool.entries.remove(&key);
            }
            return Err(err);
        }
    };
    let cached = opencode_conns().lock().ok().and_then(|mut pool| {
        let matches = pool.entries.get(&key).is_some_and(|e| e.ino == ino);
        if matches {
            pool.entries.remove(&key)
        } else {
            pool.entries.remove(&key);
            None
        }
    });
    let shown = store.display();
    let mut db = match cached {
        Some(db) => db,
        None => CachedOpencodeDb::new(
            ino,
            open(store).map_err(|e| format!("{shown} did not read ({e})"))?,
        ),
    };
    let dv = db
        .conn
        .query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
        .map_err(|e| format!("{shown} did not read ({e})"))?;
    if db.data_version != Some(dv) {
        db.clear_queries();
        db.data_version = Some(dv);
    }
    let out = f(&mut db)?;
    if let Ok(mut pool) = opencode_conns().lock() {
        if !pool.entries.contains_key(&key) {
            while pool.entries.len() >= OPENCODE_CONN_CAP {
                let Some(oldest) = pool.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                    break;
                };
                pool.entries.remove(&oldest);
            }
        }
        pool.tick = pool.tick.wrapping_add(1);
        db.tick = pool.tick;
        pool.entries.insert(key, db);
    }
    Ok(out)
}

/// Where a seat folder holds the store, by fleet's own launch line.
const KEPT: &str = "opencode/data/opencode/opencode.db";

/// The seat folder whose `opencode` is `seat`'s: a renamed seat's conversation stays under its former name.
pub fn seat_folder(global: &Path, seats_root: &Path, seat: &str) -> PathBuf {
    crate::record::kept_dir(global, seats_root, seat, KEPT)
}

/// The store of "record"'s seat; None for another program's seat, or one on another node.
pub fn store_of(global: &Path, seat: &str, record: &Map<String, Value>) -> Option<PathBuf> {
    if crate::recipe::program_row(record)?.name != "opencode" || crate::census::remote_node(&Value::Object(record.clone())).is_some() {
        return None;
    }
    let named = record.get("agent_cmd").and_then(Value::as_str)
        .and_then(|cmd| crate::devinstore::launch_env(cmd).remove("XDG_DATA_HOME")).filter(|home| home.starts_with('/')).map(PathBuf::from);
    Some(match named {
        Some(home) => home.join("opencode/opencode.db"),
        None => seat_folder(global, &global.join("seats"), seat).join(KEPT),
    })
}

/// [`last_ended`] for "record"'s seat; None too when it is no seat of that CLI, names no session, or its store does not read.
pub fn seat_ended(global: &Path, seat: &str, record: &Map<String, Value>) -> Option<Ended> {
    let store = store_of(global, seat, record)?;
    let session = record.get("session").and_then(Value::as_str).filter(|s| !s.trim().is_empty())?;
    last_ended(&store, session).ok().flatten()
}

/// The wall `record`'s seat stands at by its own store: its newest turn was refused in words its CLI's limit `pattern`
/// (`seats.vendor_cli_limit_regex`) knows, and the refusal named its wait. A screen loses that answer (a short pane, a
/// refused prompt back in the box) and draws its reset cut to the minute, with no day; the store keeps the second.
/// None sends the reader to the screen: another CLI's seat, no such refusal, no wait named, or a turn that still runs.
pub fn wall(global: &Path, seat: &str, record: &Map<String, Value>, pattern: Option<&str>, now: f64) -> Option<WallReset> {
    let end = seat_ended(global, seat, record)?;
    let limit = fleetd_infra::regex::python(pattern?).ok()?;
    let (error, at) = (end.error.filter(|e| limit.is_match(e))?, end.retry_at?);
    let until = crate::pytext::epoch_ts(at);
    Some(WallReset {
        at: (at > now).then_some(at), zone: Some("UTC".into()), passed: at <= now, stated: Some(at),
        why: format!("its own store says its last refusal ended {until}"),
        banner: Some(format!("refused until {until}: {}", crate::pytext::clip(&error, 90))),
    })
}

/// Whether the seat's store holds `session`; Err when the store does not read.
pub fn holds(global: &Path, seat: &str, record: &Map<String, Value>, session: &str) -> Result<bool, String> {
    let store = store_of(global, seat, record).ok_or("its record names no OpenCode data home on this host")?;
    let shown = store.display().to_string();
    with_cached_db(&store, |db| {
        if let Some(&found) = db.holds.get(session) {
            return Ok(found);
        }
        let found = db
            .conn
            .query_row("select 1 from session_v2 where id = ?", [session], |_| Ok(()))
            .optional()
            .map_err(|e| format!("{shown} did not read ({e})"))?
            .is_some();
        db.trim_queries_for_insert();
        db.holds.insert(session.to_owned(), found);
        Ok(found)
    })
}

/// The end of "session"'s newest turn in "store": None while a turn runs (or was cut off) and when the session holds none.
/// Err when the store does not read; an absent one is never made.
pub fn last_ended(store: &Path, session: &str) -> Result<Option<Ended>, String> {
    let shown = store.display().to_string();
    with_cached_db(store, |db| {
        if let Some(cached) = db.ended.get(session) {
            return Ok(cached.clone());
        }
        let rows: Vec<(String, String, f64)> = {
            let mut newest = db
                .conn
                .prepare_cached("select type, data, time_created from session_message where session_id = ? order by seq desc limit ?")
                .map_err(|e| format!("{shown} did not read ({e})"))?;
            let mapped = newest
                .query_map(rusqlite::params![session, ROWS_BACK], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as f64 / 1000.0))
                })
                .map_err(|e| format!("{shown} did not read ({e})"))?;
            mapped
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| format!("{shown} did not read ({e})"))?
        };
        let mut rows = rows.iter().filter(|(kind, ..)| kind != "system").peekable();
        // One turn can be closed twice, "failed" and 11 ms later "succeeded", with no turn between: its failure is its end.
        let mut ended = None;
        while let Some((_, data, at)) = rows.next_if(|(kind, ..)| kind == "idle") {
            let end: Value = serde_json::from_str(data).map_err(|e| format!("{shown} holds a turn end that does not read ({e})"))?;
            let failed = end["outcome"] == "failed";
            ended = Some((end, at, failed));
            if failed { break; }
        }
        let result = match ended {
            None => None,
            Some((_, _, false)) => Some(Ended { error: None, prompt: None, retry_at: None }),
            Some((end, at, true)) => {
                let word = |key: &str| end["error"][key].as_str().unwrap_or("unnamed");
                let prompt = rows.find(|(kind, ..)| kind == "user")
                    .and_then(|(_, data, _)| serde_json::from_str::<Value>(data).ok()?["text"].as_str().map(str::to_owned));
                let retry_at = end["error"]["retryAfterMs"].as_f64().filter(|ms| *ms > 0.0).map(|ms| at + ms / 1000.0);
                Some(Ended { retry_at, error: Some(format!("{}: {}", word("type"), word("message"))), prompt })
            }
        };
        db.trim_queries_for_insert();
        db.ended.insert(session.to_owned(), result.clone());
        Ok(result)
    })
}
