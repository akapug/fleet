//! The store is `<data home>/devin/cli/sessions.db`, the data home the seat's launch line names (`XDG_DATA_HOME`) or the
//! `devin-cli` folder its record's `config_home` sits in. Several seats may share one data home, so a read is scoped to
//! the seat's own worktree, and a session last active before the seat's live process started died with an earlier run.

use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Where the CLI keeps its store under a data home.
pub const STORE: &str = "devin/cli/sessions.db";
pub const LOCKS: &str = "session_locks";
pub(crate) const STORE_BUSY: std::time::Duration = std::time::Duration::from_secs(2);
/// Maximum distinct Devin SQLite stores kept open read-only in this process.
const DEVIN_CONN_CAP: usize = 16;
/// Maximum cached query results held per open store at one `PRAGMA data_version`.
const DEVIN_QUERY_CAP: usize = 256;
/// Maximum sessions indexed per Devin store for incremental `subagent_of_call` lookup.
const CALL_INDEX_SESSIONS_CAP: usize = 8;
/// Maximum indexed message nodes kept per session before pruning outside active windows.
const CALL_INDEX_MAX_NODES: usize = 4096;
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

pub fn native_store(record: &Map<String, Value>) -> Option<PathBuf> {
    data_home(record.get("config_home").and_then(Value::as_str)).map(|h| Path::new(&h).join(STORE))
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

#[derive(Default)]
struct SessionCallIndex {
    max_seen_top: i64,
    scanned: Vec<(i64, i64)>,
    parents: std::collections::HashMap<i64, Option<i64>>,
    call_nodes: std::collections::HashMap<String, Vec<i64>>,
    unparsed_nodes: Vec<i64>,
}

impl SessionCallIndex {
    fn reset(&mut self) {
        self.max_seen_top = 0;
        self.scanned.clear();
        self.parents.clear();
        self.call_nodes.clear();
        self.unparsed_nodes.clear();
    }

    fn missing_ranges(&self, lo: i64, hi: i64) -> Vec<(i64, i64)> {
        if lo >= hi {
            return Vec::new();
        }
        let mut missing = Vec::new();
        let mut cur = lo;
        for &(s_lo, s_hi) in &self.scanned {
            if s_hi <= cur {
                continue;
            }
            if s_lo >= hi {
                break;
            }
            if s_lo > cur {
                missing.push((cur, s_lo.min(hi)));
            }
            cur = cur.max(s_hi);
            if cur >= hi {
                break;
            }
        }
        if cur < hi {
            missing.push((cur, hi));
        }
        missing
    }

    fn record_scanned(&mut self, lo: i64, hi: i64) {
        if lo >= hi {
            return;
        }
        self.scanned.push((lo, hi));
        self.scanned.sort_unstable();
        let mut merged: Vec<(i64, i64)> = Vec::with_capacity(self.scanned.len());
        for (a, b) in self.scanned.drain(..) {
            if let Some(last) = merged.last_mut().filter(|(_, end)| a <= *end) {
                *last = (last.0, last.1.max(b));
            } else {
                merged.push((a, b));
            }
        }
        self.scanned = merged;
    }

    fn record_node(&mut self, node_id: i64, parent_id: Option<i64>, chat_message: &str) {
        self.parents.insert(node_id, parent_id);
        match extract_call_ids(chat_message) {
            Ok(ids) => {
                for id in ids {
                    let list = self.call_nodes.entry(id).or_default();
                    if let Err(pos) = list.binary_search(&node_id) {
                        list.insert(pos, node_id);
                    }
                }
            }
            Err(()) => {
                if let Err(pos) = self.unparsed_nodes.binary_search(&node_id) {
                    self.unparsed_nodes.insert(pos, node_id);
                }
            }
        }
    }

    fn find_in_range(&self, call: &str, past: i64, to: i64) -> Option<Option<i64>> {
        let list = self.call_nodes.get(call)?;
        let &nid = list.iter().rev().find(|&&nid| nid > past && nid <= to)?;
        Some(self.parents.get(&nid).copied().flatten())
    }

    fn has_unparsed_in_range(&self, past: i64, to: i64) -> bool {
        self.unparsed_nodes.iter().any(|&nid| nid > past && nid <= to)
    }

    fn prune_if_needed(&mut self, top: i64, main: i64) {
        if self.parents.len() <= CALL_INDEX_MAX_NODES {
            return;
        }
        let keep = CALL_NODES + CHAIN_BACK as i64;
        let w1 = (top - keep, top);
        let w2 = (main - keep, main + keep);
        let in_win = |nid: i64| (nid > w1.0 && nid <= w1.1) || (nid > w2.0 && nid <= w2.1);
        self.parents.retain(|&nid, _| in_win(nid));
        self.call_nodes.retain(|_, list| {
            list.retain(|&nid| in_win(nid));
            !list.is_empty()
        });
        self.unparsed_nodes.retain(|&nid| in_win(nid));
        let mut clipped = Vec::new();
        for &(a, b) in &self.scanned {
            for (wa, wb) in [w1, w2] {
                let lo = a.max(wa);
                let hi = b.min(wb);
                if lo < hi {
                    clipped.push((lo, hi));
                }
            }
        }
        self.scanned.clear();
        for (a, b) in clipped {
            self.record_scanned(a, b);
        }
    }

    fn heap_bytes(&self) -> usize {
        let parents_b = self.parents.capacity() * (std::mem::size_of::<i64>() + std::mem::size_of::<Option<i64>>() + 8);
        let calls_b: usize = self
            .call_nodes
            .iter()
            .map(|(k, v)| k.capacity() + v.capacity() * std::mem::size_of::<i64>() + 48)
            .sum();
        let ranges_b = self.scanned.capacity() * std::mem::size_of::<(i64, i64)>();
        let unparsed_b = self.unparsed_nodes.capacity() * std::mem::size_of::<i64>();
        parents_b + calls_b + ranges_b + unparsed_b
    }
}

fn extract_call_ids(chat_message: &str) -> Result<Vec<String>, ()> {
    let val: Value = serde_json::from_str(chat_message).map_err(|_| ())?;
    let Some(obj) = val.as_object() else {
        return Ok(Vec::new());
    };
    let mut ids = Vec::new();
    if let Some(id) = obj.get("tool_call_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        ids.push(id.to_owned());
    }
    if let Some(arr) = obj.get("tool_calls").and_then(Value::as_array) {
        for item in arr {
            if let Some(id) = item.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                ids.push(id.to_owned());
            }
        }
    }
    if let Some(arr) = obj.get("content").and_then(Value::as_array) {
        for item in arr {
            for field in ["id", "tool_use_id"] {
                if let Some(id) = item.get(field).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    ids.push(id.to_owned());
                }
            }
        }
    }
    Ok(ids)
}

