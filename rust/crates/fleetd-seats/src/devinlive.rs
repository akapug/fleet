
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
pub type Running = (Option<Vec<String>>, Option<String>, Option<String>);

pub use crate::devinstore::store_of;
use crate::devinstore::{BEFORE_RUN, NEWEST_IN_DIR_SQL, NEWEST_SQL, START_SLACK_S};

fn abspath(p: &str) -> String {
    let joined = if p.starts_with('/') { p.to_owned() } else {
        std::env::current_dir().map_or_else(|_| p.to_owned(), |d| d.join(p).to_string_lossy().into_owned())
    };
    crate::pytext::abs_normpath(&joined)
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

fn ended_agent(content: &str) -> Option<String> {
    completion(content).map(|(agent, _)| agent)
}

/// Pair the id with the text after the CLI's completion header, not the enclosing notification.
fn completion(content: &str) -> Option<(String, &str)> {
    let s = content.trim_start();
    fn report(header: &str) -> &str { header.split_once('\n').map_or("", |(_, body)| body) }
    let word = |t: &str| t.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-').collect::<String>();
    if let Some(rest) = s.strip_prefix("<subagent_completion_notification>") {
        let id = rest.trim_start().strip_prefix("[Background subagent with agent_id=")?;
        let w = word(id);
        let tail = &id[w.len()..];
        let done = tail.starts_with(" completed]")
            || tail.starts_with(" failed]")
            || tail.starts_with(" cancelled]")
            || tail.starts_with(" stopped]")
            || tail.starts_with(" errored]");
        return (!w.is_empty() && done).then_some((w, report(id)));
    }
    if let Some(id) = s.strip_prefix("Subagent agent_id=") {
        let w = word(id);
        let rest = &id[w.len()..];
        return (!w.is_empty() && (rest.starts_with(" completed") || rest.starts_with(" failed"))).then_some((w, report(id)));
    }
    let id = s.strip_prefix("Subagent ")?;
    let w = word(id);
    let rest = &id[w.len()..];
    (!w.is_empty() && (rest.starts_with(" completed.") || rest.starts_with(" exited with an error."))).then_some((w, report(id)))
}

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
type BriefKey = (String, Option<u64>);

struct CachedDb {
    ino: (u64, u64),
    real: PathBuf,
    conn: Connection,
    has_parent_node_id: bool,
    data_version: Option<i64>,
    results: BTreeMap<QueryKey, Running>,
    briefs: BTreeMap<BriefKey, Vec<Brief>>,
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

fn scan(con: &Connection, session: &Sql, low: i64, high: i64, ended: &mut BTreeMap<String, i64>) -> rusqlite::Result<()> {
    let mut st = con.prepare_cached(
        "select node_id, chat_message from message_nodes where session_id = ? and node_id > ? and node_id <= ? and (instr(chat_message, 'agent_id=') > 0 or instr(chat_message, 'Subagent ') > 0)",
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
    // Snapshot without removing so concurrent readers do not lose the watermark and stampede into cold scans.
    let memo = {
        let store = SCANS.lock().unwrap_or_else(|p| p.into_inner());
        store.entries.get(&key).map(|m| (m.ino, m.low, m.high, m.ended.clone()))
    };
    let (low, found, dirty) = match memo {
        Some((m_ino, m_low, m_high, mut found)) if m_ino == ino && newest >= m_high => {
            let (mut low, mut dirty) = (m_low, false);
            if floor < low {
                scan(con, session, floor, low, &mut found)?;
                low = floor;
                dirty = true;
            }
            if newest > m_high {
                scan(con, session, m_high, newest, &mut found)?;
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
        match store.entries.get_mut(&key) {
            Some(cur) if cur.ino == ino && newest >= cur.high => {
                cur.low = cur.low.min(low);
                cur.high = cur.high.max(newest);
                for (a, n) in found {
                    let e = cur.ended.entry(a).or_insert(n);
                    *e = (*e).max(n);
                }
                cur.seen = now;
            }
            _ => {
                store.entries.insert(key, Scan { ino, low, high: newest, ended: found, seen: now });
            }
        }
        prune_scans(&mut store.entries, now);
        (dirty && state_dir.is_some()).then(|| snapshot_scans(&store.entries))
    };
    if let (Some(sd), Some(entries)) = (state_dir, snapshot) {
        write_persisted_scans(sd, entries);
    }
    Ok(answer)
}

fn head_done(m: &Value) -> bool {
    (m["role"] == "assistant" && m["metadata"]["finish_reason"] == "stop")
        || (m["role"] == "system" && m["content"].as_str() == Some("[Response interrupted by user]"))
}

fn live_heads(
    con: &Connection,
    session: &Sql,
    since: Option<f64>,
    identity: Option<(&Path, (u64, u64))>,
    state_dir: Option<&Path>,
) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut st = con.prepare_cached(
        "select agent_id, chain_node_id, updated_at from subagent_heads where session_id = ? order by updated_at desc",
    )?;
    let heads: Vec<(Sql, i64, Sql)> = st.query_map([session], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
    let mut active = Vec::new();
    for (agent, head, at) in heads {
        if !since.is_none_or(|s| number(&at).is_some_and(|t| t >= s - START_SLACK_S)) {
            continue;
        }
        if message(con, session, head)?.as_ref().is_some_and(head_done) {
            continue;
        }
        active.push((text(&agent).unwrap_or_default(), head));
    }
    let Some(floor) = active.iter().map(|(_, h)| *h).min() else { return Ok(Vec::new()) };
    let ended = ended(con, session, floor, identity, state_dir)?;
    active.retain(|(agent, head)| !ended.get(agent).is_some_and(|e| *e > *head));
    Ok(active)
}

fn live(
    con: &Connection,
    session: &Sql,
    since: Option<f64>,
    identity: Option<(&Path, (u64, u64))>,
    state_dir: Option<&Path>,
) -> rusqlite::Result<Vec<String>> {
    Ok(live_heads(con, session, since, identity, state_dir)?.into_iter().map(|(a, _)| a).collect())
}

fn open_cached(path: &Path, ino: (u64, u64), norm: &Path) -> rusqlite::Result<CachedDb> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    let _ = conn.busy_timeout(Duration::from_secs(2));
    // Bound SQLite's per-connection page cache to 1 MiB (landfab.rs:261).
    let _ = conn.execute_batch("PRAGMA cache_size = -1024;");
    let has_parent_node_id = conn
        .prepare("pragma table_info(message_nodes)")
        .and_then(|mut st| {
            let cols: Vec<String> = st.query_map([], |r| r.get::<_, String>(1))?.filter_map(Result::ok).collect();
            Ok(cols.iter().any(|c| c == "parent_node_id"))
        })
        .unwrap_or(false);
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| norm.to_path_buf());
    Ok(CachedDb {
        ino,
        real,
        conn,
        has_parent_node_id,
        data_version: None,
        results: BTreeMap::new(),
        briefs: BTreeMap::new(),
        seen: Instant::now(),
    })
}

fn with_cached_db<T>(
    path: &Path,
    norm: &Path,
    ino: (u64, u64),
    f: impl FnOnce(&mut CachedDb, i64) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let mut conns = CONNS.lock().unwrap_or_else(|p| p.into_inner());
    let needs_open = conns.get(norm).is_none_or(|c| c.ino != ino);
    if needs_open {
        conns.remove(norm);
        let opened = open_cached(path, ino, norm)?;
        conns.insert(norm.to_path_buf(), opened);
        while conns.len() > CONN_CAP {
            let Some(oldest) = conns.iter().filter(|(k, _)| k.as_path() != norm).min_by_key(|(_, c)| c.seen).map(|(k, _)| k.clone()) else {
                break;
            };
            conns.remove(&oldest);
        }
    }
    let answer = {
        let entry = conns.get_mut(norm).expect("connection cached");
        entry.seen = Instant::now();
        entry.conn.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0)).and_then(|dv| {
            if entry.data_version != Some(dv) {
                entry.data_version = Some(dv);
                entry.results.clear();
                entry.briefs.clear();
            }
            f(entry, dv)
        })
    };
    if answer.is_err() {
        conns.remove(norm);
    }
    answer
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

/// The nodes' clock may lead the wall's record by this much: a limit's end written just before the door wrote its entry counts.
const WALL_SLACK_S: f64 = 120.0;

/// The `(agent_id, chain_node_id)` of each subagent whose newest end since `wall` is an error `limit` reads as a usage
/// limit: the CLI calls such a one completed and puts the refusal under an `[Error]` line, written when the limit lifts.
fn limit_ended(con: &Connection, session: &str, wall: f64, limit: &dyn Fn(&str) -> bool) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut st = con.prepare_cached("select created_at, chat_message from message_nodes where session_id = ? order by node_id desc")?;
    let mut rows = st.query([session])?;
    let (mut seen, mut cut) = (BTreeSet::new(), Vec::new());
    while let Some(row) = rows.next()? {
        if number(&row.get::<_, Sql>(0)?).is_some_and(|at| at < wall - WALL_SLACK_S) {
            break;
        }
        let Some(raw) = row.get::<_, Option<String>>(1)?.filter(|m| m.contains("ubagent")) else { continue };
        let msg = serde_json::from_str::<Value>(&raw).unwrap_or_default();
        if !matches!(msg["role"].as_str(), Some("system" | "tool")) {
            continue;
        }
        let Some(content) = msg["content"].as_str() else { continue };
        let Some((agent, body)) = completion(content) else { continue };
        // Only the first nonblank line after the completion header is the CLI's error slot.
        // A successful report may quote the same refusal later. Still retire older ends for this id.
        let first = body.lines().find(|line| !line.trim().is_empty());
        if seen.insert(agent.clone()) && first.is_some_and(|line| line.starts_with("[Error] ") && limit(line)) {
            cut.push(agent);
        }
    }
    let mut st = con.prepare_cached("select chain_node_id from subagent_heads where session_id = ? and agent_id = ?")?;
    cut.into_iter()
        .map(|agent| {
            let head = st.query([session, &agent])?.next()?.map(|r| r.get::<_, i64>(0)).transpose()?;
            Ok((agent, head.unwrap_or(0)))
        })
        .collect()
}

/// How many subagents of `session` run now, for a door that ends its process (duty 2's crate::seatmem `processes_work`):
/// [`live`] over the one session, sharing `CONNS` and the end scan's memo with the memo writer. A store that does not
/// read is Err.
pub fn running_of(path: &Path, session: &str, since: Option<f64>) -> Result<u64, String> {
    running_ids(path, session, since).map(|a| a.len() as u64)
}

/// The agent ids of [`running_of`]'s set (`fleet seat helpers` lists what that counts).
pub fn running_ids(path: &Path, session: &str, since: Option<f64>) -> Result<Vec<String>, String> {
    let unread = |_| format!("{} did not read (DatabaseError)", path.display());
    let norm = PathBuf::from(abspath(&path.to_string_lossy()));
    let meta = std::fs::symlink_metadata(path).map_err(|e| {
        CONNS.lock().unwrap_or_else(|p| p.into_inner()).remove(&norm);
        format!("{} did not read ({})", path.display(), e.kind())
    })?;
    if !meta.file_type().is_file() {
        CONNS.lock().unwrap_or_else(|p| p.into_inner()).remove(&norm);
        return Err(format!("{} is not a regular file", path.display()));
    }
    let ino = (meta.dev(), meta.ino());
    with_cached_db(path, &norm, ino, |db, _| {
        live(&db.conn, &Sql::Text(session.to_owned()), since, Some((&db.real, db.ino)), None)
    })
    .map_err(unread)
}

/// What the parent's thread says when a background subagent starts; the agent id follows.
const STARTED: &str = "Background subagent started with agent_id=";
/// Nodes one step of the backward fallback search reads, and how long one call may spend on fallback steps.
const BRIEF_STEP: i64 = 256;
const BRIEF_BUDGET: Duration = Duration::from_millis(120);
/// Maximum `chat_message` octet length scanned for a start notice (~350 B in Devin CLI; skips 50-500 KiB rule blobs).
const START_MAX_BYTES: i64 = 8192;
/// Window past a subagent chain root checked for its start notice (all 49 live heads fell within +5..+116).
const ROOT_JUMP_WINDOW: i64 = 256;
/// Maximum `parent_node_id` hops walked from a subagent head back to its root.
const ROOT_CHAIN_MAX_DEPTH: i64 = 4096;
/// Maximum spawn `agent_id -> tool_call_id` mappings cached per session in `STARTS`.
const STARTS_CALLS_CAP: usize = 256;
/// Bytes of a brief kept: a row is named near its start.
const BRIEF_BYTES: usize = 8192;

/// One store's session's start notices: the nodes searched (low, high] and each agent's spawn call.
struct Starts {
    ino: (u64, u64),
    low: i64,
    high: i64,
    calls: BTreeMap<String, String>,
}

static STARTS: Mutex<BTreeMap<(PathBuf, String), Starts>> = Mutex::new(BTreeMap::new());

/// One running subagent's brief: its agent id and the title and task its parent's `run_subagent` call gave it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Brief {
    pub agent: String,
    pub title: String,
    pub task: String,
}

