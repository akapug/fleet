//! The store is `<data home>/devin/cli/sessions.db`, the data home the seat's launch line names (`XDG_DATA_HOME`) or the
//! `devin-cli` folder its record's `config_home` sits in. Several seats may share one data home, so a read is scoped to
//! the seat's own worktree, and a session last active before the seat's live process started died with an earlier run.

use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Where the CLI keeps its store under a data home.
pub const STORE: &str = "devin/cli/sessions.db";
pub const LOCKS: &str = "session_locks";
const STORE_BUSY: std::time::Duration = std::time::Duration::from_secs(2);
/// Maximum distinct Devin SQLite stores kept open read-only in this process.
const DEVIN_CONN_CAP: usize = 16;
/// Maximum cached query results held per open store at one `PRAGMA data_version`.
const DEVIN_QUERY_CAP: usize = 256;
/// Conservative per-connection SQLite handle memory estimate for `heap_census`.
const DEVIN_CONN_ESTIMATE_BYTES: usize = 4096;
/// A session counts as a live process's own when active at or after it started, less this slack.
pub const START_SLACK_S: f64 = 5.0;
pub const NEWEST_IN_DIR_SQL: &str = "select id, last_activity_at from sessions where working_directory = ? order by last_activity_at desc limit 1";
/// The newest session of the whole store, when no directory scopes the read.
pub const NEWEST_SQL: &str = "select id, last_activity_at from sessions order by last_activity_at desc limit 1";
pub const BEFORE_RUN: &str = "its newest session was last active before its live process started, so it is not this run's";

fn data_home(config_home: Option<&str>) -> Option<String> {
    let path = crate::pytext::abs_normpath(config_home.filter(|c| !c.is_empty())?);
    let (parent, base) = path.rsplit_once('/')?;
    (base == "config" && parent.rsplit('/').next() == Some("devin-cli")).then(|| parent.to_owned())
}