#[derive(Default)]
struct StoreCallIndex {
    ino: (u64, u64),
    tick: u64,
    sessions: BTreeMap<String, (u64, std::sync::Arc<Mutex<SessionCallIndex>>)>,
}

#[derive(Default)]
struct DevinCallIndexPool {
    tick: u64,
    stores: BTreeMap<PathBuf, StoreCallIndex>,
}

static DEVIN_CALL_INDEX: OnceLock<Mutex<DevinCallIndexPool>> = OnceLock::new();

fn devin_call_index() -> &'static Mutex<DevinCallIndexPool> {
    DEVIN_CALL_INDEX.get_or_init(Default::default)
}

fn session_call_index(key: &Path, ino: (u64, u64), session: &str) -> std::sync::Arc<Mutex<SessionCallIndex>> {
    let mut pool = devin_call_index().lock().unwrap_or_else(|e| e.into_inner());
    pool.tick = pool.tick.wrapping_add(1);
    let pool_tick = pool.tick;
    let needs_evict = !pool.stores.contains_key(key) && pool.stores.len() >= DEVIN_CONN_CAP;
    if needs_evict {
        if let Some(oldest) = pool.stores.iter().min_by_key(|(_, s)| s.tick).map(|(k, _)| k.clone()) {
            pool.stores.remove(&oldest);
        }
    }
    let store = pool.stores.entry(key.to_path_buf()).or_default();
    if store.ino != ino {
        store.ino = ino;
        store.sessions.clear();
    }
    store.tick = pool_tick;
    if let Some((t, arc)) = store.sessions.get_mut(session) {
        *t = pool_tick;
        return std::sync::Arc::clone(arc);
    }
    while store.sessions.len() >= CALL_INDEX_SESSIONS_CAP {
        let Some(oldest) = store.sessions.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) else {
            break;
        };
        store.sessions.remove(&oldest);
    }
    let arc = std::sync::Arc::new(Mutex::new(SessionCallIndex::default()));
    store.sessions.insert(session.to_owned(), (pool_tick, std::sync::Arc::clone(&arc)));
    arc
}

/// Heap census reading for the bounded Devin SQLite connection + query cache and call index.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    vec![
        fleetd_infra::heap::Reading::new(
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
        }),
        fleetd_infra::heap::Reading::new(
            "seats.devinstore.call_index",
            "devinstore.rs:DEVIN_CALL_INDEX",
            "DEVIN_CONN_CAP * CALL_INDEX_SESSIONS_CAP",
        )
        .bound(DEVIN_CONN_CAP * CALL_INDEX_SESSIONS_CAP)
        .read(devin_call_index(), |r, pool| {
            let mut entries = 0usize;
            let mut bytes = 0usize;
            for (p, st) in &pool.stores {
                bytes += p.as_os_str().len() + 64;
                for (sid, (_, idx)) in &st.sessions {
                    entries += 1;
                    bytes += sid.capacity() + 64;
                    if let Ok(guard) = idx.try_lock() {
                        bytes += guard.heap_bytes();
                    }
                }
            }
            r.entries(entries).bytes(bytes as u64)
        }),
    ]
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

fn has_prompt_history(conn: &rusqlite::Connection) -> bool {
    conn.query_row(
        "select 1 from sqlite_master where type = 'table' and name = 'prompt_history'",
        [],
        |_| Ok(()),
    )
    .is_ok()
}

fn unix_to_rfc3339(ts: i64) -> String {
    fleetd_infra::time::UtcTimestamp::from_unix_parts(ts, 0)
        .map(|t| t.to_string())
        .unwrap_or_default()
}

