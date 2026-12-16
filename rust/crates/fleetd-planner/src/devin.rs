//! A Devin seat's running subagents, read from the Devin CLI's own session store (gen3 fleetd/devinsessions.py, its read
//! half: `running`; `store_of` and the session pick are duty 2's, fleetd_seats::devinstore): the memo writer counts a Devin seat's lanes here, since it keeps no Claude-shaped
//! subagent transcripts for the census to walk (seatlive.rs).
//!
//! The store is `<data home>/devin/cli/sessions.db`, the data home the seat's launch line names (`XDG_DATA_HOME`) or the
//! `devin-cli` folder its record's `config_home` sits in. A subagent of the seat's newest session in its own worktree is
//! running until its parent's thread records its end (a background subagent's completion notice, a foreground one's tool
//! result), or its own thread ends on a finished assistant turn; a head last touched before the seat's live process
//! started died with an earlier run. Every read uses a bounded process-wide read-only connection cache keyed by normalized
//! path and validated per call against `(dev, ino)` from `symlink_metadata` (failing closed on symlinks or rotation) plus
//! `PRAGMA data_version` so unchanged recounts skip SQL table scans. An absent or unreadable store is None and a why,
//! never 0. The end scan is incremental per store and session, as gen3's `_SCANS` memo keeps it (`ended`), and persists
//! its watermark atomically (`0600`) under the planner's state dir so restarts skip already-scanned nodes.
//!
//! Gen3's file is duty 2's (ledger py_file:fleetd/devinsessions.py); its fold writer stays there.

use rusqlite::types::Value as Sql;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// (running subagent ids, session, why): `running`'s answer.
pub(crate) type Running = (Option<Vec<String>>, Option<String>, Option<String>);

pub(crate) use fleetd_seats::devinstore::store_of;
use fleetd_seats::devinstore::{BEFORE_RUN, NEWEST_IN_DIR_SQL, NEWEST_SQL, START_SLACK_S};

fn abspath(p: &str) -> String {
    let joined = if p.starts_with('/') { p.to_owned() } else {
        std::env::current_dir().map_or_else(|_| p.to_owned(), |d| d.join(p).to_string_lossy().into_owned())
    };
    crate::census::normpath(&joined)
}

fn text(v: &Sql) -> Option<String> {
    match v {
        Sql::Text(s) => Some(s.clone()),
        Sql::Integer(i) => Some(i.to_string()),
        _ => None,
    }
}

fn number(v: &Sql) -> Option<f64> {
    match v {
        Sql::Integer(i) => Some(*i as f64),
        Sql::Real(f) => Some(*f),
        _ => None,
    }
}

fn message(con: &Connection, session: &Sql, node: i64) -> rusqlite::Result<Option<Value>> {
    let mut st = con.prepare_cached("select chat_message from message_nodes where session_id = ? and node_id = ?")?;
    let mut rows = st.query(rusqlite::params![session, node])?;
    Ok(match rows.next()? {
        Some(r) => r.get::<_, Option<String>>(0)?.and_then(|m| serde_json::from_str::<Value>(&m).ok()).filter(Value::is_object),
        None => None,
    })
}

/// The subagent a parent-thread message records ending (gen3 `_ENDED`, anchored at the message's start).
fn ended_agent(content: &str) -> Option<String> {
    let s = content.trim_start();
    let word = |t: &str| t.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-').collect::<String>();
    if let Some(rest) = s.strip_prefix("<subagent_completion_notification>") {
        let id = rest.trim_start().strip_prefix("[Background subagent with agent_id=")?;
        let w = word(id);
        return (!w.is_empty() && id[w.len()..].starts_with(" completed]")).then_some(w);
    }
    let id = s.strip_prefix("Subagent agent_id=")?;
    let w = word(id);
    let rest = &id[w.len()..];
    (!w.is_empty() && (rest.starts_with(" completed") || rest.starts_with(" failed"))).then_some(w)
}

/// What one store's session's end scan has read (gen3 `_SCANS`): the store file's (dev, inode), the nodes it covers
/// (low, high], each ended agent's newest end node, and when it was last asked.
struct Scan {
    ino: (u64, u64),
    low: i64,
    high: i64,
    ended: BTreeMap<String, i64>,
    seen: Instant,
}