pub(crate) fn launch_env(command: &str) -> BTreeMap<String, String> {
    let mut marks = command.match_indices(['&', '|', ';']).peekable();
    let mut cut = 0;
    while let Some((at, mark)) = marks.next() {
        if mark == ";" {
            cut = at + 1;
        } else if marks.next_if(|&(next, other)| next == at + 1 && other == mark).is_some() {
            cut = at + 2;
        }
    }
    let segment = command[cut..].trim();
    let tokens = crate::recipe::split_words(segment).unwrap_or_else(|_| segment.split_whitespace().map(str::to_owned).collect());
    let assign = |t: &str| -> Option<(String, String)> {
        let (name, value) = t.split_once('=')?;
        let ok = name.bytes().next().is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
            && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
        ok.then(|| (name.to_owned(), value.to_owned()))
    };
    let (mut env, mut i) = (BTreeMap::new(), 0);
    while i < tokens.len() {
        match tokens[i].as_str() {
            "exec" => i += 1,
            "env" => {
                i += 1;
                while i < tokens.len() {
                    if tokens[i] == "-u" && i + 1 < tokens.len() {
                        i += 2;
                    } else if tokens[i].starts_with('-') {
                        i += 1;
                    } else if let Some((k, v)) = assign(&tokens[i]) {
                        env.insert(k, v);
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            t => match assign(t) {
                Some((k, v)) => {
                    env.insert(k, v);
                    i += 1;
                }
                None => break,
            },
        }
    }
    env
}

pub fn store_of(record: &Map<String, Value>) -> Option<PathBuf> {
    let config = record.get("config_home").and_then(Value::as_str);
    let devin = crate::recipe::program_row(record).is_some_and(|f| f.name == "devin");
    let xdg = record.get("agent_cmd").and_then(Value::as_str).and_then(|c| launch_env(c).remove("XDG_DATA_HOME"));
    let home = match xdg.filter(|h| devin && h.starts_with('/')) {
        Some(h) => Some(h),
        None => data_home(config),
    };
    home.map(|h| Path::new(&h).join(STORE))
}

struct CachedDevinDb {
    ino: (u64, u64),
    conn: rusqlite::Connection,
    data_version: Option<i64>,
    holds: BTreeMap<String, bool>,
    nodes: BTreeMap<String, i64>,
    in_dir: BTreeMap<(String, String), bool>,
    newest: BTreeMap<String, Option<(String, Option<f64>)>>,
    tick: u64,
}

impl CachedDevinDb {
    fn new(ino: (u64, u64), conn: rusqlite::Connection) -> Self {
        Self {
            ino,
            conn,
            data_version: None,
            holds: BTreeMap::new(),
            nodes: BTreeMap::new(),
            in_dir: BTreeMap::new(),
            newest: BTreeMap::new(),
            tick: 0,
        }
    }

    fn query_count(&self) -> usize {
        self.holds.len() + self.nodes.len() + self.in_dir.len() + self.newest.len()
    }

    fn clear_queries(&mut self) {
        self.holds.clear();
        self.nodes.clear();
        self.in_dir.clear();
        self.newest.clear();
    }

    fn trim_queries_for_insert(&mut self) {
        if self.query_count() >= DEVIN_QUERY_CAP {
            self.clear_queries();
        }
    }

    fn heap_bytes(&self) -> usize {
        let str_map = |m: &BTreeMap<String, bool>| m.keys().map(|k| k.capacity() + 32).sum::<usize>();
        let nodes_b: usize = self.nodes.keys().map(|k| k.capacity() + 40).sum();
        let in_dir_b: usize = self.in_dir.keys().map(|(a, b)| a.capacity() + b.capacity() + 64).sum();
        let newest_b: usize = self
            .newest
            .iter()
            .map(|(k, v)| k.capacity() + v.as_ref().map_or(0, |(id, _)| id.capacity()) + 64)
            .sum();
        DEVIN_CONN_ESTIMATE_BYTES + str_map(&self.holds) + nodes_b + in_dir_b + newest_b
    }
}

#[derive(Default)]
struct DevinConnPool {
    tick: u64,
    entries: BTreeMap<PathBuf, CachedDevinDb>,
}

static DEVIN_CONNS: OnceLock<Mutex<DevinConnPool>> = OnceLock::new();

fn devin_conns() -> &'static Mutex<DevinConnPool> {
    DEVIN_CONNS.get_or_init(Default::default)
}

/// Heap census reading for the bounded Devin SQLite connection + query cache.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    vec![fleetd_infra::heap::Reading::new(
        "seats.devinstore.conns",
        "devinstore.rs:DEVIN_CONNS",
        "DEVIN_CONN_CAP",
    )
    .bound(DEVIN_CONN_CAP)
    .read(devin_conns(), |r, pool| {
        let bytes: usize = pool
            .entries
            .iter()
            .map(|(p, db)| p.as_os_str().len() + db.heap_bytes())
            .sum();
        r.entries(pool.entries.len()).bytes(bytes as u64)
    })]
}

/// The store opened read-only, or why it did not open; an absent one is never made.
fn open_store(store: &Path) -> Result<rusqlite::Connection, String> {
    use rusqlite::{Connection, OpenFlags};
    let shown = store.to_string_lossy();
    let con = Connection::open_with_flags(store, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|_| format!("{shown} did not open (OperationalError)"))?;
    let _ = con.busy_timeout(STORE_BUSY);
    Ok(con)
}