/// [`briefs_of`]'s answer: every running subagent's brief that read, plus any running subagents whose brief was not
/// reached before budget/lookup failed (`unread`), so a half answer always says that it is half.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Briefs {
    pub briefs: Vec<Brief>,
    pub unread: Vec<String>,
}

impl Briefs {
    pub fn is_complete(&self) -> bool {
        self.unread.is_empty()
    }
}

fn parse_start_notice(raw: Option<String>) -> Option<(String, String)> {
    let msg = raw.and_then(|m| serde_json::from_str::<Value>(&m).ok())?;
    if msg["role"].as_str() != Some("tool") {
        return None;
    }
    let rest = msg["content"].as_str()?.trim_start().strip_prefix(STARTED)?;
    let agent: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-').collect();
    let call = msg["tool_call_id"].as_str().filter(|_| !agent.is_empty())?;
    Some((agent, call.to_owned()))
}

fn starts(con: &Connection, session: &str, low: i64, high: i64, calls: &mut BTreeMap<String, String>) -> rusqlite::Result<()> {
    let mut st = con.prepare_cached(
        "select chat_message from message_nodes where session_id = ?1 and node_id > ?2 and node_id <= ?3 and octet_length(chat_message) < ?4 and instr(chat_message, ?5) > 0",
    )?;
    for raw in st.query_map(rusqlite::params![session, low, high, START_MAX_BYTES, STARTED], |r| r.get::<_, Option<String>>(0))? {
        if let Some((agent, call)) = parse_start_notice(raw?) {
            calls.insert(agent, call);
        }
    }
    Ok(())
}