/// User-typed prompts recorded for `session`, oldest first as `(id, rfc3339_ts, text)`.
/// Reads `prompt_history` (`is_shell = 0`) when present (~14 ms vs ~8 s scanning `message_nodes` on a
/// 10 GiB `sessions.db`, holding the exact same distinct prompt set), falling back to `message_nodes`
/// (`role == "user"`, `metadata.is_user_input == true`, `metadata.telemetry.source == "user"`) only
/// on minimal schemas without `prompt_history`. Read-only through the pooled SQLite handle.
pub fn session_user_messages(store: &Path, session: &str) -> Result<Vec<(i64, String, String)>, String> {
    if session.is_empty() {
        return Ok(Vec::new());
    }
    let shown = store.display().to_string();
    with_cached_db(store, |db| {
        if has_prompt_history(&db.conn) {
            let mut stmt = db
                .conn
                .prepare_cached(
                    "select id, timestamp, content from prompt_history \
                     where session_id = ? and is_shell = 0 \
                     order by timestamp asc, id asc",
                )
                .map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
            let mut rows = stmt
                .query([session])
                .map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
            let mut out = Vec::new();
            while let Some(row) = rows.next().map_err(|_| format!("{shown} did not read (DatabaseError)"))? {
                let id: i64 = row.get(0).map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
                let ts: i64 = row.get(1).map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
                let text: String = row.get(2).map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
                if text.trim().is_empty() {
                    continue;
                }
                out.push((id, unix_to_rfc3339(ts), text));
            }
            return Ok(out);
        }
        let mut stmt = db
            .conn
            .prepare_cached(
                "select node_id, created_at, chat_message from message_nodes \
                 where session_id = ? \
                   and instr(chat_message, '\"role\":\"user\"') > 0 \
                   and instr(chat_message, '\"is_user_input\":true') > 0 \
                   and instr(chat_message, '\"source\":\"user\"') > 0 \
                 order by node_id asc",
            )
            .map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
        let mut rows = stmt
            .query([session])
            .map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|_| format!("{shown} did not read (DatabaseError)"))? {
            let node_id: i64 = row.get(0).map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
            let created_at: i64 = row.get(1).map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
            let raw: String = row.get(2).map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
            let Ok(Value::Object(msg)) = serde_json::from_str::<Value>(&raw) else { continue };
            if msg.get("role").and_then(Value::as_str) != Some("user") {
                continue;
            }
            let Some(meta) = msg.get("metadata").and_then(Value::as_object) else { continue };
            if meta.get("is_user_input") != Some(&Value::Bool(true)) {
                continue;
            }
            let tel_source = meta
                .get("telemetry")
                .and_then(Value::as_object)
                .and_then(|t| t.get("source"))
                .and_then(Value::as_str);
            if tel_source != Some("user") {
                continue;
            }
            let text = match msg.get("content") {
                Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
                Some(Value::Array(items)) => {
                    let mut parts = Vec::new();
                    for item in items {
                        let Some(obj) = item.as_object() else { continue };
                        if obj.get("type").and_then(Value::as_str) == Some("text") {
                            if let Some(t) = obj.get("text").and_then(Value::as_str) {
                                parts.push(t);
                            }
                        }
                    }
                    let joined = parts.join("\n");
                    if joined.trim().is_empty() { continue; }
                    joined
                }
                _ => continue,
            };
            let ts = meta
                .get("created_at")
                .and_then(Value::as_str)
                .map(|s| s.strip_suffix("+00:00").map_or_else(|| s.to_owned(), |p| format!("{p}Z")))
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    fleetd_infra::time::UtcTimestamp::from_unix_parts(created_at, 0)
                        .map(|t| t.to_string())
                })
                .unwrap_or_default();
            out.push((node_id, ts, text));
        }
        Ok(out)
    })
}

/// User-typed prompts recorded across all Devin sessions belonging to the same seat worktree within
/// `[cutoff_unix_s, ..]`, oldest first as `(session_id, prompt_id, rfc3339_ts, text)`.
/// Resolves the seat's `working_directory` from `sessions` for `session` first, falling back to
/// `worktree`, strictly isolating seats that share one `sessions.db` store.
pub fn seat_user_messages(
    store: &Path,
    session: &str,
    worktree: Option<&str>,
    cutoff_unix_s: i64,
) -> Result<Vec<(String, i64, String, String)>, String> {
    let shown = store.display().to_string();
    with_cached_db(store, |db| {
        if !has_prompt_history(&db.conn) {
            return Ok(Vec::new());
        }
        let session_dir = if !session.is_empty() {
            db.conn
                .query_row(
                    "select working_directory from sessions where id = ?",
                    [session],
                    |r| r.get::<_, String>(0),
                )
                .ok()
                .map(|d| d.trim_end_matches('/').to_owned())
                .filter(|d| !d.is_empty())
        } else {
            None
        };
        let target_dir = session_dir.or_else(|| {
            worktree
                .map(|w| w.trim().trim_end_matches('/').to_owned())
                .filter(|w| !w.is_empty())
        });
        let Some(target_dir) = target_dir else {
            return Ok(Vec::new());
        };
        let mut stmt = db
            .conn
            .prepare_cached(
                "select p.session_id, p.id, p.timestamp, p.content \
                 from prompt_history p \
                 join sessions s on s.id = p.session_id \
                 where rtrim(s.working_directory, '/') = ?1 \
                   and p.is_shell = 0 \
                   and p.timestamp >= ?2 \
                 order by p.timestamp asc, p.id asc",
            )
            .map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
        let mut rows = stmt
            .query(rusqlite::params![target_dir, cutoff_unix_s])
            .map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|_| format!("{shown} did not read (DatabaseError)"))? {
            let sid: String = row.get(0).map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
            let id: i64 = row.get(1).map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
            let ts: i64 = row.get(2).map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
            let text: String = row.get(3).map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
            if text.trim().is_empty() {
                continue;
            }
            out.push((sid, id, unix_to_rfc3339(ts), text));
        }
        Ok(out)
    })
}