fn stat_regular_ino(store: &Path) -> Result<(u64, u64), String> {
    let shown = store.to_string_lossy();
    match std::fs::symlink_metadata(store) {
        Ok(m) if m.file_type().is_file() => Ok((m.dev(), m.ino())),
        Ok(_) => Err(format!("{shown} is not a regular file")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(format!("{shown} is absent")),
        Err(_) => Err(format!("{shown} did not open (OperationalError)")),
    }
}

/// Run a read-only query against a pooled, `(dev, ino)` + `PRAGMA data_version`-validated SQLite handle.
/// Checks out the handle so the pool lock is never held across SQLite I/O; drops the handle on any error.
fn with_cached_db<T>(store: &Path, f: impl FnOnce(&mut CachedDevinDb) -> Result<T, String>) -> Result<T, String> {
    let key = PathBuf::from(crate::pytext::abs_normpath(&store.to_string_lossy()));
    let ino = match stat_regular_ino(store) {
        Ok(ino) => ino,
        Err(err) => {
            if let Ok(mut pool) = devin_conns().lock() {
                pool.entries.remove(&key);
            }
            return Err(err);
        }
    };
    let cached = devin_conns()
        .lock()
        .ok()
        .and_then(|mut pool| {
            let matches = pool.entries.get(&key).is_some_and(|e| e.ino == ino);
            if matches {
                pool.entries.remove(&key)
            } else {
                pool.entries.remove(&key);
                None
            }
        });
    let mut db = match cached {
        Some(db) => db,
        None => CachedDevinDb::new(ino, open_store(store)?),
    };
    let shown = store.to_string_lossy();
    let dv = db
        .conn
        .query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
        .map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
    if db.data_version != Some(dv) {
        db.clear_queries();
        db.data_version = Some(dv);
    }
    let out = f(&mut db)?;
    if let Ok(mut pool) = devin_conns().lock() {
        if !pool.entries.contains_key(&key) {
            while pool.entries.len() >= DEVIN_CONN_CAP {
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

/// Whether the seat's store holds `session`, whichever folder it ran in; Err when the store does not read.
pub fn holds(record: &Map<String, Value>, session: &str) -> Result<bool, String> {
    let store = store_of(record).ok_or("its record names no Devin data home")?;
    let shown = store.display().to_string();
    with_cached_db(&store, |db| {
        if let Some(&found) = db.holds.get(session) {
            return Ok(found);
        }
        let found = match db.conn.query_row("select 1 from sessions where id = ?", [session], |_| Ok(())) {
            Ok(()) => true,
            Err(rusqlite::Error::QueryReturnedNoRows) => false,
            Err(_) => return Err(format!("{shown} did not read (DatabaseError)")),
        };
        db.trim_queries_for_insert();
        db.holds.insert(session.to_owned(), found);
        Ok(found)
    })
}

/// How many message nodes the seat's store holds for `session`: the CLI's own history rows, each one of which a
/// resume (`-r`) loads before its first prompt. Err when the store does not read.
pub fn session_nodes(record: &Map<String, Value>, session: &str) -> Result<i64, String> {
    let store = store_of(record).ok_or("its record names no Devin data home")?;
    let shown = store.display().to_string();
    with_cached_db(&store, |db| {
        if let Some(&count) = db.nodes.get(session) {
            return Ok(count);
        }
        let count = db
            .conn
            .query_row("select count(*) from message_nodes where session_id = ?", [session], |r| r.get::<_, i64>(0))
            .map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
        db.trim_queries_for_insert();
        db.nodes.insert(session.to_owned(), count);
        Ok(count)
    })
}

pub fn locked_session(record: &Map<String, Value>, proc_root: &Path, pid: i32) -> Option<String> {
    let store = store_of(record)?;
    let directory = ["worktree", "repo"].iter().find_map(|k| record.get(*k).and_then(Value::as_str).filter(|d| !d.is_empty()))?;
    if pid <= 1 {
        return None; // pid 1 is every process's ancestor: never a seat's own
    }
    let table = crate::census::RealProc { root: proc_root.to_path_buf() };
    // A listing that breaks off could hide a second lock, so it proves nothing; a lock that does not read names no holder.
    let entries = std::fs::read_dir(store.parent()?.join(LOCKS)).ok()?.collect::<Result<Vec<_>, _>>().ok()?;
    let held = entries.iter().filter_map(|entry| {
        let session = entry.file_name().to_str()?.strip_suffix(".lock").filter(|s| !s.is_empty())?.to_owned();
        let lock = crate::wake::read::read_regular(&entry.path()).ok()??;
        let holder = std::str::from_utf8(&lock).ok()?.trim().parse().ok()?;
        crate::census::descends(&table, holder, pid).then_some(session)
    }).collect::<Vec<String>>();
    if held.is_empty() {
        return None;
    }
    let directory = crate::pytext::abs_normpath(directory);
    let mut mine = with_cached_db(&store, |db| {
        let mut matched = Vec::new();
        for session in held {
            let key = (session.clone(), directory.clone());
            let found = if let Some(&hit) = db.in_dir.get(&key) {
                hit
            } else {
                let res = match db.conn.query_row(
                    "select 1 from sessions where id = ? and working_directory = ?",
                    [&session, &directory],
                    |_| Ok(()),
                ) {
                    Ok(()) => true,
                    Err(rusqlite::Error::QueryReturnedNoRows) => false,
                    Err(_) => return Err("db read error".to_owned()),
                };
                db.trim_queries_for_insert();
                db.in_dir.insert(key, res);
                res
            };
            if found {
                matched.push(session);
            }
        }
        Ok(matched)
    })
    .ok()?;
    mine.pop().filter(|_| mine.is_empty())
}

pub fn live_session(store: &Path, directory: &str, since: f64) -> Result<String, String> {
    let shown = store.to_string_lossy().into_owned();
    let dir = crate::pytext::abs_normpath(directory);
    let newest = with_cached_db(store, |db| {
        if let Some(hit) = db.newest.get(&dir) {
            return Ok(hit.clone());
        }
        let picked = db.conn.query_row(NEWEST_IN_DIR_SQL, [&dir], |r| {
            Ok((r.get::<_, rusqlite::types::Value>(0)?, r.get::<_, rusqlite::types::Value>(1)?))
        });
        let val = match picked {
            Ok((id_val, at_val)) => {
                let id = match id_val {
                    rusqlite::types::Value::Text(s) if !s.is_empty() => Some(s),
                    rusqlite::types::Value::Integer(i) => Some(i.to_string()),
                    _ => None,
                };
                let at = match at_val {
                    rusqlite::types::Value::Integer(i) => Some(i as f64),
                    rusqlite::types::Value::Real(f) => Some(f),
                    _ => None,
                };
                id.map(|s| (s, at))
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(_) => return Err(format!("{shown} did not read (DatabaseError)")),
        };
        db.trim_queries_for_insert();
        db.newest.insert(dir.clone(), val.clone());
        Ok(val)
    })?;
    let Some((id, at)) = newest else {
        return Err("its devin store names no session of this run".to_owned());
    };
    if at.is_none_or(|a| a < since - START_SLACK_S) {
        return Err(BEFORE_RUN.to_owned());
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn assert_launch_store(command: &str, home: &str) {
        let record = json!({
            "seat": "synthetic-devin",
            "harness": "vendor-cli",
            "cli": "devin",
            "config_home": "/synthetic/fallback/devin-cli/config",
            "agent_cmd": command,
        });
        assert_eq!(store_of(record.as_object().unwrap()), Some(Path::new(home).join(STORE)), "{command}");
    }

    #[test]
    fn quoted_single_shell_marks_stay_in_the_declared_store_root() {
        for home in ["/synthetic/blue & gold", "/synthetic/blue | gold"] {
            assert_launch_store(&format!("exec env XDG_DATA_HOME='{home}' devin"), home);
        }
    }

    #[test]
    fn quoted_normal_and_wrapper_separated_store_roots_still_work() {
        let home = "/synthetic/blue gold";
        let launch = format!("exec env XDG_DATA_HOME='{home}' devin");
        assert_launch_store(&launch, home);
        for sep in ["&&", "||", ";", "&& wrapper || wrapper ;"] {
            assert_launch_store(&format!("XDG_DATA_HOME=/synthetic/decoy wrapper {sep} {launch}"), home);
        }
    }

    #[test]
    fn the_live_session_is_the_newest_in_the_worktree_since_the_run_started() {
        let root = std::env::temp_dir().join(format!("fleetd-seats-devinstore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("sessions.db");
        let con = rusqlite::Connection::open(&db).unwrap();
        con.execute_batch("create table sessions (id text, working_directory text, last_activity_at integer);
            insert into sessions values ('older', '/wt/a', 100), ('live', '/wt/a', 200), ('other-seat', '/wt/b', 300);").unwrap();
        drop(con);
        assert_eq!(live_session(&db, "/wt/a/", 150.0), Ok("live".to_owned()));
        assert_eq!(live_session(&db, "/wt/a", 300.0), Err(BEFORE_RUN.to_owned()));
        assert!(live_session(&db, "/wt/c", 0.0).unwrap_err().contains("names no session"));
        assert!(live_session(&root.join("absent.db"), "/wt/a", 0.0).unwrap_err().contains("is absent"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