struct ScanStore {
    entries: BTreeMap<(PathBuf, String), Scan>,
    loaded_dirs: BTreeSet<PathBuf>,
}

impl ScanStore {
    const fn new() -> Self {
        Self { entries: BTreeMap::new(), loaded_dirs: BTreeSet::new() }
    }
}

/// Every store's sessions' scans, the process's own (gen3 `_SCANS`, SCAN_TTL_S, SCAN_CAP).
static SCANS: Mutex<ScanStore> = Mutex::new(ScanStore::new());
const SCAN_TTL: Duration = Duration::from_secs(3600);
const SCAN_CAP: usize = 64;
const PERSIST_FILE: &str = "devin-scans.json";
const PERSIST_VERSION: u32 = 1;
const PERSIST_MAX_BYTES: u64 = 1 << 20;

#[derive(Serialize, Deserialize)]
struct PersistedScans {
    v: u32,
    entries: Vec<PersistedScan>,
}

#[derive(Serialize, Deserialize)]
struct PersistedScan {
    path: String,
    dev: u64,
    ino: u64,
    session: String,
    low: i64,
    high: i64,
    ended: BTreeMap<String, i64>,
}

/// Query cache key inside one cached `sessions.db` at a fixed `PRAGMA data_version`:
/// `(normalized working_directory, since_f64_bits)`.
type QueryKey = (Option<String>, Option<u64>);

struct CachedDb {
    ino: (u64, u64),
    real: PathBuf,
    conn: Connection,
    data_version: Option<i64>,
    results: BTreeMap<QueryKey, Running>,
    seen: Instant,
}

/// Bounded process-wide read-only SQLite connection cache, keyed by normalized `PathBuf` and validated per call by
/// `(dev, ino)` from `symlink_metadata` + `PRAGMA data_version`.
static CONNS: Mutex<BTreeMap<PathBuf, CachedDb>> = Mutex::new(BTreeMap::new());
const CONN_CAP: usize = 16;
const RESULTS_CAP: usize = 64;

fn since_bits(since: Option<f64>) -> Option<u64> {
    since.map(|s| if s == 0.0 { 0.0_f64.to_bits() } else { s.to_bits() })
}

fn prune_scans(entries: &mut BTreeMap<(PathBuf, String), Scan>, now: Instant) {
    entries.retain(|_, s| now.duration_since(s.seen) <= SCAN_TTL);
    while entries.len() > SCAN_CAP {
        let Some(oldest) = entries.iter().min_by_key(|(_, s)| s.seen).map(|(k, _)| k.clone()) else { break };
        entries.remove(&oldest);
    }
}

fn snapshot_scans(entries: &BTreeMap<(PathBuf, String), Scan>) -> Vec<PersistedScan> {
    entries
        .iter()
        .take(SCAN_CAP)
        .map(|((path, session), scan)| PersistedScan {
            path: path.to_string_lossy().into_owned(),
            dev: scan.ino.0,
            ino: scan.ino.1,
            session: session.clone(),
            low: scan.low,
            high: scan.high,
            ended: scan.ended.clone(),
        })
        .collect()
}

fn read_persisted_scans(state_dir: &Path) -> Vec<PersistedScan> {
    let Ok(dir_meta) = std::fs::symlink_metadata(state_dir) else { return Vec::new() };
    if !dir_meta.file_type().is_dir() {
        return Vec::new();
    }
    let path = state_dir.join(PERSIST_FILE);
    let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(&path, PERSIST_MAX_BYTES, false) else {
        return Vec::new();
    };
    let Ok(doc) = serde_json::from_slice::<PersistedScans>(&bytes) else {
        return Vec::new();
    };
    if doc.v != PERSIST_VERSION {
        return Vec::new();
    }
    doc.entries
}

fn write_persisted_scans(state_dir: &Path, entries: Vec<PersistedScan>) {
    if let Ok(meta) = std::fs::symlink_metadata(state_dir) {
        if !meta.file_type().is_dir() {
            return;
        }
    } else if fleetd_infra::fs::create_private_dirs(state_dir).is_err() {
        return;
    }
    let doc = PersistedScans { v: PERSIST_VERSION, entries };
    let Ok(bytes) = serde_json::to_vec(&doc) else { return };
    let _ = fleetd_infra::fs::replace_atomic(
        &state_dir.join(PERSIST_FILE),
        &bytes,
        fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
    );
}

