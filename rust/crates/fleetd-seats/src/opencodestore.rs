//! An OpenCode seat's own store, its read half that says how its newest turn ended, and what was said in it ([`talk`]). That CLI runs no turn hook (its family
//! row names no hooks), so a hook record never answers for its turn; its store does: each turn closes with an "idle" row
//! naming its outcome, and a refused one its error and the wait it asks ([`wall`]). The store is "<data home>/opencode/opencode.db", the data home the
//! launch line's "XDG_DATA_HOME" names, else the folder fleet's own launch line gives the seat.

use crate::connpool::{self, CachedStore, Pool};
use crate::health::WallReset;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// How many of a session's newest rows are searched for the end of its newest turn: a compaction or an instruction change
/// writes rows after it.
const ROWS_BACK: i64 = 16;
/// Maximum distinct OpenCode SQLite stores kept open read-only in this process.
const OPENCODE_CONN_CAP: usize = 16;
/// Maximum cached query results held per open store at one `PRAGMA data_version`.
const OPENCODE_QUERY_CAP: usize = 256;

/// How a session's newest turn ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Ended {
    /// The turn's error, as the CLI names it ("provider.free-limit: Free usage limit reached. ..."); None: it ended well.
    pub error: Option<String>,
    /// The prompt a failed turn was given, which the CLI puts back in its input box.
    pub prompt: Option<String>,
    /// When the refused turn may be tried again, to the second, by the wait its error names.
    pub retry_at: Option<f64>,
    /// When the failed turn got its prompt.
    pub began: Option<f64>,
    /// The words of the refusal, where the server that refused wrote them for whoever asked ([`SAID_FOR_PEOPLE`]).
    pub for_people: Option<String>,
}

/// The `error.type` of a model server that writes its refusals for whoever asked the agent: a hosted project's model door,
/// which says there why it may not be asked. What any other server says stays on this computer, for it may name accounts,
/// addresses or parts of a key.
const SAID_FOR_PEOPLE: &str = "for_the_asker";

struct CachedOpencodeDb {
    ino: (u64, u64),
    conn: Connection,
    data_version: Option<i64>,
    holds: BTreeMap<String, bool>,
    ended: BTreeMap<String, Option<Ended>>,
    talks: BTreeMap<String, Arc<Talk>>,
    tick: u64,
}

impl CachedOpencodeDb {
    fn query_count(&self) -> usize {
        self.holds.len() + self.ended.len() + self.talks.len()
    }

    fn trim_queries_for_insert(&mut self) {
        if self.query_count() >= OPENCODE_QUERY_CAP {
            self.clear_queries();
        }
    }

}

impl CachedStore for CachedOpencodeDb {
    fn new(ino: (u64, u64), conn: Connection) -> Self {
        Self { ino, conn, data_version: None, holds: BTreeMap::new(), ended: BTreeMap::new(), talks: BTreeMap::new(), tick: 0 }
    }

    fn conn(&mut self) -> &mut Connection {
        &mut self.conn
    }

    fn ino(&self) -> (u64, u64) {
        self.ino
    }

    fn data_version(&self) -> Option<i64> {
        self.data_version
    }

    fn set_data_version(&mut self, dv: i64) {
        self.data_version = Some(dv);
    }

    fn tick(&self) -> u64 {
        self.tick
    }

    fn set_tick(&mut self, tick: u64) {
        self.tick = tick;
    }

    fn clear_queries(&mut self) {
        self.holds.clear();
        self.ended.clear();
        self.talks.clear();
    }

    fn not_regular(store: &Path) -> String {
        format!("{} is not a regular file", store.display())
    }

    fn stat_error(store: &Path, e: &std::io::Error) -> String {
        format!("{} did not read ({e})", store.display())
    }

    fn read_error(store: &Path, e: &rusqlite::Error) -> String {
        format!("{} did not read ({e})", store.display())
    }
}

static OPENCODE_CONNS: OnceLock<Mutex<Pool<CachedOpencodeDb>>> = OnceLock::new();

fn opencode_conns() -> &'static Mutex<Pool<CachedOpencodeDb>> {
    OPENCODE_CONNS.get_or_init(Default::default)
}

fn open(store: &Path) -> Result<Connection, String> {
    let shown = store.display();
    let con = Connection::open_with_flags(store, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| format!("{shown} did not read ({e})"))?;
    con.busy_timeout(connpool::STORE_BUSY).map_err(|e| format!("{shown} did not read ({e})"))?;
    Ok(con)
}