/// Walk a subagent's `parent_node_id` chain from its head back to its root (`parent_node_id IS NULL`).
fn root_of(con: &Connection, session: &str, head: i64) -> rusqlite::Result<Option<i64>> {
    let mut st = con.prepare_cached(
        "with recursive c(nid, pid, depth) as (
            select node_id, parent_node_id, 0 from message_nodes where session_id = ?1 and node_id = ?2
            union all
            select m.node_id, m.parent_node_id, c.depth + 1
            from message_nodes m join c on m.session_id = ?1 and m.node_id = c.pid
            where c.pid is not null and c.depth < ?3
        )
        select nid from c where pid is null limit 1",
    )?;
    let mut rows = st.query(rusqlite::params![session, head, ROOT_CHAIN_MAX_DEPTH])?;
    Ok(match rows.next()? {
        Some(r) => r.get::<_, Option<i64>>(0)?,
        None => None,
    })
}

/// Find `agent`'s background start notice immediately after its chain `root` (`octet_length` skips large rule blobs).
fn start_call_near_root(con: &Connection, session: &str, root: i64, agent: &str) -> rusqlite::Result<Option<String>> {
    let needle = format!("{STARTED}{agent}");
    let mut st = con.prepare_cached(
        "select chat_message from message_nodes where session_id = ?1 and node_id >= ?2 and node_id <= ?3 and octet_length(chat_message) < ?4 and instr(chat_message, ?5) > 0 order by node_id asc",
    )?;
    let mut rows = st.query(rusqlite::params![session, root, root.saturating_add(ROOT_JUMP_WINDOW), START_MAX_BYTES, needle])?;
    while let Some(r) = rows.next()? {
        if let Some((found, call)) = parse_start_notice(r.get::<_, Option<String>>(0)?) {
            if found == agent {
                return Ok(Some(call));
            }
        }
    }
    Ok(None)
}