fn ensure_scans_loaded(state_dir: &Path) {
    let dir_key = PathBuf::from(abspath(&state_dir.to_string_lossy()));
    {
        let store = SCANS.lock().unwrap_or_else(|p| p.into_inner());
        if store.loaded_dirs.contains(&dir_key) {
            return;
        }
    }
    let loaded = read_persisted_scans(state_dir);
    let mut store = SCANS.lock().unwrap_or_else(|p| p.into_inner());
    if store.loaded_dirs.len() >= SCAN_CAP {
        store.loaded_dirs.clear();
    }
    store.loaded_dirs.insert(dir_key);
    let now = Instant::now();
    for item in loaded.into_iter().take(SCAN_CAP) {
        if item.path.is_empty() || item.low > item.high {
            continue;
        }
        let key = (PathBuf::from(item.path), item.session);
        store.entries.entry(key).or_insert(Scan {
            ino: (item.dev, item.ino),
            low: item.low,
            high: item.high,
            ended: item.ended,
            seen: now,
        });
    }
    prune_scans(&mut store.entries, now);
}

/// Merge into `ended` the ends the session's nodes in (low, high] record (gen3 `_scan`).
fn scan(con: &Connection, session: &Sql, low: i64, high: i64, ended: &mut BTreeMap<String, i64>) -> rusqlite::Result<()> {
    let mut st = con.prepare_cached(
        "select node_id, chat_message from message_nodes where session_id = ? and node_id > ? and node_id <= ? and instr(chat_message, 'agent_id=') > 0",
    )?;
    for row in st.query_map(rusqlite::params![session, low, high], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)))? {
        let (node, raw) = row?;
        let msg = raw.and_then(|m| serde_json::from_str::<Value>(&m).ok()).unwrap_or_default();
        if !matches!(msg["role"].as_str(), Some("system" | "tool")) {
            continue;
        }
        if let Some(agent) = msg["content"].as_str().and_then(ended_agent) {
            let e = ended.entry(agent).or_insert(node);
            *e = (*e).max(node);
        }
    }
    Ok(())
}

/// {agent: its newest end node} over the session's nodes past `floor` (gen3 `_ended`). Incremental: the CLI allocates node
/// ids in order and writes an end once, so the memo keeps what it read and a read scans only the nodes past its newest, and
/// the gap under its lowest floor when a head below every earlier floor appears. Another inode, or a newest node id that
/// went backwards, scans afresh. When `state_dir` is given, watermarks load once and persist atomically (`0600`) only on
/// change. Without `identity` it is the full scan.
fn ended(
    con: &Connection,
    session: &Sql,
    floor: i64,
    identity: Option<(&Path, (u64, u64))>,
    state_dir: Option<&Path>,
) -> rusqlite::Result<BTreeMap<String, i64>> {
    let newest: Option<i64> = {
        let mut st = con.prepare_cached("select max(node_id) from message_nodes where session_id = ?")?;
        st.query_row([session], |r| r.get(0))?
    };
    let Some(newest) = newest else { return Ok(BTreeMap::new()) };
    let Some((real, ino)) = identity else {
        let mut out = BTreeMap::new();
        scan(con, session, floor, newest, &mut out)?;
        return Ok(out);
    };
    if let Some(sd) = state_dir {
        ensure_scans_loaded(sd);
    }
    let key = (real.to_path_buf(), text(session).unwrap_or_default());
    let memo = SCANS.lock().unwrap_or_else(|p| p.into_inner()).entries.remove(&key);
    let (low, mut found, dirty) = match memo {
        Some(m) if m.ino == ino && newest >= m.high => {
            let (mut low, mut found, mut dirty) = (m.low, m.ended, false);
            if floor < low {
                scan(con, session, floor, low, &mut found)?;
                low = floor;
                dirty = true;
            }
            if newest > m.high {
                scan(con, session, m.high, newest, &mut found)?;
                dirty = true;
            }
            (low, found, dirty)
        }
        _ => {
            let mut found = BTreeMap::new();
            scan(con, session, floor, newest, &mut found)?;
            (floor.min(newest), found, true)
        }
    };
    let answer = found.iter().filter(|(_, node)| **node > floor).map(|(a, n)| (a.clone(), *n)).collect();
    let now = Instant::now();
    let snapshot = {
        let mut store = SCANS.lock().unwrap_or_else(|p| p.into_inner());
        store.entries.insert(key, Scan { ino, low, high: newest, ended: std::mem::take(&mut found), seen: now });
        prune_scans(&mut store.entries, now);
        (dirty && state_dir.is_some()).then(|| snapshot_scans(&store.entries))
    };
    if let (Some(sd), Some(entries)) = (state_dir, snapshot) {
        write_persisted_scans(sd, entries);
    }
    Ok(answer)
}

