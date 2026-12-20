//! The store is `<data home>/devin/cli/sessions.db`, the data home the seat's launch line names (`XDG_DATA_HOME`) or the
//! `devin-cli` folder its record's `config_home` sits in. Several seats may share one data home, so a read is scoped to
//! the seat's own worktree, and a session last active before the seat's live process started died with an earlier run.

use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Where the CLI keeps its store under a data home.
pub const STORE: &str = "devin/cli/sessions.db";
pub const LOCKS: &str = "session_locks";
const STORE_BUSY: std::time::Duration = std::time::Duration::from_secs(2);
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

/// The store opened read-only, or why it did not open; an absent one is never made.
fn open_store(store: &Path) -> Result<rusqlite::Connection, String> {
    use rusqlite::{Connection, OpenFlags};
    let shown = store.to_string_lossy();
    match std::fs::symlink_metadata(store) {
        Ok(m) if m.file_type().is_file() => {}
        Ok(_) => return Err(format!("{shown} is not a regular file")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(format!("{shown} is absent")),
        Err(_) => return Err(format!("{shown} did not open (OperationalError)")),
    }
    let con = Connection::open_with_flags(store, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|_| format!("{shown} did not open (OperationalError)"))?;
    let _ = con.busy_timeout(STORE_BUSY);
    Ok(con)
}

/// Whether the seat's store holds `session`, whichever folder it ran in; Err when the store does not read.
pub fn holds(record: &Map<String, Value>, session: &str) -> Result<bool, String> {
    let store = store_of(record).ok_or("its record names no Devin data home")?;
    match open_store(&store)?.query_row("select 1 from sessions where id = ?", [session], |_| Ok(())) {
        Ok(()) => Ok(true),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
        Err(_) => Err(format!("{} did not read (DatabaseError)", store.display())),
    }
}

/// How many message nodes the seat's store holds for `session`: the CLI's own history rows, each one of which a
/// resume (`-r`) loads before its first prompt. Err when the store does not read.
pub fn session_nodes(record: &Map<String, Value>, session: &str) -> Result<i64, String> {
    let store = store_of(record).ok_or("its record names no Devin data home")?;
    open_store(&store)?
        .query_row("select count(*) from message_nodes where session_id = ?", [session], |r| r.get::<_, i64>(0))
        .map_err(|_| format!("{} did not read (DatabaseError)", store.display()))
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
    let (con, directory) = (open_store(&store).ok()?, crate::pytext::abs_normpath(directory));
    let mut mine = Vec::new();
    for session in held {
        match con.query_row("select 1 from sessions where id = ? and working_directory = ?", [&session, &directory], |_| Ok(())) {
            Ok(()) => mine.push(session),
            Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(_) => return None,
        }
    }
    mine.pop().filter(|_| mine.is_empty())
}

pub fn live_session(store: &Path, directory: &str, since: f64) -> Result<String, String> {
    let (con, shown) = (open_store(store)?, store.to_string_lossy());
    let dir = crate::pytext::abs_normpath(directory);
    let picked = con.query_row(NEWEST_IN_DIR_SQL, [&dir], |r| Ok((r.get::<_, rusqlite::types::Value>(0)?, r.get::<_, rusqlite::types::Value>(1)?)));
    let (id, at) = match picked {
        Ok(row) => row,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Err("its devin store names no session of this run".to_owned()),
        Err(_) => return Err(format!("{shown} did not read (DatabaseError)")),
    };
    let id = match id {
        rusqlite::types::Value::Text(s) if !s.is_empty() => s,
        rusqlite::types::Value::Integer(i) => i.to_string(),
        _ => return Err("its devin store names no session of this run".to_owned()),
    };
    let at = match at {
        rusqlite::types::Value::Integer(i) => Some(i as f64),
        rusqlite::types::Value::Real(f) => Some(f),
        _ => None,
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
