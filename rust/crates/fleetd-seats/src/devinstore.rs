//! A Devin seat's own session store, its read half that names a seat's live session (gen3 fleetd/devinsessions.py
//! `store_of` and `running`'s session pick). Gen3's file is duty 2's (ledger py_file:fleetd/devinsessions.py): the beacon
//! census reads a pane seat's live session here (gen3 seats/beacons.py `live_session`), and the planner's memo writer
//! (fleetd-planner devin.rs) counts the same session's running subagents over the same store and the same pick.
//!
//! The store is `<data home>/devin/cli/sessions.db`, the data home the seat's launch line names (`XDG_DATA_HOME`) or the
//! `devin-cli` folder its record's `config_home` sits in. Several seats may share one data home, so a read is scoped to
//! the seat's own worktree, and a session last active before the seat's live process started died with an earlier run.
//!
//! Which session a process HOLDS is the CLI's own lock's to say (gen3 `live_session`, 0c6fca3b8d): beside the store,
//! `session_locks/<session>.lock` holds the holder's pid as its content, so no open file names it ([`locked_session`]).

use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Where the CLI keeps its store under a data home.
pub const STORE: &str = "devin/cli/sessions.db";
/// The folder beside the store where the CLI keeps one lock per open session (gen3 `LOCKS`).
pub const LOCKS: &str = "session_locks";
/// How long a read waits on a store its writer holds (gen3 `_ro`'s timeout).
const STORE_BUSY: std::time::Duration = std::time::Duration::from_secs(2);
/// A session counts as a live process's own when active at or after it started, less this slack.
pub const START_SLACK_S: f64 = 5.0;
/// The newest session the CLI ran in one working directory (gen3 `running`'s pick).
pub const NEWEST_IN_DIR_SQL: &str = "select id, last_activity_at from sessions where working_directory = ? order by last_activity_at desc limit 1";
/// The newest session of the whole store, when no directory scopes the read.
pub const NEWEST_SQL: &str = "select id, last_activity_at from sessions order by last_activity_at desc limit 1";
/// Why a newest session is refused as the live run's (gen3 `running`).
pub const BEFORE_RUN: &str = "its newest session was last active before its live process started, so it is not this run's";

/// The data home a record's `config_home` (`<seat>/devin-cli/config`) sits in (gen3 `data_home`).
fn data_home(config_home: Option<&str>) -> Option<String> {
    let path = crate::pytext::abs_normpath(config_home.filter(|c| !c.is_empty())?);
    let (parent, base) = path.rsplit_once('/')?;
    (base == "config" && parent.rsplit('/').next() == Some("devin-cli")).then(|| parent.to_owned())
}

/// The leading env assignments of the launch line's last shell segment (gen3 harnesses `_vendor_command_tokens`).
pub(crate) fn launch_env(command: &str) -> BTreeMap<String, String> {
    // Gen3 splits on non-overlapping `&&`, `||`, or `;` before word parsing. A lone `&` or `|` is not a separator.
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

/// A Devin seat's session store (gen3 `store_of`): a record the Devin family serves reads its launch line's
/// `XDG_DATA_HOME` first; any other record is a Devin store only by its `config_home`'s layout.
pub fn store_of(record: &Map<String, Value>) -> Option<PathBuf> {
    let config = record.get("config_home").and_then(Value::as_str);
    let devin = crate::recipe::family_of(record).is_some_and(|f| f.name == "devin");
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

/// The session the seat's live process `pid` provably holds (gen3 `live_session`): the one session of the record's
/// worktree whose lock names a live pid that is `pid` or descends from it (Devin's backend runs as a child of the pane's
/// CLI). None when no lock proves one, more than one does, or the locks or the store do not read: the newest row
/// ([`live_session`]) is a guess and never stands in for the proof. It costs one listing of the lock folder and one short
/// read a lock, and opens the store only for a lock this process holds.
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

/// The session of the seat's live run (gen3 beacons `live_session`'s Devin branch over `devinsessions.running`): the newest
/// session the store names in `directory`, refused when it was last active before `since`, the live process's start, less
/// [`START_SLACK_S`]. Read-only; an absent, unreadable or empty store is an `Err` naming why, never a guess.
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

    /// gen3 `running`'s pick: the newest session in the seat's own worktree, active since its live process started.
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