/// Run a read-only query against this store's pooled, `(dev, ino)` + `PRAGMA data_version`-validated handle.
fn with_cached_db<T>(store: &Path, f: impl FnOnce(&mut CachedOpencodeDb) -> Result<T, String>) -> Result<T, String> {
    connpool::with_cached_db(opencode_conns(), OPENCODE_CONN_CAP, store, open, f)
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

/// How many of a session's newest messages [`talk`] reads: a turn writes one at each step of its work.
const TALK_BACK: i64 = 200;

/// One message with words in it: the agent's own, or what was typed to it.
#[derive(Debug, PartialEq)]
pub struct Spoke {
    pub agent: bool,
    pub text: String,
    pub at: f64,
    /// The turn ended with it. One that went on to a tool, or is still being written, did not.
    pub ended: bool,
}

/// What was said in a session, oldest first.
#[derive(Debug, Default)]
pub struct Talk {
    pub spoke: Vec<Spoke>,
    /// Older messages were not read.
    pub earlier: bool,
    /// Another number once somebody has spoken since.
    pub mark: u64,
}

/// The words of "session"'s newest messages: whole texts alone, never what the model thought nor what a tool ran or answered. The
/// talk of a helper is a session of its own. Err when the store does not read.
pub fn talk(store: &Path, session: &str) -> Result<Arc<Talk>, String> {
    let shown = store.display().to_string();
    let unread = |e: rusqlite::Error| format!("{shown} did not read ({e})");
    with_cached_db(store, |db| {
        if let Some(held) = db.talks.get(session) {
            return Ok(Arc::clone(held));
        }
        let mut talk = Talk::default();
        {
            let mut newest = db
                .conn
                .prepare_cached("with newest as (select id, seq, type, data, time_created, time_updated from session_message
                        where session_id = ?1 and type in ('user', 'assistant') order by seq desc limit ?2)
                    select n.id, n.type, coalesce(json_extract(n.data, '$.time.completed'), n.time_created), json_extract(n.data, '$.finish'),
                        case n.type when 'user' then json_extract(n.data, '$.text') else json_extract(p.data, '$.text') end, max(n.time_updated, coalesce(p.time_updated, 0))
                    from newest n left join session_part p on n.type = 'assistant' and p.session_id = ?1 and p.message_id = n.id and p.type = 'text'
                    order by n.seq, p.ordinal")
                .map_err(unread)?;
            let mut rows = newest.query(rusqlite::params![session, TALK_BACK]).map_err(unread)?;
            let (mut last, mut messages, mut spoken) = (String::new(), 0, String::new());
            while let Some(row) = rows.next().map_err(unread)? {
                let id: String = row.get(0).map_err(unread)?;
                if id != last { messages += 1; last = id; }
                let text: Option<String> = row.get(4).map_err(unread)?;
                let Some(text) = text.filter(|t| !t.trim().is_empty()) else { continue };
                talk.mark = talk.mark.max(row.get::<_, i64>(5).map_err(unread)? as u64);
                // The texts of one message are one answer.
                if spoken == last {
                    if let Some(before) = talk.spoke.last_mut() { before.text = format!("{}\n\n{text}", before.text); }
                    continue;
                }
                spoken.clone_from(&last);
                let agent = row.get::<_, String>(1).map_err(unread)? == "assistant";
                let finish: Option<String> = row.get(3).map_err(unread)?;
                talk.spoke.push(Spoke { agent, text, at: row.get::<_, f64>(2).map_err(unread)? / 1000.0, ended: finish.is_some_and(|f| f != "tool-calls") });
            }
            talk.earlier = messages == TALK_BACK;
        }
        let talk = Arc::new(talk);
        db.trim_queries_for_insert();
        db.talks.insert(session.to_owned(), Arc::clone(&talk));
        Ok(talk)
    })
}

/// A message the model streams is written when it began and when it ends, nothing between: it reads as work for this long,
/// so that one that stops in the middle is still found.
const STREAM_MAX_S: f64 = 15.0 * 60.0;

/// What "session"'s newest rows show of its work ([`crate::working::signs`]). A message's own row carries no words: what
/// the model said and each tool it ran are parts of it. A turn whose model does not answer writes the row at each try,
/// with the error and no part: that is no work.
pub fn progress(store: &Path, session: &str, now: f64) -> Result<crate::working::Signs, String> {
    use crate::working::{Signs, Why};
    let shown = store.display().to_string();
    let unread = |e: rusqlite::Error| format!("{shown} did not read ({e})");
    let read = |data: &str| serde_json::from_str::<Value>(data).map_err(|e| format!("{shown} holds a row that does not read ({e})"));
    with_cached_db(store, |db| {
        let mut newest = db
            .conn
            .prepare_cached("select id, type, data, time_updated from session_message where session_id = ? and type in ('assistant', 'idle') order by seq desc limit ?")
            .map_err(unread)?;
        let rows = newest
            .query_map(rusqlite::params![session, ROWS_BACK], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)? as f64 / 1000.0))
            })
            .map_err(unread)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(unread)?;
        let mut parts = db.conn.prepare_cached("select data, time_updated from session_part where message_id = ?").map_err(unread)?;
        let mut signs = Signs::default();
        for (n, (id, kind, data, at)) in rows.iter().enumerate() {
            if n == 0 {
                let row = read(data)?;
                let error = [&row["retry"]["error"], &row["error"]].into_iter().find_map(|e| e["type"].as_str());
                signs.why = error.filter(|e| e.starts_with("provider.")).map(|e| if e == "provider.transport" { Why::ModelUnreachable } else { Why::ModelFails });
                signs.why_at = signs.why.map(|_| *at);
                let (began, ended) = (row["time"]["firstToken"].as_f64(), &row["time"]["completed"]);
                signs.busy = error.is_none() && ended.is_null() && began.is_some_and(|ms| now - ms / 1000.0 < STREAM_MAX_S);
            }
            if kind != "assistant" {
                continue;
            }
            let of_it = parts
                .query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as f64 / 1000.0)))
                .map_err(unread)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(unread)?;
            for (data, at) in &of_it {
                signs.worked = [signs.worked, Some(*at)].into_iter().flatten().reduce(f64::max);
                // A tool that runs writes nothing until it is done; a turn that has ended runs none.
                let part = read(data)?;
                signs.busy |= n == 0 && part["type"] == "tool" && matches!(part["state"]["status"].as_str(), Some("pending" | "streaming" | "running"));
            }
            if !of_it.is_empty() {
                break;
            }
        }
        Ok(signs)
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
            Some((_, _, false)) => Some(Ended { error: None, prompt: None, retry_at: None, began: None, for_people: None }),
            Some((end, at, true)) => {
                let word = |key: &str| end["error"][key].as_str().unwrap_or("unnamed");
                let asked = rows.find(|(kind, ..)| kind == "user");
                let prompt = asked.and_then(|(_, data, _)| serde_json::from_str::<Value>(data).ok()?["text"].as_str().map(str::to_owned));
                let began = asked.map(|(.., at)| *at);
                let for_people = end["error"]["response"]["body"].as_str().and_then(|body| {
                    let said = serde_json::from_str::<Value>(body).ok()?;
                    (said["error"]["type"] == SAID_FOR_PEOPLE).then(|| said["error"]["message"].as_str().map(str::to_owned))?
                });
                let retry_at = end["error"]["retryAfterMs"].as_f64().filter(|ms| *ms > 0.0).map(|ms| at + ms / 1000.0);
                Some(Ended { retry_at, error: Some(format!("{}: {}", word("type"), word("message"))), prompt, began, for_people })
            }
        };
        db.trim_queries_for_insert();
        db.ended.insert(session.to_owned(), result.clone());
        Ok(result)
    })
}