/// Foreground / missing-`tool_call_state` fallback: read the subagent's own initial `role = "user"` message right after `root`.
fn root_user_task(con: &Connection, session: &str, root: i64) -> rusqlite::Result<Option<String>> {
    let mut st = con.prepare_cached(
        "select node_id, parent_node_id, chat_message from message_nodes where session_id = ?1 and node_id > ?2 and node_id <= ?3 order by node_id asc",
    )?;
    let mut rows = st.query(rusqlite::params![session, root, root.saturating_add(16)])?;
    let mut chain = BTreeSet::from([root]);
    while let Some(r) = rows.next()? {
        let (nid, pid, raw): (i64, Option<i64>, Option<String>) = (r.get(0)?, r.get(1)?, r.get(2)?);
        if !pid.is_some_and(|p| chain.contains(&p)) {
            continue;
        }
        chain.insert(nid);
        let Some(msg) = raw.and_then(|m| serde_json::from_str::<Value>(&m).ok()) else { continue };
        if msg["role"].as_str() == Some("user") {
            if let Some(s) = msg["content"].as_str().filter(|s| !s.is_empty()) {
                return Ok(Some(s[..s.floor_char_boundary(BRIEF_BYTES)].to_owned()));
            }
        }
    }
    Ok(None)
}

type StartCalls = (BTreeMap<String, String>, BTreeMap<String, String>, Vec<String>);