/// The running subagents of `session` (gen3 `_live` over `_ended`'s scan), newest head first. `identity`, the store `con`
/// reads, lets the end scan be incremental (`ended`).
fn live(
    con: &Connection,
    session: &Sql,
    since: Option<f64>,
    identity: Option<(&Path, (u64, u64))>,
    state_dir: Option<&Path>,
) -> rusqlite::Result<Vec<String>> {
    let mut st = con.prepare_cached(
        "select agent_id, chain_node_id, updated_at from subagent_heads where session_id = ? order by updated_at desc",
    )?;
    let heads: Vec<(Sql, i64, Sql)> = st.query_map([session], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
    let heads: Vec<_> = heads.into_iter().filter(|h| since.is_none_or(|s| number(&h.2).is_some_and(|at| at >= s - START_SLACK_S))).collect();
    let Some(floor) = heads.iter().map(|h| h.1).min() else { return Ok(Vec::new()) };
    let ended = ended(con, session, floor, identity, state_dir)?;
    let mut out = Vec::new();
    for (agent, head, _) in heads {
        let agent = text(&agent).unwrap_or_default();
        if ended.get(&agent).is_some_and(|e| *e > head) {
            continue;
        }
        let done = message(con, session, head)?.is_some_and(|m| m["role"] == "assistant" && m["metadata"]["finish_reason"] == "stop");
        if !done {
            out.push(agent);
        }
    }
    Ok(out)
}

fn open_cached(path: &Path, ino: (u64, u64), norm: &Path) -> rusqlite::Result<CachedDb> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    let _ = conn.busy_timeout(Duration::from_secs(2));
    // Bound SQLite's per-connection page cache to 1 MiB (landfab.rs:261).
    let _ = conn.execute_batch("PRAGMA cache_size = -1024;");
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| norm.to_path_buf());
    Ok(CachedDb { ino, real, conn, data_version: None, results: BTreeMap::new(), seen: Instant::now() })
}

fn read_running(
    con: &Connection,
    dir: Option<&str>,
    since: Option<f64>,
    identity: Option<(&Path, (u64, u64))>,
    state_dir: Option<&Path>,
) -> rusqlite::Result<Running> {
    let mut st = match dir {
        Some(_) => con.prepare_cached(NEWEST_IN_DIR_SQL)?,
        None => con.prepare_cached(NEWEST_SQL)?,
    };
    let mut rows = match dir {
        Some(d) => st.query([d])?,
        None => st.query([])?,
    };
    let Some(row) = rows.next()? else { return Ok((Some(Vec::new()), None, None)) };
    let (session, at): (Sql, Sql) = (row.get(0)?, row.get(1)?);
    let name = text(&session);
    if since.is_some_and(|s| number(&at).is_none_or(|a| a < s - START_SLACK_S)) {
        return Ok((None, name, Some(BEFORE_RUN.into())));
    }
    Ok((Some(live(con, &session, since, identity, state_dir)?), name, None))
}