/// Cached head cursor from an earlier [`live_talk_since`] walk of one Devin session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveTalkKnown {
    pub ino: (u64, u64),
    pub head: i64,
    pub head_at: i64,
    pub head_hash: u64,
}

/// What [`live_talk_since`] read for a Devin session's main chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveTalkStep {
    pub ino: (u64, u64),
    pub head: i64,
    pub head_at: i64,
    pub head_hash: u64,
    pub newest_at: i64,
    pub nodes_walked: usize,
    pub bytes_walked: usize,
    pub unchanged: bool,
    pub reached_known: bool,
    pub cut: bool,
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Show `see` each message of `session`'s live talk, the main chain from its head back to its root (or stopping before
/// `known.head` when `known` shares `(dev, ino)`), newest first, until `see` answers false. When `known` matches the
/// store's `(dev, ino)` and head node's `(head, created_at, content hash)`, returns `unchanged: true` after reading
/// only the head row instead of re-walking the entire chain.
pub fn live_talk_since(
    record: &Map<String, Value>,
    session: &str,
    max_nodes: usize,
    max_bytes: usize,
    known: Option<LiveTalkKnown>,
    mut see: impl FnMut(&str) -> bool,
) -> Result<LiveTalkStep, String> {
    let store = store_of(record).ok_or("its record names no Devin data home")?;
    let shown = store.display().to_string();
    let unread = || format!("{shown} did not read (DatabaseError)");
    with_cached_db(&store, |db| {
        let head: Option<i64> = match db.conn.query_row("select main_chain_id from sessions where id = ?", [session], |r| r.get(0)) {
            Ok(head) => head,
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(_) => return Err(unread()),
        };
        let head = head.ok_or_else(|| format!("{shown} holds no talk for {session}"))?;
        let mut row = db
            .conn
            .prepare_cached("select parent_node_id, created_at, chat_message from message_nodes where session_id = ? and node_id = ?")
            .map_err(|_| unread())?;
        let (head_parent, head_at, head_said): (Option<i64>, i64, String) = row
            .query_row(rusqlite::params![session, head], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(|_| unread())?;
        let head_hash = fnv1a_64(head_said.as_bytes());
        if known.is_some_and(|k| k.ino == db.ino && k.head == head && k.head_at == head_at && k.head_hash == head_hash)
            && max_nodes > 0
            && head_said.len() <= max_bytes
        {
            return Ok(LiveTalkStep {
                ino: db.ino,
                head,
                head_at,
                head_hash,
                newest_at: head_at,
                nodes_walked: 0,
                bytes_walked: 0,
                unchanged: true,
                reached_known: true,
                cut: false,
            });
        }
        let stop_at = known.filter(|k| k.ino == db.ino && k.head != head).map(|k| k.head);
        let mut step = LiveTalkStep {
            ino: db.ino,
            head,
            head_at,
            head_hash,
            newest_at: 0,
            nodes_walked: 0,
            bytes_walked: 0,
            unchanged: false,
            reached_known: false,
            cut: false,
        };
        let mut first = Some((head_parent, head_at, head_said));
        let mut next = Some(head);
        while let Some(node) = next {
            let (parent, at, said) = if let Some(h) = first.take() {
                h
            } else {
                if Some(node) == stop_at {
                    step.reached_known = true;
                    break;
                }
                row.query_row(rusqlite::params![session, node], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .map_err(|_| unread())?
            };
            let next_nodes = step.nodes_walked + 1;
            let next_bytes = step.bytes_walked + said.len();
            if next_nodes > max_nodes || next_bytes > max_bytes {
                step.cut = true;
                break;
            }
            step.nodes_walked = next_nodes;
            step.bytes_walked = next_bytes;
            step.newest_at = step.newest_at.max(at);
            if !see(&said) {
                break;
            }
            next = parent;
        }
        Ok(step)
    })
}

/// How old a closing reply must be before it ends the turn: a Stop hook that holds the turn writes its words seconds later.
const CLOSED_AFTER_S: f64 = 30.0;

/// Whether the main agent's turn in `session` has ended, by the CLI's own store: the head of its main chain is its reply
/// with no tool call, `CLOSED_AFTER_S` old. A prompt, a tool's result, a hook's words or a helper's report on top of it
/// is a turn that goes on. The screen does not say this: Devin's redraws while its helpers run.
pub fn turn_closed(record: &Map<String, Value>, session: &str, now: f64) -> Result<bool, String> {
    let store = store_of(record).ok_or("its record names no Devin data home")?;
    let shown = store.display().to_string();
    with_cached_db(&store, |db| {
        let (said, at): (String, i64) = db.conn
            .query_row("select n.chat_message, n.created_at from sessions s join message_nodes n on n.session_id = s.id and n.node_id = s.main_chain_id where s.id = ?", [session], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
        let said: Value = serde_json::from_str(&said).map_err(|_| format!("{shown}: the head of {session} is not JSON"))?;
        let calls = said.get("tool_calls").and_then(Value::as_array).is_some_and(|c| !c.is_empty());
        Ok(said.get("role").and_then(Value::as_str) == Some("assistant") && !calls && now - at as f64 >= CLOSED_AFTER_S)
    })
}

/// The agent of a call that is not the main agent's and that no head names yet: a subagent's first.
pub const UNNAMED: &str = "unnamed-subagent";
/// How many of a session's newest nodes are searched for a call: a wait of minutes has its siblings' nodes above it.
/// The main chain's head is where the main agent's own waiting call hangs, however many nodes its subagents write
/// meanwhile, so as many nodes each side of that head are searched next.
const CALL_NODES: i64 = 512;
/// How far up a chain a call's place is looked for: the results of one batch of parallel calls stand between the two.
const CHAIN_BACK: usize = 64;
/// How many of a session's subagents, the last to move first, a call is looked for under.
const HEADS_READ: i64 = 16;

/// The subagent whose tool call `call` is, or None: the main agent's, or a session the store does not tell of. The CLI's
/// hook payload names the session and the call and never the agent (its docs' hooks/overview.mdx, 3000.15.14), so its store
/// says it. Every subagent's chain has a root of its own, so a call off the session's `main_chain_id` is some subagent's:
/// the one whose `subagent_heads` chain it hangs off, else [`UNNAMED`]. A call the store does not hold yet reads UNNAMED too:
/// a row left owed is said at the next call or by the reach pass, a row spent at the wrong agent is lost. So does a call
/// that names no id: nothing places it.
pub fn subagent_of_call(record: &Map<String, Value>, session: &str, call: &str) -> Result<Option<String>, String> {
    use rusqlite::{params, OptionalExtension};
    let store = store_of(record).ok_or("its record names no Devin data home")?;
    if session.is_empty() {
        return Ok(None);
    }
    let key = PathBuf::from(crate::pytext::abs_normpath(&store.to_string_lossy()));
    with_cached_db(&store, |db| {
        let con = &db.conn;
        let idx_arc = session_call_index(&key, db.ino, session);
        let mut idx = idx_arc.lock().unwrap_or_else(|e| e.into_inner());
        let mut read = || -> rusqlite::Result<Option<String>> {
            let main = con.query_row("select main_chain_id from sessions where id = ?", [session], |r| r.get::<_, Option<i64>>(0)).optional()?.flatten();
            let Some(main) = main else { return Ok(None) };
            let unnamed = Ok(Some(UNNAMED.to_owned()));
            if call.is_empty() {
                return unnamed;
            }
            let top = con.query_row("select max(node_id) from message_nodes where session_id = ?", [session], |r| r.get::<_, Option<i64>>(0))?.unwrap_or(0);
            if top < idx.max_seen_top {
                idx.reset();
            }
            idx.max_seen_top = top;

            let mut scan_stmt = con.prepare_cached("select node_id, parent_node_id, chat_message from message_nodes where session_id = ? and node_id > ? and node_id <= ?")?;
            let mut ensure_scanned = |idx: &mut SessionCallIndex, past: i64, to: i64| -> rusqlite::Result<()> {
                for (m_lo, m_hi) in idx.missing_ranges(past, to) {
                    let mut rows = scan_stmt.query(params![session, m_lo, m_hi])?;
                    while let Some(row) = rows.next()? {
                        let nid: i64 = row.get(0)?;
                        let pid: Option<i64> = row.get(1)?;
                        let msg: Option<String> = row.get(2)?;
                        idx.record_node(nid, pid, msg.as_deref().unwrap_or(""));
                    }
                    idx.record_scanned(m_lo, m_hi);
                }
                Ok(())
            };

            // The id between its quotes: as the call's own `id`, or a result's `tool_call_id` on the same chain.
            let quoted = format!("\"{call}\"");
            let newest = top - CALL_NODES;
            let mut under: Option<Option<i64>> = None;
            for (past, to) in [(newest, top), (main - CALL_NODES, newest.min(main + CALL_NODES))] {
                if past >= to {
                    continue;
                }
                ensure_scanned(&mut idx, past, to)?;
                if let Some(found) = idx.find_in_range(call, past, to) {
                    under = Some(found);
                    break;
                }
                if idx.has_unparsed_in_range(past, to) {
                    let mut holder = con.prepare_cached("select parent_node_id from message_nodes where session_id = ? and node_id > ? and node_id <= ? and instr(chat_message, ?) > 0 order by node_id desc limit 1")?;
                    under = holder.query_row(params![session, past, to, &quoted], |r| r.get::<_, Option<i64>>(0)).optional()?;
                    if under.is_some() {
                        break;
                    }
                }
            }
            idx.prune_if_needed(top, main);
            let Some(under) = under.flatten() else { return unnamed };
            let mut parent = con.prepare_cached("select parent_node_id from message_nodes where session_id = ? and node_id = ?")?;
            // Whether `sought` is `from` or stands above it on its chain.
            let mut above = |idx: &mut SessionCallIndex, from: i64, sought: i64| -> rusqlite::Result<bool> {
                let mut at = Some(from);
                for _ in 0..CHAIN_BACK {
                    match at {
                        Some(node) if node == sought => return Ok(true),
                        Some(node) => {
                            at = if let Some(&cached) = idx.parents.get(&node) {
                                cached
                            } else {
                                let fetched = parent.query_row(params![session, node], |r| r.get::<_, Option<i64>>(0)).optional()?.flatten();
                                idx.parents.insert(node, fetched);
                                fetched
                            };
                        }
                        None => break,
                    }
                }
                Ok(false)
            };
            // The head may stand past the call (its batch's results) or behind it (not moved yet).
            if above(&mut idx, main, under)? || above(&mut idx, under, main)? {
                return Ok(None);
            }
            let heads: Vec<(String, i64)> = con
                .prepare_cached("select agent_id, chain_node_id from subagent_heads where session_id = ? order by updated_at desc limit ?")?
                .query_map(params![session, HEADS_READ], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            for (agent, head) in heads {
                // The subagent head may also stand behind the call before it advances, just like main_chain_id.
                if above(&mut idx, head, under)? || above(&mut idx, under, head)? {
                    return Ok(Some(agent));
                }
            }
            unnamed
        };
        read().map_err(|_| format!("{} did not read (DatabaseError)", store.display()))
    })
}

/// Every session a live process of `pids`, or one below it, holds by its lock in `store`'s folder, whatever its folder of
/// work: what ends with them. Err when the folder or one lock does not read or names no pid (its holder is unknown), and
/// when no lock names one: neither is "it holds none". A CLI that made neither its store nor its lock folder has begun no
/// conversation, and only that is none held: when either one stands without the other, what it holds is unknown.
pub fn held_sessions(store: &Path, proc_root: &Path, pids: &[i32]) -> Result<BTreeSet<String>, String> {
    let locks = store.parent().ok_or("its store has no folder")?.join(LOCKS);
    let absent = |path: &Path| matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    if absent(&locks) && absent(store) {
        return Ok(BTreeSet::new());
    }
    let unread = |e: std::io::Error| format!("{} did not list ({e})", locks.display());
    let table = crate::census::RealProc { root: proc_root.to_path_buf() };
    let mut held = BTreeSet::new();
    for entry in std::fs::read_dir(&locks).map_err(unread)? {
        let entry = entry.map_err(unread)?;
        let name = entry.file_name();
        let Some(session) = name.to_str().and_then(|n| n.strip_suffix(".lock")).filter(|s| !s.is_empty()) else { continue };
        let Some(lock) = crate::wake::read::read_regular(&entry.path())? else { continue }; // released meanwhile
        let holder = std::str::from_utf8(&lock).ok().and_then(|t| t.trim().parse().ok())
            .ok_or_else(|| format!("the lock of session {session} names no process"))?;
        if pids.iter().any(|pid| *pid > 1 && crate::census::descends(&table, holder, *pid)) {
            held.insert(session.to_owned());
        }
    }
    if held.is_empty() {
        return Err("no session lock proves which conversation it holds".into());
    }
    Ok(held)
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

    /// The node shapes are that store's: a running call hangs off its chain's head, and a batch's results move the head
    /// past the call.
    #[test]
    fn a_call_is_the_subagents_only_where_the_store_hangs_it_off_that_agents_chain() {
        let root = std::env::temp_dir().join(format!("fleetd-seats-devincall-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("devin/cli")).unwrap();
        let record = json!({"cli": "devin", "harness": "vendor-cli", "agent_cmd": format!("env XDG_DATA_HOME={} devin", root.display())});
        let record = record.as_object().unwrap();
        let con = rusqlite::Connection::open(root.join(STORE)).unwrap();
        con.execute_batch(r#"create table sessions (id text, main_chain_id integer);
            create table message_nodes (session_id text, node_id integer, parent_node_id integer, chat_message text, unique (session_id, node_id));
            create table subagent_heads (session_id text, agent_id text, chain_node_id integer, updated_at integer);
            insert into sessions values ('s', 3), ('alone', 1), ('fresh', 1), ('empty', null), ('waited', 3);
            insert into message_nodes values
              ('s', 1, null, '{"role":"system"}'), ('s', 2, 1, '{"tool_calls":[{"id":"main-done"}]}'), ('s', 3, 2, '{"tool_call_id":"main-done"}'),
              ('s', 4, null, '{"role":"system"}'), ('s', 5, 4, '{"tool_calls":[{"id":"batch-a"},{"id":"batch-b"}]}'),
              ('s', 6, 5, '{"tool_call_id":"batch-a"}'), ('s', 7, 6, '{"tool_calls":[{"id":"sub-runs"}]}'),
              ('s', 8, 3, '{"tool_calls":[{"id":"main-runs"}]}'), ('s', 9, null, '{"role":"system"}'), ('s', 10, 9, '{"tool_calls":[{"id":"first-call"}]}'),
              ('s', 11, 6, '{"role":"system"}'), ('s', 12, 11, '{"tool_calls":[{"id":"sub-ahead"}]}'),
              ('alone', 1, null, '{"role":"system"}'), ('alone', 2, 1, '{"tool_calls":[{"id":"only"}]}'), ('alone', 3, 2, '{"tool_call_id":"only"}'),
              ('alone', 4, 3, '{"tool_calls":[{"id":"ahead"}]}'),
              ('waited', 1, null, '{"role":"system"}'), ('waited', 2, 1, '{"tool_calls":[{"id":"early"}]}'), ('waited', 3, 2, '{"tool_call_id":"early"}'),
              ('waited', 4, null, '{"role":"system"}'), ('waited', 5, 3, '{"tool_calls":[{"id":"long-wait"}]}'), ('waited', 6, 4, '{"tool_calls":[{"id":"sub-old"}]}'),
              ('fresh', 1, null, '{"role":"system"}'), ('fresh', 2, null, '{"role":"system"}'), ('fresh', 3, 2, '{"tool_calls":[{"id":"first-ever"}]}');
            insert into subagent_heads values ('s', 'ag1', 6, 100), ('waited', 'ag2', 2000, 100);
            with recursive more(n) as (select 7 union all select n + 1 from more where n < 2000)
              insert into message_nodes select 'waited', n, case n when 7 then 6 else n - 1 end, '{"role":"tool"}' from more;"#).unwrap();
        for (session, call, agent) in [
            // A subagent wrote 1,995 nodes while the main agent's own call waited: both of its calls are still its own.
            ("waited", "long-wait", None), ("waited", "early", None), ("waited", "sub-old", Some(UNNAMED)),
            ("s", "sub-runs", Some("ag1")), ("s", "sub-ahead", Some("ag1")), ("s", "batch-a", Some("ag1")), ("s", "batch-b", Some("ag1")),
            ("s", "main-runs", None), ("s", "main-done", None), ("alone", "only", None), ("alone", "ahead", None),
            // Off the main chain with no head written yet, or not in the store yet: some subagent's, so the rows stay owed.
            ("s", "first-call", Some(UNNAMED)), ("fresh", "first-ever", Some(UNNAMED)), ("s", "absent", Some(UNNAMED)),
            ("s", "", Some(UNNAMED)),
            // A session the store does not hold, or one with no main chain, tells nothing.
            ("empty", "", None), ("empty", "only", None), ("nowhere", "only", None),
        ] {
            assert_eq!(subagent_of_call(record, session, call), Ok(agent.map(str::to_owned)), "{session}/{call}");
        }
        con.execute_batch("drop table subagent_heads").unwrap();
        assert!(subagent_of_call(record, "s", "sub-runs").is_err(), "a store that does not read names no agent");
        let _ = std::fs::remove_dir_all(&root);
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

    #[cfg(target_os = "linux")]
    #[test]
    fn warm_subagent_of_call_reads_only_appended_nodes_on_large_session() {
        let root = std::env::temp_dir().join(format!("fleetd-seats-devincall-rchar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("devin/cli")).unwrap();
        let record = json!({"cli": "devin", "harness": "vendor-cli", "agent_cmd": format!("env XDG_DATA_HOME={} devin", root.display())});
        let record = record.as_object().unwrap();
        let store = root.join(STORE);
        let init_schema = |con: &rusqlite::Connection| {
            con.execute_batch(
                "create table sessions (id text, main_chain_id integer);
                 create table message_nodes (session_id text, node_id integer, parent_node_id integer, chat_message text, unique (session_id, node_id));
                 create table subagent_heads (session_id text, agent_id text, chain_node_id integer, updated_at integer);",
            )
            .unwrap();
        };
        let con = rusqlite::Connection::open(&store).unwrap();
        init_schema(&con);
        con.execute("insert into sessions values ('s', 10)", []).unwrap();
        let pad = "x".repeat(16 * 1024);
        let assistant_msg = |id: &str| json!({"role": "assistant", "tool_calls": [{"id": id}], "content": &pad}).to_string();
        let tool_msg = |id: &str| json!({"role": "tool", "tool_call_id": id, "content": &pad}).to_string();
        {
            let tx = con.unchecked_transaction().unwrap();
            let mut ins = tx
                .prepare("insert into message_nodes (session_id, node_id, parent_node_id, chat_message) values ('s', ?1, ?2, ?3)")
                .unwrap();
            ins.execute(rusqlite::params![1i64, Option::<i64>::None, json!({"role": "system", "pad": &pad}).to_string()]).unwrap();
            for n in 2..=10i64 {
                let msg = if n == 8 { assistant_msg("main-old") } else { tool_msg(&format!("m-{n}")) };
                ins.execute(rusqlite::params![n, Some(n - 1), msg]).unwrap();
            }
            // Subagent chain rooted at node 11..600 (> 9.5 MiB across 512+ nodes, blowing SQLite's 2 MiB page cache).
            ins.execute(rusqlite::params![11i64, Option::<i64>::None, json!({"role": "system", "pad": &pad}).to_string()]).unwrap();
            for n in 12..=600i64 {
                ins.execute(rusqlite::params![n, Some(n - 1), tool_msg(&format!("sub-{n}"))]).unwrap();
            }
            tx.execute("insert into subagent_heads values ('s', 'ag-heavy', 600, 100)", []).unwrap();
            drop(ins);
            tx.commit().unwrap();
        }
        let db_len = std::fs::metadata(&store).unwrap().len();
        assert!(db_len > 8 * 1024 * 1024, "test sessions.db must exceed 8 MiB, got {db_len}");

        // Cold call warms pool + call index.
        assert_eq!(subagent_of_call(record, "s", "sub-600"), Ok(Some("ag-heavy".to_owned())));
        assert_eq!(subagent_of_call(record, "s", "main-old"), Ok(None));

        // Append 2 new nodes (bumping PRAGMA data_version, like live Devin).
        con.execute(
            "insert into message_nodes (session_id, node_id, parent_node_id, chat_message) values ('s', 601, 600, ?1)",
            [assistant_msg("sub-new")],
        )
        .unwrap();
        con.execute(
            "insert into message_nodes (session_id, node_id, parent_node_id, chat_message) values ('s', 602, 10, ?1)",
            [assistant_msg("main-new")],
        )
        .unwrap();
        con.execute("update subagent_heads set chain_node_id = 601, updated_at = 200 where session_id = 's' and agent_id = 'ag-heavy'", [])
            .unwrap();

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert_eq!(subagent_of_call(record, "s", "sub-new"), Ok(Some("ag-heavy".to_owned())));
        assert_eq!(subagent_of_call(record, "s", "main-new"), Ok(None));
        assert_eq!(subagent_of_call(record, "s", "absent-call-id"), Ok(Some(UNNAMED.to_owned())));
        assert_eq!(subagent_of_call(record, "s", "main-old"), Ok(None));
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 512 * 1024,
            "4 warm subagent_of_call lookups read {warm_rchar} B on {db_len} B sessions.db (expected < 512 KiB)"
        );

        // Truncation (deleting latest nodes) invalidates cleanly.
        con.execute("delete from message_nodes where session_id = 's' and node_id >= 601", []).unwrap();
        assert_eq!(subagent_of_call(record, "s", "sub-new"), Ok(Some(UNNAMED.to_owned())));

        // Atomic inode replacement invalidates cleanly.
        drop(con);
        let alt = root.join("devin/cli/sessions.db.new");
        let con2 = rusqlite::Connection::open(&alt).unwrap();
        init_schema(&con2);
        con2.execute("insert into sessions values ('s', 1)", []).unwrap();
        con2.execute("insert into message_nodes values ('s', 1, null, ?1)", [json!({"role": "system"}).to_string()]).unwrap();
        con2.execute("insert into message_nodes values ('s', 2, 1, ?1)", [json!({"tool_calls": [{"id": "fresh-main"}]}).to_string()]).unwrap();
        drop(con2);
        std::fs::rename(&alt, &store).unwrap();
        assert_eq!(subagent_of_call(record, "s", "fresh-main"), Ok(None));
        assert_eq!(subagent_of_call(record, "s", "sub-600"), Ok(Some(UNNAMED.to_owned())));

        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: lost-data: scanning message_nodes on a 10 GiB sessions.db times out Devin hooks (>8s) and misses prior-session owner words; prompt_history must isolate seats by worktree and honor cutoff/is_shell
    #[test]
    fn prompt_history_user_messages_and_seat_lineage_isolation() {
        let root = std::env::temp_dir().join(format!("fleet-devinstore-ph-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = root.join("sessions.db");
        std::fs::create_dir_all(&root).unwrap();
        let con = rusqlite::Connection::open(&store).unwrap();
        con.execute_batch(
            "create table sessions (id text primary key, working_directory text);
             create table prompt_history (id integer primary key, content text, timestamp integer, session_id text, is_shell integer);",
        )
        .unwrap();
        con.execute("insert into sessions values ('sess-cur', '/wt/seat-a/')", []).unwrap();
        con.execute("insert into sessions values ('sess-old', '/wt/seat-a')", []).unwrap();
        con.execute("insert into sessions values ('sess-other', '/wt/seat-b')", []).unwrap();
        con.execute("insert into prompt_history values (1, 'too old', 1700000000, 'sess-old', 0)", []).unwrap();
        con.execute("insert into prompt_history values (2, 'keep 4 lanes busy', 1798000100, 'sess-old', 0)", []).unwrap();
        con.execute("insert into prompt_history values (3, 'ls -la', 1798000200, 'sess-old', 1)", []).unwrap();
        con.execute("insert into prompt_history values (4, 'other seat secret', 1798000300, 'sess-other', 0)", []).unwrap();
        con.execute("insert into prompt_history values (5, 'current prompt', 1798000400, 'sess-cur', 0)", []).unwrap();
        drop(con);

        let cur = session_user_messages(&store, "sess-cur").unwrap();
        assert_eq!(cur.len(), 1);
        assert_eq!(cur[0].2, "current prompt");

        let seat = seat_user_messages(&store, "sess-cur", None, 1798000000).unwrap();
        let texts: Vec<&str> = seat.iter().map(|(_, _, _, t)| t.as_str()).collect();
        assert_eq!(texts, vec!["keep 4 lanes busy", "current prompt"]);
        assert_eq!(seat[0].0, "sess-old");
        assert_eq!(seat[1].0, "sess-cur");

        let _ = std::fs::remove_dir_all(&root);
    }
}