/// Resolve each active `(agent, head)`'s spawn call (via `parent_node_id` root-jump first, then bounded backward scan)
/// and report any active agent whose brief was not reached before `budget` ran out.
fn start_calls_with_budget(
    con: &Connection,
    has_parent_node_id: bool,
    key: (PathBuf, String),
    ino: (u64, u64),
    active: &[(String, i64)],
    budget: Duration,
) -> rusqlite::Result<StartCalls> {
    let session = key.1.clone();
    let newest: i64 = con
        .prepare_cached("select max(node_id) from message_nodes where session_id = ?")?
        .query_row([&session], |r| r.get::<_, Option<i64>>(0))?
        .unwrap_or(0);
    let mut memo = STARTS.lock().unwrap_or_else(|p| p.into_inner());
    if memo.len() >= SCAN_CAP && !memo.contains_key(&key) {
        memo.clear();
    }
    let fresh = || Starts { ino, low: newest, high: newest, calls: BTreeMap::new() };
    let s = memo.entry(key).or_insert_with(fresh);
    if s.ino != ino || newest < s.high {
        *s = fresh();
    } else if newest - s.high > BRIEF_STEP * 8 {
        // Keep immutable agent -> tool_call_id mappings across large node jumps instead of discarding them.
        s.low = newest;
        s.high = newest;
    }

    // Fast path: jump directly to each uncached live subagent's chain root via `parent_node_id`.
    let mut roots: BTreeMap<String, i64> = BTreeMap::new();
    if has_parent_node_id {
        for (agent, head) in active {
            if s.calls.contains_key(agent) {
                continue;
            }
            if let Some(root) = root_of(con, &session, *head)? {
                if let Some(call) = start_call_near_root(con, &session, root, agent)? {
                    s.calls.insert(agent.clone(), call);
                } else {
                    roots.insert(agent.clone(), root);
                }
            }
        }
    }

    // Fallback: incremental forward + bounded backward scan for schemas without `parent_node_id` or wide bursts.
    let mut budget_hit = false;
    if active.iter().any(|(a, _)| !s.calls.contains_key(a)) {
        if newest > s.high {
            starts(con, &session, s.high, newest, &mut s.calls)?;
            s.high = newest;
        }
        let began = Instant::now();
        while s.low > 0 && active.iter().any(|(a, _)| !s.calls.contains_key(a)) {
            if began.elapsed() >= budget {
                budget_hit = true;
                break;
            }
            let to = (s.low - BRIEF_STEP).max(0);
            starts(con, &session, to, s.low, &mut s.calls)?;
            s.low = to;
        }
        if s.low > 0 && active.iter().any(|(a, _)| !s.calls.contains_key(a)) {
            budget_hit = true;
        }
    }

    // Foreground / unstarted-notice fallback: read the subagent's own first user message right after its chain root.
    let mut direct_tasks = BTreeMap::new();
    for (agent, _) in active {
        if s.calls.contains_key(agent) {
            continue;
        }
        if let Some(&root) = roots.get(agent) {
            if let Some(task) = root_user_task(con, &session, root)? {
                direct_tasks.insert(agent.clone(), task);
            }
        }
    }

    // Bound cached calls per session without evicting currently active agents.
    if s.calls.len() > STARTS_CALLS_CAP {
        let live_set: BTreeSet<&str> = active.iter().map(|(a, _)| a.as_str()).collect();
        s.calls.retain(|a, _| live_set.contains(a.as_str()));
    }

    let mut calls = BTreeMap::new();
    let mut unread = Vec::new();
    for (agent, _) in active {
        if let Some(call) = s.calls.get(agent) {
            calls.insert(agent.clone(), call.clone());
        } else if !direct_tasks.contains_key(agent) && budget_hit {
            unread.push(agent.clone());
        }
    }
    Ok((calls, direct_tasks, unread))
}

/// A wall's start and what reads a usage limit's line ([`cut_of`]).
type Cut<'a> = (f64, &'a dyn Fn(&str) -> bool);