#[cfg(test)]
mod tests {
    use crate::working::Why;

    #[test]
    fn a_retry_is_no_work_and_a_running_tool_is() {
        let path = std::env::temp_dir().join(format!("opencode-progress-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = rusqlite::Connection::open(&path).unwrap();
        // As OpenCode 2.4.4 keeps them: the message without its words, and each thing it did as a part.
        db.execute_batch("create table session_message (id text primary key, session_id text, type text, seq integer, time_created integer, time_updated integer, data text);
            create table session_part (message_id text, session_id text, ordinal integer, type text, call_id text, time_created integer, time_updated integer, data text)").unwrap();
        let row = |seq: i64, data: &str| db.execute("insert into session_message values (?1, 's', 'assistant', ?1, 0, ?1 * 1000, ?2)", rusqlite::params![seq, data]).unwrap();
        row(1, r#"{"content":[],"retry":{"attempt":5,"error":{"type":"provider.transport","message":"ECONNREFUSED"}}}"#);
        let gone = super::progress(&path, "s", 10.0).unwrap();
        assert_eq!((gone.worked, gone.busy, gone.why, gone.why_at), (None, false, Some(Why::ModelUnreachable), Some(1.0)));
        row(2, r#"{"content":[]}"#);
        db.execute(r#"insert into session_part values ('2', 's', 0, 'tool', 'c1', 0, 3000, '{"type":"tool","state":{"status":"running"}}')"#, []).unwrap();
        let building = super::progress(&path, "s", 10.0).unwrap();
        assert_eq!((building.worked, building.busy, building.why), (Some(3.0), true, None));
        // As 2.5.1 keeps a long answer while it streams: a first token, no end, nothing written since.
        row(3, r#"{"content":[],"time":{"created":4000,"firstToken":5000}}"#);
        assert!(super::progress(&path, "s", 600.0).unwrap().busy);
        assert!(!super::progress(&path, "s", 1000.0).unwrap().busy, "one that stopped in the middle");
        row(4, r#"{"content":[],"time":{"created":4000,"firstToken":5000,"completed":6000}}"#);
        assert!(!super::progress(&path, "s", 10.0).unwrap().busy);
        std::fs::remove_file(&path).unwrap();
    }
}