/// (running subagent ids, session, why) of the seat's newest session in `directory` (gen3 `running`); (None, _, why) when
/// unread. `since`, the live process's start, binds the read to that run. `state_dir`, when given, persists incremental
/// end-scan watermarks atomically (`0600`) across restarts.
pub(crate) fn running(path: &Path, directory: Option<&str>, since: Option<f64>, state_dir: Option<&Path>) -> Running {
    let shown = path.to_string_lossy();
    let norm = PathBuf::from(abspath(&shown));
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            CONNS.lock().unwrap_or_else(|p| p.into_inner()).remove(&norm);
            return (None, None, Some(format!("{shown} is absent")));
        }
        Err(_) => {
            CONNS.lock().unwrap_or_else(|p| p.into_inner()).remove(&norm);
            return (None, None, Some(format!("{shown} did not open (OperationalError)")));
        }
    };
    if !meta.file_type().is_file() {
        CONNS.lock().unwrap_or_else(|p| p.into_inner()).remove(&norm);
        return (None, None, Some(format!("{shown} is not a regular file")));
    }
    let ino = (meta.dev(), meta.ino());
    let dir = directory.filter(|d| !d.is_empty()).map(abspath);
    let qkey: QueryKey = (dir.clone(), since_bits(since));

    let mut conns = CONNS.lock().unwrap_or_else(|p| p.into_inner());
    let needs_open = conns.get(&norm).is_none_or(|c| c.ino != ino);
    if needs_open {
        conns.remove(&norm);
        let opened = match open_cached(path, ino, &norm) {
            Ok(c) => c,
            Err(_) => return (None, None, Some(format!("{shown} did not open (OperationalError)"))),
        };
        conns.insert(norm.clone(), opened);
        while conns.len() > CONN_CAP {
            let Some(oldest) = conns.iter().filter(|(k, _)| *k != &norm).min_by_key(|(_, c)| c.seen).map(|(k, _)| k.clone()) else {
                break;
            };
            conns.remove(&oldest);
        }
    }

    let answer = {
        let entry = conns.get_mut(&norm).expect("connection cached");
        entry.seen = Instant::now();
        entry.conn.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0)).and_then(|dv| {
            if entry.data_version == Some(dv) {
                if let Some(hit) = entry.results.get(&qkey) {
                    return Ok(hit.clone());
                }
            } else {
                entry.data_version = Some(dv);
                entry.results.clear();
            }
            let computed = read_running(&entry.conn, dir.as_deref(), since, Some((&entry.real, entry.ino)), state_dir)?;
            if entry.results.len() >= RESULTS_CAP {
                entry.results.clear();
            }
            entry.results.insert(qkey, computed.clone());
            Ok(computed)
        })
    };
    match answer {
        Ok(res) => res,
        Err(_) => {
            conns.remove(&norm);
            (None, None, Some(format!("{shown} did not read (DatabaseError)")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A store in the CLI's own shape (its unique (session, node) index) with historical sessions, one active session
    /// holding `nodes` message nodes of about 4 KiB, one subagent head at node 1, and no end yet.
    fn synthetic_store(path: &Path, nodes: i64) {
        let con = Connection::open(path).unwrap();
        con.execute_batch(
            "pragma journal_mode = wal;
             create table sessions (id text primary key, last_activity_at real, working_directory text);
             create table subagent_heads (session_id text not null, agent_id text not null, chain_node_id integer not null,
                 updated_at real not null, primary key (session_id, agent_id));
             create table message_nodes (row_id integer primary key autoincrement, session_id text not null,
                 node_id integer not null, chat_message text not null, unique (session_id, node_id));",
        )
        .unwrap();
        let pad = "x".repeat(4000);
        let dir_pad = "d".repeat(200);
        let tx = con.unchecked_transaction().unwrap();
        for i in 0..1000 {
            tx.execute(
                "insert into sessions values (?, ?, ?)",
                rusqlite::params![format!("old-{i}"), 1_900_000_000.0 + i as f64, format!("/hist/{dir_pad}/{i}")],
            )
            .unwrap();
        }
        tx.execute("insert into sessions values ('s1', 2000000000.0, '/w')", []).unwrap();
        tx.execute("insert into subagent_heads values ('s1', 'a1', 1, 2000000000.0)", []).unwrap();
        for node in 1..=nodes {
            let msg = json!({"role": "tool", "content": format!("agent_id= progress {pad}")}).to_string();
            tx.execute("insert into message_nodes (session_id, node_id, chat_message) values ('s1', ?, ?)", rusqlite::params![node, msg]).unwrap();
        }
        tx.commit().unwrap();
    }

    fn evict_for_test(db_path: &Path, state_dir: &Path) {
        let norm = PathBuf::from(abspath(&db_path.to_string_lossy()));
        let real = std::fs::canonicalize(db_path).unwrap_or_else(|_| norm.clone());
        let dir_key = PathBuf::from(abspath(&state_dir.to_string_lossy()));
        CONNS.lock().unwrap_or_else(|p| p.into_inner()).remove(&norm);
        let mut store = SCANS.lock().unwrap_or_else(|p| p.into_inner());
        store.entries.retain(|(p, _), _| p != &norm && p != &real);
        store.loaded_dirs.remove(&dir_key);
    }

    /// 12-12 22:08Z / 12-14 Gate 2 on the hub: planner-seatlive reopened a 10 GB Devin sessions.db cold every recount
    /// and lost in-memory `SCANS` on restart (568 MB cold + 114 MB periodic bursts). Proves:
    /// 1. Repeated unchanged recounts use the cached connection + `PRAGMA data_version` fast-path (tiny `rchar`, 0 writes).
    /// 2. Simulated cold restart reloads the persisted `0600` watermark (`10x-100x` less `rchar` than cold scan, 0 writes).
    /// 3. External commits (end message, new session) invalidate `data_version` immediately.
    /// 4. DB replacement (new inode), DB corruption/symlink, and watermark corruption/symlink fail closed safely.
    #[test]
    fn a_second_read_of_an_unchanged_store_scans_no_message_again() {
        let dir = std::env::temp_dir().join(format!("g5devinscan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let store = dir.join("sessions.db");
        synthetic_store(&store, 2000);

        // 1. Cold fill
        let t0 = Instant::now();
        let before_cold = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let first = running(&store, Some("/w"), None, Some(&state_dir));
        let cold_read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before_cold);
        let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(first.0, Some(vec!["a1".to_owned()]), "a1 runs: no end recorded: {first:?}");

        let persist = state_dir.join(PERSIST_FILE);
        let persist_meta = std::fs::symlink_metadata(&persist).expect("persisted watermark written");
        assert_eq!(persist_meta.mode() & 0o777, 0o600, "persisted watermark must be mode 0600");
        let persist_ino = (persist_meta.dev(), persist_meta.ino());

        // 2. Single warm hit + 20 repeated unchanged recounts via cached Connection + PRAGMA data_version fast-path
        let tw1 = Instant::now();
        let before_w1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let warm1 = running(&store, Some("/w"), None, Some(&state_dir));
        let warm1_read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before_w1);
        let warm1_ms = tw1.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(warm1, first);

        let t1 = Instant::now();
        let before_warm = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..20 {
            let again = running(&store, Some("/w"), None, Some(&state_dir));
            assert_eq!(again, first, "unchanged recount must match cold fill");
        }
        let warm_read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before_warm);
        let warm_ms = t1.elapsed().as_secs_f64() * 1000.0;
        let meta_after_warm = std::fs::symlink_metadata(&persist).unwrap();
        assert_eq!((meta_after_warm.dev(), meta_after_warm.ino()), persist_ino, "quiet ticks must not rewrite watermark");

        // 3. Simulated cold restart: drop in-memory caches, keep persisted watermark
        evict_for_test(&store, &state_dir);
        let t2 = Instant::now();
        let before_restart = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let after_restart = running(&store, Some("/w"), None, Some(&state_dir));
        let restart_read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before_restart);
        let restart_ms = t2.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(after_restart, first, "cold restart must produce bit-identical answer");
        let meta_after_restart = std::fs::symlink_metadata(&persist).unwrap();
        assert_eq!((meta_after_restart.dev(), meta_after_restart.ino()), persist_ino, "unchanged cold restart must not rewrite watermark");

        eprintln!(
            "MEASURE devin_sqlite: cold_rchar={cold_read} cold_ms={cold_ms:.3} warm1_rchar={warm1_read} warm1_ms={warm1_ms:.3} warm20_rchar={warm_read} warm20_ms={warm_ms:.3} restart_rchar={restart_read} restart_ms={restart_ms:.3}"
        );
        assert!(warm_read < 64 << 10, "20 unchanged recounts must use data_version fast-path (< 64 KiB, got {warm_read} bytes)");
        assert!(
            restart_read * 10 < cold_read && restart_read < 512 << 10,
            "cold restart with persisted watermark must read >=10x less than cold scan (restart={restart_read}, cold={cold_read})"
        );

        // 4. External writes: end message + new session must invalidate data_version immediately
        let con = Connection::open(&store).unwrap();
        let end = json!({"role": "tool", "content": "Subagent agent_id=a1 completed"}).to_string();
        con.execute("insert into message_nodes (session_id, node_id, chat_message) values ('s1', 2001, ?)", [end]).unwrap();
        drop(con);
        let before_end = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let ended_res = running(&store, Some("/w"), None, Some(&state_dir));
        let end_read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before_end);
        assert_eq!(ended_res.0, Some(Vec::new()), "a1's end is read: {ended_res:?}");
        assert!(end_read < 512 << 10, "a node the store gains is read alone ({end_read} bytes)");

        let con = Connection::open(&store).unwrap();
        con.execute_batch(
            "insert into sessions values ('s2', 2000000100.0, '/w');
             insert into subagent_heads values ('s2', 'a2', 1, 2000000100.0);",
        )
        .unwrap();
        drop(con);
        let s2 = running(&store, Some("/w"), None, Some(&state_dir));
        assert_eq!(s2.0, Some(vec!["a2".to_owned()]), "new session must invalidate data_version: {s2:?}");
        assert_eq!(s2.1.as_deref(), Some("s2"));

        // 5. Watermark fail-closed: corrupt or symlinked devin-scans.json falls back cleanly to normal scan
        std::fs::write(&persist, b"{corrupt json").unwrap();
        evict_for_test(&store, &state_dir);
        assert_eq!(running(&store, Some("/w"), None, Some(&state_dir)).0, Some(vec!["a2".to_owned()]));
        let decoy = dir.join("decoy.json");
        std::fs::write(&decoy, b"{}").unwrap();
        let _ = std::fs::remove_file(&persist);
        std::os::unix::fs::symlink(&decoy, &persist).unwrap();
        evict_for_test(&store, &state_dir);
        assert_eq!(running(&store, Some("/w"), None, Some(&state_dir)).0, Some(vec!["a2".to_owned()]));

        // 6. Fail-closed on DB: rotation (new inode), symlink, and corruption
        let rotated = dir.join("sessions.new.db");
        {
            let con = Connection::open(&rotated).unwrap();
            con.execute_batch(
                "create table sessions (id text primary key, last_activity_at real, working_directory text);
                 create table subagent_heads (session_id text not null, agent_id text not null, chain_node_id integer not null,
                     updated_at real not null, primary key (session_id, agent_id));
                 create table message_nodes (row_id integer primary key autoincrement, session_id text not null,
                     node_id integer not null, chat_message text not null, unique (session_id, node_id));
                 insert into sessions values ('s3', 2000000200.0, '/w');
                 insert into subagent_heads values ('s3', 'a3', 1, 2000000200.0);",
            )
            .unwrap();
        }
        let _ = std::fs::remove_file(dir.join("sessions.db-wal"));
        let _ = std::fs::remove_file(dir.join("sessions.db-shm"));
        std::fs::rename(&rotated, &store).unwrap();
        let after_rot = running(&store, Some("/w"), None, Some(&state_dir));
        assert_eq!(after_rot.0, Some(vec!["a3".to_owned()]), "rotated DB (new inode) must reopen fresh: {after_rot:?}");

        let target = dir.join("real.db");
        std::fs::rename(&store, &target).unwrap();
        std::os::unix::fs::symlink(&target, &store).unwrap();
        let sym_res = running(&store, Some("/w"), None, Some(&state_dir));
        assert!(sym_res.0.is_none() && sym_res.2.is_some(), "symlinked DB must fail closed: {sym_res:?}");

        std::fs::remove_file(&store).unwrap();
        let _ = std::fs::remove_file(dir.join("sessions.db-wal"));
        let _ = std::fs::remove_file(dir.join("sessions.db-shm"));
        std::fs::write(&store, b"not a valid sqlite database at all").unwrap();
        let corrupt_res = running(&store, Some("/w"), None, Some(&state_dir));
        assert!(corrupt_res.0.is_none() && corrupt_res.2.is_some(), "corrupted DB must fail closed: {corrupt_res:?}");

        evict_for_test(&store, &state_dir);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