fn briefs_of_inner(
    path: &Path,
    session: &str,
    since: Option<f64>,
    state_dir: Option<&Path>,
    budget: Duration,
    cut: Option<Cut<'_>>,
) -> Result<Briefs, String> {
    let unread_err = |_| format!("{} did not read (DatabaseError)", path.display());
    let norm = PathBuf::from(abspath(&path.to_string_lossy()));
    let meta = std::fs::symlink_metadata(path).map_err(|e| {
        CONNS.lock().unwrap_or_else(|p| p.into_inner()).remove(&norm);
        format!("{} did not read ({})", path.display(), e.kind())
    })?;
    if !meta.file_type().is_file() {
        CONNS.lock().unwrap_or_else(|p| p.into_inner()).remove(&norm);
        return Err(format!("{} is not a regular file", path.display()));
    }
    let ino = (meta.dev(), meta.ino());
    let bkey: BriefKey = (session.to_owned(), since_bits(since));
    with_cached_db(path, &norm, ino, |db, _| {
        if let Some(hit) = db.briefs.get(&bkey).filter(|_| cut.is_none()) {
            return Ok(Briefs { briefs: hit.clone(), unread: Vec::new() });
        }
        let mut active = live_heads(&db.conn, &Sql::Text(session.to_owned()), since, Some((&db.real, db.ino)), state_dir)?;
        if let Some((wall, limit)) = cut {
            for one in limit_ended(&db.conn, session, wall, limit)? {
                if !active.iter().any(|(a, _)| *a == one.0) {
                    active.push(one);
                }
            }
        }
        if active.is_empty() && cut.is_none() {
            if db.briefs.len() >= RESULTS_CAP {
                db.briefs.clear();
            }
            db.briefs.insert(bkey, Vec::new());
            return Ok(Briefs { briefs: Vec::new(), unread: Vec::new() });
        }
        let (calls, direct_tasks, mut unread) =
            start_calls_with_budget(&db.conn, db.has_parent_node_id, (db.real.clone(), session.to_owned()), db.ino, &active, budget)?;
        let mut st = db.conn.prepare_cached("select tool_call_json from tool_call_state where session_id = ? and tool_call_id = ?")?;
        let mut out = Vec::new();
        for (agent, head) in &active {
            if let Some(call) = calls.get(agent) {
                let raw: Option<String> = st.query(rusqlite::params![session, call])?.next()?.map(|r| r.get(0)).transpose()?.flatten();
                if let Some(doc) = raw.and_then(|j| serde_json::from_str::<Value>(&j).ok()) {
                    let word = |k: &str| {
                        let s = doc["rawInput"][k].as_str().unwrap_or("");
                        s[..s.floor_char_boundary(BRIEF_BYTES)].to_owned()
                    };
                    out.push(Brief { agent: agent.clone(), title: word("title"), task: word("task") });
                } else if db.has_parent_node_id {
                    if let Some(task) = root_of(&db.conn, session, *head)?.and_then(|r| root_user_task(&db.conn, session, r).ok().flatten()) {
                        out.push(Brief { agent: agent.clone(), title: String::new(), task });
                    } else {
                        unread.push(agent.clone());
                    }
                } else {
                    unread.push(agent.clone());
                }
            } else if let Some(task) = direct_tasks.get(agent) {
                out.push(Brief { agent: agent.clone(), title: String::new(), task: task.clone() });
            }
        }
        if unread.is_empty() && cut.is_none() {
            if db.briefs.len() >= RESULTS_CAP {
                db.briefs.clear();
            }
            db.briefs.insert(bkey, out.clone());
        }
        Ok(Briefs { briefs: out, unread })
    })
    .map_err(unread_err)
}

/// The briefs of `session`'s running subagents ([`running_of`]'s set), sharing `CONNS` + `PRAGMA data_version` caching
/// and jumping to each live helper's `parent_node_id` root so deep helpers read on the first call. Any running helper
/// whose brief could not be reached is named in [`Briefs::unread`] so a half answer is never mistaken for complete.
pub fn briefs_of(path: &Path, session: &str, since: Option<f64>, state_dir: Option<&Path>) -> Result<Briefs, String> {
    briefs_of_inner(path, session, since, state_dir, BRIEF_BUDGET, None)
}

/// The subagents a usage limit's wall that began at `wall` cut and that have not ended since: those that still run
/// ([`briefs_of`]) and those whose newest end is a limit's ([`limit_ended`]).
pub fn cut_of(path: &Path, session: &str, since: Option<f64>, wall: f64, limit: &dyn Fn(&str) -> bool) -> Result<Briefs, String> {
    briefs_of_inner(path, session, since, None, BRIEF_BUDGET, Some((wall, limit)))
}

/// Heap census readings for `devinlive`'s bounded process-wide connection, end-scan, and start-notice caches.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    vec![
        fleetd_infra::heap::Reading::new("seats.devinlive.conns", "devinlive.rs:CONNS", "CONN_CAP")
            .bound(CONN_CAP)
            .read(&CONNS, |r, map| {
                let bytes: usize = map
                    .iter()
                    .map(|(p, db)| p.as_os_str().len() + db.real.as_os_str().len() + 4096 + db.results.len() * 128 + db.briefs.len() * 512)
                    .sum();
                r.entries(map.len()).bytes(bytes as u64)
            }),
        fleetd_infra::heap::Reading::new("seats.devinlive.scans", "devinlive.rs:SCANS", "SCAN_CAP")
            .bound(SCAN_CAP)
            .read(&SCANS, |r, store| {
                let bytes: usize = store
                    .entries
                    .iter()
                    .map(|((p, s), sc)| p.as_os_str().len() + s.len() + sc.ended.len() * 48 + 64)
                    .sum();
                r.entries(store.entries.len()).bytes(bytes as u64)
            }),
        fleetd_infra::heap::Reading::new("seats.devinlive.starts", "devinlive.rs:STARTS", "SCAN_CAP")
            .bound(SCAN_CAP)
            .read(&STARTS, |r, map| {
                let bytes: usize = map
                    .iter()
                    .map(|((p, s), st)| p.as_os_str().len() + s.len() + st.calls.len() * 96 + 64)
                    .sum();
                r.entries(map.len()).bytes(bytes as u64)
            }),
    ]
}

pub fn running(path: &Path, directory: Option<&str>, since: Option<f64>, state_dir: Option<&Path>) -> Running {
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

    let answer = with_cached_db(path, &norm, ino, |entry, _| {
        if let Some(hit) = entry.results.get(&qkey) {
            return Ok(hit.clone());
        }
        let computed = read_running(&entry.conn, dir.as_deref(), since, Some((&entry.real, entry.ino)), state_dir)?;
        if entry.results.len() >= RESULTS_CAP {
            entry.results.clear();
        }
        entry.results.insert(qkey, computed.clone());
        Ok(computed)
    });
    match answer {
        Ok(res) => res,
        Err(_) => (None, None, Some(format!("{shown} did not read (DatabaseError)"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // danger: false-green: resuming a helper that reported success can repeat finished work.
    #[test]
    fn a_report_quoting_the_limit_is_not_a_limit_end() {
        let con = Connection::open_in_memory().unwrap();
        con.execute_batch("create table message_nodes(session_id text, node_id integer, created_at real, chat_message text);
            create table subagent_heads(session_id text, agent_id text, chain_node_id integer);").unwrap();
        let error = "[Error] Reached free model rate limit. Upgrade to Max for higher limits.";
        for (id, agent, lead) in [(1, "cut", ""), (2, "done", "Fixed the reported error:\n")] {
            let content = format!("<subagent_completion_notification>\n[Background subagent with agent_id={agent} completed]\n\n{lead}{error}\n</subagent_completion_notification>");
            let msg = serde_json::json!({"role": "system", "content": content});
            con.execute("insert into message_nodes values ('s', ?, 101, ?)", rusqlite::params![id, msg.to_string()]).unwrap();
        }
        let cut = limit_ended(&con, "s", 100.0, &|line| line.contains("Reached free model rate limit")).unwrap();
        assert_eq!(cut, vec![("cut".to_owned(), 0)]);
    }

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
        STARTS.lock().unwrap_or_else(|p| p.into_inner()).retain(|(p, _), _| p != &norm && p != &real);
    }

    /// Proves:
    /// 1. Repeated unchanged recounts use the cached connection + `PRAGMA data_version` fast-path (tiny `rchar`, 0
    ///    writes).
    /// 2. Simulated cold restart reloads the persisted `0600` watermark (`10x-100x` less `rchar` than cold scan, 0
    ///    writes).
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
        assert_eq!(running_of(&store, "s1", None), Ok(0), "the relaunch door's count reads the end too");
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
        // The door that ends a process asks one session, and a head from before that process ran is not of it.
        assert_eq!((running_of(&store, "s2", None), running_of(&store, "s2", Some(2_000_000_900.0))), (Ok(1), Ok(0)));
        assert!(running_of(&dir.join("absent.db"), "s2", None).is_err(), "unread is never none");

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

    // danger: reached-people: deep running Devin helpers miss their row on read 1 and cold reads stall hooks/plan.
    #[test]
    fn briefs_of_finds_deep_helper_on_first_read_with_small_io_and_drops_ended() {
        let dir = std::env::temp_dir().join(format!("g5devinbriefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("sessions.db");
        {
            let con = Connection::open(&store).unwrap();
            con.execute_batch(
                "pragma journal_mode = wal;
                 create table sessions (id text primary key, last_activity_at real, working_directory text);
                 create table subagent_heads (session_id text not null, agent_id text not null, chain_node_id integer not null,
                     updated_at real not null, primary key (session_id, agent_id));
                 create table message_nodes (row_id integer primary key autoincrement, session_id text not null,
                     node_id integer not null, parent_node_id integer, chat_message text not null,
                     unique (session_id, node_id));
                 create table tool_call_state (session_id text not null, tool_call_id text not null,
                     tool_call_json text, primary key (session_id, tool_call_id));",
            )
            .unwrap();
            let tx = con.unchecked_transaction().unwrap();
            tx.execute("insert into sessions values ('metal', 2000.0, '/w')", []).unwrap();
            let stop = json!({"role": "assistant", "content": "done", "metadata": {"finish_reason": "stop"}}).to_string();
            for i in 1..=40_i64 {
                tx.execute("insert into message_nodes (session_id, node_id, parent_node_id, chat_message) values ('metal', ?, null, ?)", rusqlite::params![i, &stop]).unwrap();
                tx.execute("insert into subagent_heads values ('metal', ?, ?, 1500.0)", rusqlite::params![format!("done{i:02}"), i]).unwrap();
            }
            let rules = json!({"role": "system", "content": format!("<rules>{}</rules>", "r".repeat(60_000))}).to_string();
            let root = json!({"role": "system", "content": "You are a subagent of Devin."}).to_string();
            let start = json!({"role": "tool", "tool_call_id": "call-14988", "content": "Background subagent started with agent_id=b48eb5fb."}).to_string();
            let tc = json!({"toolCallId": "call-14988", "rawInput": {"title": "build task/24988", "task": "Work task/24988."}}).to_string();
            tx.execute("insert into tool_call_state values ('metal', 'call-14988', ?)", [&tc]).unwrap();
            tx.execute("insert into message_nodes (session_id, node_id, parent_node_id, chat_message) values ('metal', 100, null, ?)", [&root]).unwrap();
            tx.execute("insert into message_nodes (session_id, node_id, parent_node_id, chat_message) values ('metal', 101, 100, ?)", [&rules]).unwrap();
            tx.execute("insert into message_nodes (session_id, node_id, parent_node_id, chat_message) values ('metal', 105, 99, ?)", [&start]).unwrap();
            let filler = json!({"role": "tool", "content": format!("agent_id=noise {}", "x".repeat(8000))}).to_string();
            for n in 110..5110_i64 {
                tx.execute("insert into message_nodes (session_id, node_id, parent_node_id, chat_message) values ('metal', ?, ?, ?)", rusqlite::params![n, n - 1, &filler]).unwrap();
            }
            let tool = json!({"role": "tool", "content": "Output"}).to_string();
            tx.execute("insert into message_nodes (session_id, node_id, parent_node_id, chat_message) values ('metal', 5140, 100, ?)", [&tool]).unwrap();
            tx.execute("insert into message_nodes (session_id, node_id, parent_node_id, chat_message) values ('metal', 5150, 5140, ?)", [&tool]).unwrap();
            tx.execute("insert into subagent_heads values ('metal', 'b48eb5fb', 5150, 1999.0)", []).unwrap();
            let interrupted = json!({"role": "system", "content": "[Response interrupted by user]"}).to_string();
            tx.execute("insert into message_nodes (session_id, node_id, parent_node_id, chat_message) values ('metal', 5160, null, ?)", [&interrupted]).unwrap();
            tx.execute("insert into subagent_heads values ('metal', 'dead_int', 5160, 1998.0)", []).unwrap();
            tx.commit().unwrap();
        }
        evict_for_test(&store, &dir);
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let first = briefs_of(&store, "metal", None, None).unwrap();
        let cold_read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(first.is_complete(), "1st read must be complete: {first:?}");
        assert_eq!(first.briefs.iter().map(|b| b.agent.as_str()).collect::<Vec<_>>(), vec!["b48eb5fb"]);
        assert!(first.briefs[0].title.contains("14988"));
        assert!(cold_read < 4 << 20, "cold 1st read must be <4 MiB (got {cold_read})");
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert_eq!(briefs_of(&store, "metal", None, None).unwrap().briefs.len(), 1);
        assert!(fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1) < 64 << 10);
        // Zero-budget half-read on schema without parent_node_id must report unread, never silent complete.
        let half_db = dir.join("half.db");
        {
            let con = Connection::open(&half_db).unwrap();
            con.execute_batch(
                "create table subagent_heads (session_id text, agent_id text, chain_node_id integer, updated_at real);
                 create table message_nodes (session_id text, node_id integer, chat_message text, unique (session_id, node_id));
                 create table tool_call_state (session_id text, tool_call_id text, tool_call_json text);",
            ).unwrap();
            con.execute("insert into message_nodes values ('m', 1, ?)", [json!({"role": "tool", "tool_call_id": "c1", "content": "Background subagent started with agent_id=a1"}).to_string()]).unwrap();
            con.execute("insert into message_nodes values ('m', 500, ?)", [json!({"role": "tool", "content": "run"}).to_string()]).unwrap();
            con.execute("insert into subagent_heads values ('m', 'a1', 500, 2000.0)", []).unwrap();
        }
        let half = briefs_of_inner(&half_db, "m", None, None, Duration::ZERO, None).unwrap();
        assert!(!half.is_complete() && half.unread == vec!["a1".to_owned()], "half answer must name unread: {half:?}");
        {
            let con = Connection::open(&store).unwrap();
            let end = json!({"role": "system", "content": "<subagent_completion_notification>\n[Background subagent with agent_id=b48eb5fb failed]"}).to_string();
            con.execute("insert into message_nodes (session_id, node_id, parent_node_id, chat_message) values ('metal', 5170, 5109, ?)", [&end]).unwrap();
        }
        assert!(briefs_of(&store, "metal", None, None).unwrap().briefs.is_empty());
        evict_for_test(&store, &dir);
        evict_for_test(&half_db, &dir);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
