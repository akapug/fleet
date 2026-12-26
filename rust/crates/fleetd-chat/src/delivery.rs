//! What a seat's read does beyond printing: the shown rows cross its delivery cursor, its [n] become ack-able, and a rotation is survived.
//!
//! A READ'S RECEIPT. Only the client can tell what reached its reader, so its read answers a `receipt` per room: the rows it
//! printed whole, by index and id. The client hands it back with what it knows of its stdout (`cut`). Commit is idempotent: a
//! second call finds the cursor already past those rows. Old processes write the same cursors, so the commit goes through
//! [`crate::cursor::commit`], under the same locks and journal they use.
//!
//! THE ONE TEST of "still owed delivery" is [`reaching`]; the crossing, the hook's event, the stop's pending view and a meld
//! read's shown-again pass all ask it, so none can call a row owed that another calls delivered.

use crate::cursor::{self, Anchor};
use crate::deliverable::{self, Scope};
use crate::error::Result;
use crate::names::names_match;
use crate::render::{py_str, truthy, Row};
use crate::settings::Settings;
use crate::store::{canonical_json_bytes, seat_key, ChatStore};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{Read, Seek};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

/// The delegate mark's sentence (`MARKED`).
pub const MARKED: &str = "a delegate of this session (a subagent or a Workflow agent) ran a chat read, ack or search within the last %d minutes, and nothing proves this call is its seat's own run and not the delegate's";

/// The environment name that proves a chat call is its seat's own run: the harness session the tool hook saw make it. A
/// delegate's shell carries the same session, name and parent process as its seat's, so the hook payload's `agent_id` is
/// the one fact that tells them apart, and the hook hands it on by setting this name on the seat's own command alone
/// (fleetd-hooks `chatdelivery::own_call`). The front reads it from the calling process (`Duty::caller_env`), never from a
/// request field. A call without it is as unproven as before: inside the mark it delivers nothing.
pub const OWN_CALL: &str = "FLEET_CHAT_OWN_CALL";

pub const HELPER_CALL: &str = "FLEET_CHAT_HELPER";

/// The launch environment variable carried by headless helpers (`fleetd-seats` `start::env::HELPER_AGENT_ENV`);
/// a seat's own start always unsets it, and PreToolUse blocks the seat from setting either helper env var on chat calls.
pub const HELPER_AGENT_ENV: &str = "FLEET_HELPER_AGENT";

pub fn valid_helper_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

/// What the hook puts in front of a whole command, whatever its pipes and joins: the name reaches every program of this one
/// shell call and no other, and the command keeps its own quoting and exit code.
pub fn own_call_prefix(session: &str) -> String {
    std::format!("export {OWN_CALL}={session}; ")
}

/// What the hook puts in front of a helper's chat post/DM command so duty 9 sees its `agent_id` via `Duty::caller_env`.
pub fn helper_call_prefix(agent_id: &str) -> String {
    std::format!("export {HELPER_CALL}={agent_id}; ")
}

/// `command` as the seat or helper wrote it, without [`own_call_prefix`] or [`helper_call_prefix`]:
/// Claude Code hands PostToolUse the changed line.
pub fn without_own_call(command: &str) -> &str {
    let strip = |var: &str, valid: fn(&str) -> bool| {
        command
            .strip_prefix("export ")
            .and_then(|c| c.strip_prefix(var))
            .and_then(|c| c.strip_prefix('='))
            .and_then(|c| c.split_once("; "))
            .filter(|(val, _)| valid(val))
            .map(|(_, rest)| rest)
    };
    strip(OWN_CALL, |s| s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')))
        .or_else(|| strip(HELPER_CALL, valid_helper_id))
        .unwrap_or(command)
}

/// `DELIVERS[(cut, marked)]`: how the rows reach the seat when the discharge delivers nothing.
pub fn delivers(cut: bool, marked: bool) -> &'static str {
    match (cut, marked) {
        (false, false) => "a read",
        (true, false) => "a read whose output is not piped",
        (false, true) => "a read once the mark lapses",
        (true, true) => "a read whose output is not piped, once the mark lapses,",
    }
}

/// `read._ROW_ID`: a row id a read prints and a continuation may name (8-64 lowercase hex with an optional short prefix).
pub fn row_id_ok(id: &str) -> bool {
    let (head, body) = match id.split_once('-') {
        Some((h, b)) if h.len() <= 16 => (h, b),
        Some(_) => return false,
        None => ("", id),
    };
    !body.is_empty()
        && (8..=64).contains(&body.len())
        && body.chars().all(|c| c.is_ascii_hexdigit())
        && head.chars().all(|c| c.is_ascii_hexdigit())
}

/// `transport.row_key`: one row's port key, its id or `@<sha256(canonical json)[..12]>` when it has none.
pub fn row_key(row: &Row) -> String {
    if let Some(id) = row
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return id.to_string();
    }
    let digest = canonical_json_bytes(&Value::Object(row.clone()))
        .map(|b| fleetd_infra::crypto::sha256_hex(&b))
        .unwrap_or_default();
    std::format!("@{}", &digest[..12.min(digest.len())])
}

// ---------------------------------------------------------------------------
// the delegate mark
// ---------------------------------------------------------------------------

fn delegate_path(store: &ChatStore, session: &str) -> PathBuf {
    let digest = fleetd_infra::crypto::blake2b_hex(session.as_bytes(), 8);
    store.chat_dir.join(std::format!("pulldelegate.{digest}"))
}

/// `mark_delegate`: a delegate of `session` (a subagent or a Workflow agent, which inherits its seat's session and name) is running a chat read, ack, search or wait now, so a read in `session` inside `chat.delegate_mark_s` that does not prove it is the seat's own run ([`OWN_CALL`]) delivers nothing ([`delegate_marked`]).
pub fn mark_delegate(store: &ChatStore, session: &str) -> std::io::Result<()> {
    if session.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(&store.chat_dir)?;
    let mut opts = fs::OpenOptions::new();
    opts.create(true).write(true).truncate(false);
    let fh = fleetd_infra::fs::open_no_follow(&delegate_path(store, session), &mut opts, true)?;
    fh.set_modified(std::time::SystemTime::now())
}

/// Whether a delegate of `session` was ever marked, at any age: only then does the seat's own call need its proof.
pub fn ever_delegated(store: &ChatStore, session: &str) -> bool {
    !session.is_empty() && fs::symlink_metadata(delegate_path(store, session)).is_ok()
}

/// May this call be a delegate's: did a delegate of `session` run a call within the mark, and is this call not proved the
/// seat's own run ([`OWN_CALL`])? A mark that cannot be read answers yes: the discharge then does nothing (never a false
/// delivery).
pub fn delegate_marked(settings: &Settings, store: &ChatStore, session: Option<&str>) -> bool {
    let Some(session) = session.filter(|s| !s.is_empty()) else {
        return false;
    };
    if store.own_call() == Some(session) {
        return false;
    }
    let path = delegate_path(store, session);
    let st = match fs::symlink_metadata(path) {
        Ok(st) if st.file_type().is_file() => st,
        Ok(_) => return true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    let window = settings.int("chat.delegate_mark_s") as f64;
    let mtime = st
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    now_secs() - mtime < window
}

use fleetd_infra::time::now_epoch as now_secs;

// ---------------------------------------------------------------------------
// the [n] a read printed (seats_lastread)
// ---------------------------------------------------------------------------

/// `lastread` state family.
pub const LASTREAD_FAMILY: &str = "lastread";
/// `seen` state family.
pub const SEEN_FAMILY: &str = "seen";
/// `delivery` state family: append-only per-delivery trace log (`<chat_dir>/state/delivery/deliveries.jsonl`).
pub const DELIVERY_LOG_FAMILY: &str = "delivery";
/// Delivery trace JSONL filename inside [`DELIVERY_LOG_FAMILY`].
pub const DELIVERY_LOG_FILE: &str = "deliveries.jsonl";
pub const MAX_DELIVERY_RECORD_BYTES: usize = 1024;

/// Path to the append-only delivery trace log: `<chat_dir>/state/delivery/deliveries.jsonl`.
pub fn delivery_log_path(store: &ChatStore) -> PathBuf {
    store.state_path(DELIVERY_LOG_FAMILY, DELIVERY_LOG_FILE)
}

fn now_ts_ms() -> String {
    fleetd_infra::time::UtcTimestamp::now()
        .map(|t| {
            let (secs, nanos) = t.unix_parts();
            let base = fleetd_infra::time::UtcTimestamp::from_unix_parts(secs, 0)
                .map(fleetd_infra::time::UtcTimestamp::format_utc_seconds)
                .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string());
            format!("{}.{:03}Z", base.trim_end_matches('Z'), nanos / 1_000_000)
        })
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string())
}

fn clip_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn format_delivery_line(
    row_id: &str,
    session_id: Option<&str>,
    seat: &str,
    room: &str,
    ts: &str,
    path: &str,
) -> Vec<u8> {
    let mut line = serde_json::to_vec(&json!({
        "row_id": clip_utf8(row_id, 128),
        "session_id": clip_utf8(session_id.unwrap_or(""), 128),
        "seat": clip_utf8(seat, 128),
        "room": clip_utf8(room, 128),
        "ts": ts,
        "path": clip_utf8(path, 32),
    }))
    .unwrap_or_default();
    line.push(b'\n');
    if line.len() > MAX_DELIVERY_RECORD_BYTES {
        line = serde_json::to_vec(&json!({
            "row_id": clip_utf8(row_id, 64),
            "session_id": clip_utf8(session_id.unwrap_or(""), 64),
            "seat": clip_utf8(seat, 64),
            "room": clip_utf8(room, 64),
            "ts": ts,
            "path": clip_utf8(path, 24),
        }))
        .unwrap_or_default();
        line.push(b'\n');
    }
    line
}

/// Append one compact JSONL record (<= 1 KB, single atomic `O_APPEND` write) per delivered chat row.
/// Fail-open: never blocks or breaks chat delivery if the log cannot be opened or written.
pub fn record_deliveries(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: Option<&str>,
    row_ids: &[String],
    path: &str,
) {
    if row_ids.is_empty() || seat.is_empty() {
        return;
    }
    let pairs: Vec<(String, String)> = row_ids
        .iter()
        .filter(|id| !id.is_empty())
        .map(|id| (room.to_string(), id.clone()))
        .collect();
    record_room_deliveries(store, seat, session, &pairs, path);
}

/// Append one compact JSONL record (<= 1 KB, single atomic `O_APPEND` write) per `(room, row_id)` delivered to `seat`.
/// Fail-open: never blocks or breaks chat delivery if the log cannot be opened or written.
pub fn record_room_deliveries(
    store: &ChatStore,
    seat: &str,
    session: Option<&str>,
    entries: &[(String, String)],
    path: &str,
) {
    if entries.is_empty() || seat.is_empty() {
        return;
    }
    let log_path = delivery_log_path(store);
    if let Some(dir) = log_path.parent() {
        if fs::create_dir_all(dir).is_err() {
            return;
        }
    }
    let mut opts = fs::OpenOptions::new();
    opts.create(true).append(true);
    let Ok(mut fh) = fleetd_infra::fs::open_no_follow(&log_path, &mut opts, true) else {
        return;
    };
    if !fh.metadata().is_ok_and(|m| m.file_type().is_file()) {
        return;
    }
    let ts = now_ts_ms();
    let sess = session.filter(|s| !s.is_empty());
    for (room, rid) in entries {
        if rid.is_empty() {
            continue;
        }
        let line = format_delivery_line(rid, sess, seat, room, &ts, path);
        if !line.is_empty() && line.len() <= MAX_DELIVERY_RECORD_BYTES {
            let _ = std::io::Write::write_all(&mut fh, &line);
        }
    }
}

fn lastread_path(store: &ChatStore, reader: &str) -> PathBuf {
    store.state_path(LASTREAD_FAMILY, &std::format!("{}.json", seat_key(reader)))
}

/// One row a read printed: its room index, its id, the line it printed (a folded ack run prints only its first row), and
/// whether that line showed the row only in part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Printed {
    pub index: usize,
    pub id: Option<String>,
    pub text: Option<String>,
    pub partial: bool,
}

/// `remember`: record the [n] -> row id pairs one read printed, for the seat it ran as.
pub fn remember(
    store: &ChatStore,
    settings: &Settings,
    room: &str,
    ords: &BTreeMap<usize, String>,
    printed: &[Printed],
    reader: &str,
    session: Option<&str>,
) {
    let delegate = delegate_marked(settings, store, session);
    let mut numbers: BTreeMap<String, String> = BTreeMap::new();
    let mut cut: BTreeMap<String, String> = BTreeMap::new();
    if !delegate {
        for p in printed {
            let Some(ord) = ords.get(&p.index) else {
                continue;
            };
            let Some(id) = p.id.as_deref().filter(|i| row_id_ok(i)) else {
                continue;
            };
            if p.partial {
                cut.insert(ord.clone(), id.to_string());
            } else {
                numbers.insert(ord.clone(), id.to_string());
            }
        }
    }
    let doc = json!({
        "room": room,
        "ts": now_secs(),
        "session": cursor::sid8(session),
        "delegate": delegate,
        "rows": numbers,
        "cut": cut,
    });
    let _ = crate::store::atomic_write(&lastread_path(store, reader), doc.to_string().as_bytes());
}

// Only undischarged, whole, directly addressed rows. Keep these beside the reader's
// last numbered read: a later read replaces that numbering, not an earlier showing.
type WholeRows = Vec<(String, String, bool)>; // id, folded sender, private

fn whole_path(store: &ChatStore, seat: &str) -> PathBuf {
    store.state_path(LASTREAD_FAMILY, &format!("{}.whole.json", seat_key(seat)))
}

fn whole_rows(store: &ChatStore, seat: &str) -> std::result::Result<WholeRows, String> {
    match fleetd_infra::fs::read_regular(&whole_path(store, seat)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
    }
}

/// The ids of the rows `seat` was shown whole and no answer of its has yet settled; None when the record does not read.
pub(crate) fn whole_ids(store: &ChatStore, seat: &str) -> Option<BTreeSet<String>> {
    Some(whole_rows(store, seat).ok()?.into_iter().map(|r| r.0).collect())
}

fn update_whole(store: &ChatStore, seat: &str, edit: impl FnOnce(&mut WholeRows)) -> std::result::Result<(), String> {
    let _held = store.named_lock(&format!("whole-{}.lock", seat_key(seat))).map_err(|e| e.to_string())?;
    let mut rows = whole_rows(store, seat)?;
    edit(&mut rows);
    // Reuse the existing retained-row-ID budget. Eviction leaves an ask owed, never answered.
    let bound = store.settings().usize("chat.row_home_keep_bytes");
    let mut kept = rows.as_slice();
    loop {
        let bytes = serde_json::to_vec(kept).map_err(|e| e.to_string())?;
        if bytes.len() <= bound || kept.is_empty() {
            return crate::store::atomic_write(&whole_path(store, seat), &bytes).map_err(|e| e.to_string());
        }
        kept = &kept[kept.len().div_ceil(2)..];
    }
}

pub fn record_whole(store: &ChatStore, room: &str, seat: &str, ids: &[String]) -> std::result::Result<(), String> {
    let mut add = Vec::new();
    let keys: BTreeMap<String, String> = crate::names::canonical(seat)
        .into_iter()
        .map(|c| (c, seat.to_string()))
        .collect();
    let names = [seat.to_string()];
    crate::span_index::visit_receipt(&store.room_path(room), ids, |id, row| {
        let Some(sender) = row.get("from").and_then(Value::as_str) else { return };
        if crate::names::recipient_matches(sender, seat) { return; }
        let private = room.starts_with(crate::store::DM_PREFIX) || truthy(row.get("dm"));
        if crate::pending::recipients(row, &keys, false).iter().any(|(to, _)| crate::names::recipient_matches(to, seat))
            || crate::pending::is_ask(row, &names) || crate::inbox::is_invite(row, &names) {
            add.push((id.to_owned(), crate::pending::fold(sender), private));
        }
    }).map_err(|e| e.to_string())?;
    if add.is_empty() { return Ok(()); }
    update_whole(store, seat, |rows| {
        let mut seen: BTreeSet<String> = rows.iter().map(|r| r.0.clone()).collect();
        rows.extend(add.into_iter().filter(|r| seen.insert(r.0.clone())));
    })
}

/// Snapshot before append.
pub(crate) fn shown_answers(store: &ChatStore, room: &str, row: &Map<String, Value>) -> Option<Value> {
    let (explicit, names) = crate::pending::answer_of(row);
    // Mark even the empty set: legacy acks/verdicts also answered names. A new
    // explicit answer must not collect any other IDs, even ones already shown.
    if !explicit.is_empty() { return (!names.is_empty()).then(|| json!([])); }
    let tasks = match row.get("text").and_then(Value::as_str) {
        Some(text) if !room.starts_with(crate::store::DM_PREFIX) => fleetd_infra::taskid::extract_task_ids(text, false),
        _ => Vec::new(),
    };
    if names.is_empty() && tasks.is_empty() { return None; }
    let seat = row.get("from")?.as_str()?;
    let dm = row.get("dm").and_then(Value::as_str).map(crate::pending::fold);
    let mut ids = Vec::new();
    let mut rest = Vec::new();
    for (id, from, private) in whole_rows(store, seat).unwrap_or_default() {
        if names.contains(&from) && (!private || dm.as_ref() == Some(&from)) {
            ids.push(id);
        } else if !private && !tasks.is_empty() {
            rest.push(id);
        }
    }
    // Only the shown rows are read, by id, from this room: never the room. A read that fails leaves the ask owed.
    let settings = store.settings();
    let me = [seat.to_string()];
    let _ = crate::span_index::visit_receipt(&store.room_path(room), &rest, |id, ask| {
        let text = ask.get("text").and_then(Value::as_str).unwrap_or_default();
        if crate::pending::is_ask(ask, &me) && !crate::needs_act::owner_message(ask, &settings)
            && fleetd_infra::taskid::extract_task_ids(text, false).iter().any(|t| tasks.contains(t))
        {
            ids.push(id.to_owned());
        }
    });
    (!names.is_empty() || !ids.is_empty()).then(|| json!(ids))
}

/// Does `row` answer an [ACT] or [ASK] that `seat` posted in `room`: one it replies to, acks or was shown?
pub(crate) fn answers_ask_of(store: &ChatStore, room: &str, row: &Map<String, Value>, seat: &str) -> bool {
    let ids: Vec<String> = crate::pending::answer_of(row).0.into_iter().collect();
    let mut found = false;
    let _ = crate::span_index::visit_receipt(&store.room_path(room), &ids, |_, ask| {
        let text = ask.get("text").and_then(Value::as_str).unwrap_or_default();
        found |= ask.get("from").and_then(Value::as_str).is_some_and(|from| crate::names::recipient_matches(from, seat))
            && ["ACT", "ASK"].iter().any(|tag| crate::address::has_tag(text, tag));
    });
    found
}

/// Discard only after successful append. A failed cleanup can repeat an exact ID,
/// never settle a different ask or change a previously posted answer.
pub(crate) fn retire_whole(store: &ChatStore, seat: &str, shown: Option<&Value>) {
    let Some(ids) = shown.and_then(Value::as_array).filter(|a| !a.is_empty()) else { return };
    let ids: BTreeSet<_> = ids.iter().filter_map(Value::as_str).collect();
    let _ = update_whole(store, seat, |rows| rows.retain(|r| !ids.contains(r.0.as_str())));
}

/// `saw_whole`: `read --id` printed `rid` whole, so an [n] its last read recorded as cut now names it.
pub fn saw_whole(
    store: &ChatStore,
    settings: &Settings,
    rid: &str,
    reader: &str,
    session: Option<&str>,
) {
    if delegate_marked(settings, store, session) {
        return;
    }
    let path = lastread_path(store, reader);
    let Ok(bytes) = fleetd_infra::fs::read_regular(&path) else {
        return;
    };
    let Ok(Value::Object(mut last)) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    let Some(Value::Object(cut)) = last.get("cut").cloned() else {
        return;
    };
    if !cut.values().any(|v| v.as_str() == Some(rid)) {
        return;
    }
    let mut rows = last
        .get("rows")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let mut kept = Map::new();
    for (n, x) in &cut {
        if x.as_str() == Some(rid) {
            rows.insert(n.clone(), x.clone());
        } else {
            kept.insert(n.clone(), x.clone());
        }
    }
    last.insert("rows".into(), Value::Object(rows));
    last.insert("cut".into(), Value::Object(kept));
    let _ = crate::store::atomic_write(&path, Value::Object(last).to_string().as_bytes());
}

// ---------------------------------------------------------------------------
// one bounded window past a cursor (chat_transport_jsonl.window_at)
// ---------------------------------------------------------------------------

/// One window over a room's log: the file it read, the rows it completed, the offset it starts its next pass after, and the
/// anchor it parks through when the file was replaced under the cursor.
#[derive(Debug, Clone, Default)]
pub struct Window {
    pub dev: Option<u64>,
    pub ino: Option<u64>,
    pub base: u64,
    /// `(row or None, start, end)` for each complete line the window read.
    pub entries: Vec<(Option<Row>, u64, u64)>,
    /// The row id the cursor stands after when it is known.
    pub ground: Option<String>,
    /// The row key a park is looking for, carried across windows.
    pub skip: Option<String>,
    /// The file's ctime when the window read it, `None` when a write raced the read.
    pub ct: Option<i64>,
    /// The row key the window starts after; `anchor_unknown` when the cursor's anchor was not trusted.
    pub anchor: Option<String>,
    pub anchor_unknown: bool,
    pub truncated: bool,
    pub replaced: bool,
    /// Room file byte size observed on the same `fh.metadata()` that opened the window.
    pub file_size: Option<u64>,
    pub reset: bool,
}

fn line_row(chunk: &[u8]) -> Option<Row> {
    let text = String::from_utf8_lossy(chunk);
    match serde_json::from_str::<Value>(&text).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

fn int_field(cur: &Value, key: &str) -> Option<u64> {
    cur.get(key).and_then(Value::as_u64)
}

/// `window(room, cur, cap)`: complete rows past the cursor, from ONE fstat'd fd, at most `cap` bytes. `None` when there is
/// nothing to read. The offset is trusted only on the file it names: a rotated or replaced file restarts at zero and parks
/// every row through the row the cursor names. A complete pass reaching EOF without the row resets once to zero: duplicate
/// replay is accepted, loss is forbidden.
const TAIL_CACHE_MAX_ENTRIES: usize = 1024;
const TAIL_CACHE_MAX_BYTES: usize = 48 << 20;
const TAIL_CACHE_MAX_ENTRY_BYTES: usize = 1 << 20;
const TAIL_CACHE_WINDOWS_PER_ROOM: usize = 4;
const TAIL_PROBE_BYTES: usize = 64;

#[derive(Clone)]
struct RoomTail {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    /// Settled stamp verified when `bytes` was last checked against disk (enables zero-open fast hits).
    settled_stamp: Option<crate::statkey::Stamp>,
    /// Starting byte offset of `bytes` in the room file.
    base: u64,
    /// Cached raw bytes covering `[base .. base + bytes.len())`.
    bytes: Arc<Vec<u8>>,
    /// First up to `TAIL_PROBE_BYTES` bytes at offset 0 of the room file (detects same-inode head rewrites).
    file_head: Arc<[u8]>,
    /// Monotonic LRU touch sequence across all cached windows.
    seq: u64,
}

impl RoomTail {
    fn end(&self) -> u64 {
        self.base + self.bytes.len() as u64
    }

    fn heap_bytes(&self) -> usize {
        self.bytes.capacity() + self.file_head.len() + std::mem::size_of::<RoomTail>()
    }
}

#[derive(Default)]
struct RoomTailCache {
    rooms: HashMap<PathBuf, Vec<RoomTail>>,
    total_entries: usize,
    total_bytes: usize,
    seq: u64,
}

impl RoomTailCache {
    fn next_seq(&mut self) -> u64 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    fn len(&self) -> usize {
        self.total_entries
    }

    fn slice_if_settled(
        &mut self,
        path: &std::path::Path,
        file_stamp: crate::statkey::Stamp,
        off: u64,
        want_end: u64,
    ) -> Option<Vec<u8>> {
        let hit_idx = {
            let windows = self.rooms.get(path)?;
            windows.iter().position(|entry| {
                entry.settled_stamp == Some(file_stamp) && entry.base <= off && want_end <= entry.end()
            })?
        };
        let seq = self.next_seq();
        let entry = &mut self.rooms.get_mut(path)?[hit_idx];
        entry.seq = seq;
        Some(entry.bytes[(off - entry.base) as usize..(want_end - entry.base) as usize].to_vec())
    }

    /// Return the best cached window overlapping or touching `[off..want_end)` for `path`.
    /// When a strictly adjacent historical chunk (`off == w.end()`, `want_end < fsize`) would exceed
    /// `TAIL_CACHE_MAX_ENTRY_BYTES` if merged, skips `w` so the new chunk lands in a sibling window
    /// instead of sliding `w` forward and evicting earlier chunks.
    fn snapshot_for(
        &mut self,
        path: &std::path::Path,
        off: u64,
        want_end: u64,
        fsize: u64,
    ) -> Option<RoomTail> {
        let best_idx = {
            let windows = self.rooms.get(path)?;
            windows
                .iter()
                .enumerate()
                .filter(|(_, w)| {
                    if off > w.end() || want_end < w.base {
                        return false;
                    }
                    if off == w.end()
                        && want_end < fsize
                        && w.bytes.len().saturating_add((want_end - off) as usize) > TAIL_CACHE_MAX_ENTRY_BYTES
                    {
                        return false;
                    }
                    true
                })
                .max_by_key(|(_, w)| {
                    let overlap = want_end.min(w.end()).saturating_sub(off.max(w.base));
                    (overlap, w.end())
                })
                .map(|(i, _)| i)?
        };
        let seq = self.next_seq();
        let entry = &mut self.rooms.get_mut(path)?[best_idx];
        entry.seq = seq;
        Some(entry.clone())
    }

    fn evict_one_global(&mut self) -> bool {
        let victim = self
            .rooms
            .iter()
            .flat_map(|(path, windows)| {
                windows.iter().enumerate().map(move |(idx, w)| (w.seq, path, idx))
            })
            .min_by_key(|(seq, _, _)| *seq)
            .map(|(_, path, idx)| (path.clone(), idx));
        let Some((path, idx)) = victim else { return false };
        let empty = if let Some(windows) = self.rooms.get_mut(&path) {
            let gone = windows.swap_remove(idx);
            self.total_entries = self.total_entries.saturating_sub(1);
            self.total_bytes = self.total_bytes.saturating_sub(gone.bytes.len());
            windows.is_empty()
        } else {
            false
        };
        if empty {
            self.rooms.remove(&path);
        }
        true
    }

    fn insert(&mut self, path: PathBuf, mut entry: RoomTail) {
        if entry.bytes.is_empty() || entry.bytes.len() > TAIL_CACHE_MAX_ENTRY_BYTES {
            return;
        }
        let new_end = entry.end();
        if let Some(windows) = self.rooms.get_mut(&path) {
            let mut i = 0;
            while i < windows.len() {
                let w = &windows[i];
                let stale_inode = (w.dev, w.ino) != (entry.dev, entry.ino);
                let stale_shrink = w.end() > entry.size || w.size > entry.size;
                let overlaps = w.base < new_end && entry.base < w.end();
                if stale_inode || stale_shrink || overlaps {
                    let gone = windows.swap_remove(i);
                    self.total_entries = self.total_entries.saturating_sub(1);
                    self.total_bytes = self.total_bytes.saturating_sub(gone.bytes.len());
                } else {
                    i += 1;
                }
            }
            while windows.len() >= TAIL_CACHE_WINDOWS_PER_ROOM {
                // Prefer evicting the oldest non-EOF historical window so live EOF tails stay pinned.
                let victim_idx = windows
                    .iter()
                    .enumerate()
                    .filter(|(_, w)| w.end() < entry.size)
                    .min_by_key(|(_, w)| w.seq)
                    .map(|(idx, _)| idx)
                    .or_else(|| windows.iter().enumerate().min_by_key(|(_, w)| w.seq).map(|(idx, _)| idx));
                let Some(idx) = victim_idx else { break };
                let gone = windows.swap_remove(idx);
                self.total_entries = self.total_entries.saturating_sub(1);
                self.total_bytes = self.total_bytes.saturating_sub(gone.bytes.len());
            }
            if windows.is_empty() {
                self.rooms.remove(&path);
            }
        }
        let add = entry.bytes.len();
        while self.total_entries >= TAIL_CACHE_MAX_ENTRIES
            || self.total_bytes.saturating_add(add) > TAIL_CACHE_MAX_BYTES
        {
            if !self.evict_one_global() {
                break;
            }
        }
        entry.seq = self.next_seq();
        self.total_entries = self.total_entries.saturating_add(1);
        self.total_bytes = self.total_bytes.saturating_add(add);
        self.rooms.entry(path).or_default().push(entry);
    }

    fn remove(&mut self, path: &std::path::Path) {
        if let Some(removed) = self.rooms.remove(path) {
            self.total_entries = self.total_entries.saturating_sub(removed.len());
            let bytes: usize = removed.iter().map(|w| w.bytes.len()).sum();
            self.total_bytes = self.total_bytes.saturating_sub(bytes);
        }
    }

    fn heap_bytes(&self) -> usize {
        self.rooms
            .iter()
            .map(|(path, windows)| {
                path.as_os_str().len()
                    + std::mem::size_of::<(PathBuf, Vec<RoomTail>)>()
                    + windows.capacity().saturating_sub(windows.len()) * std::mem::size_of::<RoomTail>()
                    + windows.iter().map(RoomTail::heap_bytes).sum::<usize>()
            })
            .sum()
    }
}

type RoomTails = Mutex<RoomTailCache>;

fn room_tails() -> &'static RoomTails {
    static TAILS: OnceLock<RoomTails> = OnceLock::new();
    TAILS.get_or_init(Default::default)
}

pub(crate) fn evict_room_tail(path: &std::path::Path) {
    if let Ok(mut held) = room_tails().lock() {
        held.remove(path);
    }
}

#[cfg(test)]
pub(crate) fn clear_room_tails_for_paths(paths: &[PathBuf]) {
    if let Ok(mut held) = room_tails().lock() {
        for p in paths {
            held.remove(p);
        }
    }
}

fn read_exact_at_vec(fh: &fs::File, at: u64, len: usize) -> std::io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mut buf = vec![0u8; len];
    if len > 0 {
        fh.read_exact_at(&mut buf, at)?;
    }
    Ok(buf)
}

fn probe_tail_matches(fh: &fs::File, snap: &RoomTail) -> bool {
    use std::os::unix::fs::FileExt;
    let mut scratch = [0u8; TAIL_PROBE_BYTES];
    if !snap.file_head.is_empty() {
        let n = snap.file_head.len();
        if fh.read_exact_at(&mut scratch[..n], 0).is_err() || &scratch[..n] != snap.file_head.as_ref() {
            return false;
        }
    }
    if snap.base > 0 {
        let n = snap.bytes.len().min(TAIL_PROBE_BYTES);
        if fh.read_exact_at(&mut scratch[..n], snap.base).is_err() || scratch[..n] != snap.bytes[..n] {
            return false;
        }
    }
    let tail_n = snap.bytes.len().min(TAIL_PROBE_BYTES);
    let tail_at = snap.end() - tail_n as u64;
    if snap.base == 0 && tail_at == 0 {
        return true;
    }
    fh.read_exact_at(&mut scratch[..tail_n], tail_at).is_ok()
        && scratch[..tail_n] == snap.bytes[snap.bytes.len() - tail_n..]
}

fn merge_tail_window(
    snap: &RoomTail,
    range: (u64, u64),
    head_delta: &[u8],
    tail_delta: &[u8],
    assembled: &[u8],
    open_stamp: crate::statkey::Stamp,
) -> Option<RoomTail> {
    let (off, want_end) = range;
    let (dev, ino) = (snap.dev, snap.ino);
    let fsize = open_stamp.2;
    let settled_stamp = crate::statkey::is_settled(open_stamp).then_some(open_stamp);
    if head_delta.is_empty() && tail_delta.is_empty() {
        return Some(RoomTail {
            dev,
            ino,
            size: fsize,
            mtime_ns: open_stamp.3,
            ctime_ns: open_stamp.4,
            settled_stamp,
            base: snap.base,
            bytes: Arc::clone(&snap.bytes),
            file_head: Arc::clone(&snap.file_head),
            seq: 0,
        });
    }
    let total_len = head_delta.len() + snap.bytes.len() + tail_delta.len();
    let comb_base = off.min(snap.base);
    if total_len <= TAIL_CACHE_MAX_ENTRY_BYTES {
        let mut merged = Vec::with_capacity(total_len);
        merged.extend_from_slice(head_delta);
        merged.extend_from_slice(&snap.bytes);
        merged.extend_from_slice(tail_delta);
        return Some(RoomTail {
            dev,
            ino,
            size: fsize,
            mtime_ns: open_stamp.3,
            ctime_ns: open_stamp.4,
            settled_stamp,
            base: comb_base,
            bytes: Arc::new(merged),
            file_head: Arc::clone(&snap.file_head),
            seq: 0,
        });
    }
    // Slide the tail window forward on append-at-tail rather than collapsing the cache down to a
    // tiny newly-appended slice (which would force lagging seats to re-read their full lag).
    if want_end >= snap.end() {
        let drop_n = total_len - TAIL_CACHE_MAX_ENTRY_BYTES;
        let mut kept = Vec::with_capacity(TAIL_CACHE_MAX_ENTRY_BYTES);
        let mut skip = drop_n;
        for part in [head_delta, snap.bytes.as_slice(), tail_delta] {
            if skip >= part.len() {
                skip -= part.len();
            } else {
                kept.extend_from_slice(&part[skip..]);
                skip = 0;
            }
        }
        return Some(RoomTail {
            dev,
            ino,
            size: fsize,
            mtime_ns: open_stamp.3,
            ctime_ns: open_stamp.4,
            settled_stamp,
            base: comb_base + drop_n as u64,
            bytes: Arc::new(kept),
            file_head: Arc::clone(&snap.file_head),
            seq: 0,
        });
    }
    if assembled.len() <= TAIL_CACHE_MAX_ENTRY_BYTES {
        return Some(RoomTail {
            dev,
            ino,
            size: fsize,
            mtime_ns: open_stamp.3,
            ctime_ns: open_stamp.4,
            settled_stamp,
            base: off,
            bytes: Arc::new(assembled.to_vec()),
            file_head: Arc::clone(&snap.file_head),
            seq: 0,
        });
    }
    None
}

/// Shared probe-verified incremental reader over `room_tails()` for a regular file slice `[off..want_end)`.
/// Returns `Ok(Some((off, want_end, bytes)))` when `bounds_for_size(file_size)` yields
/// `Some((off, want_end))` and `expected_ident` (when given) matches `(dev, ino)`, `Ok(None)` when
/// absent/empty/out-of-bounds; the returned offsets are the bounds the bytes were read under.
fn read_cached_slice_spanned(
    path: &std::path::Path,
    expected_ident: Option<(u64, u64)>,
    bounds_for_size: impl Fn(u64) -> Option<(u64, u64)>,
) -> std::io::Result<Option<(u64, u64, Vec<u8>)>> {
    use std::os::unix::fs::MetadataExt;
    let st = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => m,
        Ok(_) => return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "room log is not a regular file")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_room_tail(path);
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    if expected_ident.is_some_and(|id| id != (st.dev(), st.ino())) {
        return Ok(None);
    }
    let Some((off, want_end)) = bounds_for_size(st.size()) else {
        return Ok(None);
    };
    if want_end <= off {
        return Ok(Some((off, want_end, Vec::new())));
    }
    let file_stamp = crate::statkey::stamp_of(&st);
    if crate::statkey::is_settled(file_stamp) {
        if let Some(hit) = room_tails()
            .lock()
            .ok()
            .and_then(|mut held| held.slice_if_settled(path, file_stamp, off, want_end))
        {
            return Ok(Some((off, want_end, hit)));
        }
    }
    let mut fh = match fleetd_infra::fs::open_no_follow(path, fs::OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_room_tail(path);
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let meta = fh.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "room log is not a regular file"));
    }
    let (dev, ino, fsize) = (meta.dev(), meta.ino(), meta.size());
    if expected_ident.is_some_and(|id| id != (dev, ino)) {
        return Ok(None);
    }
    let Some((off, want_end)) = bounds_for_size(fsize) else {
        return Ok(None);
    };
    if want_end <= off {
        return Ok(Some((off, want_end, Vec::new())));
    }
    let open_stamp = crate::statkey::stamp_of(&meta);
    let prior = room_tails()
        .lock()
        .ok()
        .and_then(|mut held| held.snapshot_for(path, off, want_end, fsize));
    if let Some(snap) = prior.filter(|s| {
        (s.dev, s.ino) == (dev, ino)
            && !s.bytes.is_empty()
            && s.end() <= fsize
            && s.size <= fsize
            && (s.size < fsize || (s.mtime_ns, s.ctime_ns) == (open_stamp.3, open_stamp.4))
            && off <= s.end()
            && want_end >= s.base
    }) {
        if probe_tail_matches(&fh, &snap) {
            let head_len = snap.base.saturating_sub(off) as usize;
            let tail_len = want_end.saturating_sub(snap.end()) as usize;
            // fail-open-allow: cache delta read failure falls through to the direct read below
            if let (Ok(head_delta), Ok(tail_delta)) = (
                read_exact_at_vec(&fh, off, head_len),
                read_exact_at_vec(&fh, snap.end(), tail_len),
            ) {
                let after_meta = fh.metadata().ok();
                let after_stamp = after_meta.as_ref().map(crate::statkey::stamp_of);
                let shrunk = after_meta.as_ref().is_some_and(|am| am.size() < snap.end());
                if !shrunk {
                    let mid_start = (off.max(snap.base) - snap.base) as usize;
                    let mid_end = (want_end.min(snap.end()) - snap.base) as usize;
                    let mut assembled =
                        Vec::with_capacity(head_delta.len() + (mid_end - mid_start) + tail_delta.len());
                    assembled.extend_from_slice(&head_delta);
                    assembled.extend_from_slice(&snap.bytes[mid_start..mid_end]);
                    assembled.extend_from_slice(&tail_delta);
                    if after_stamp == Some(open_stamp) {
                        if let Some(entry) = merge_tail_window(
                            &snap,
                            (off, want_end),
                            &head_delta,
                            &tail_delta,
                            &assembled,
                            open_stamp,
                        ) {
                            if let Ok(mut held) = room_tails().lock() {
                                held.insert(path.to_path_buf(), entry);
                            }
                        }
                    }
                    return Ok(Some((off, want_end, assembled)));
                }
            }
        }
    }
    let want = (want_end - off) as usize;
    fh.seek(std::io::SeekFrom::Start(off))?;
    let mut buf = Vec::with_capacity(want);
    fh.by_ref().take(want as u64).read_to_end(&mut buf)?;
    let same_stamp = fh.metadata().ok().map(|after| crate::statkey::stamp_of(&after)) == Some(open_stamp);
    if !buf.is_empty() && buf.len() <= TAIL_CACHE_MAX_ENTRY_BYTES && same_stamp {
        let head_len = fsize.min(TAIL_PROBE_BYTES as u64) as usize;
        // fail-open-allow: cache head probe failure only skips populating the cache; the read succeeded
        let file_head = if off == 0 && buf.len() >= head_len {
            Some(buf[..head_len].to_vec())
        } else {
            read_exact_at_vec(&fh, 0, head_len).ok()
        };
        if let Some(file_head) = file_head {
            let entry = RoomTail {
                dev,
                ino,
                size: fsize,
                mtime_ns: open_stamp.3,
                ctime_ns: open_stamp.4,
                settled_stamp: crate::statkey::is_settled(open_stamp).then_some(open_stamp),
                base: off,
                bytes: Arc::new(buf.clone()),
                file_head: Arc::from(file_head),
                seq: 0,
            };
            if let Ok(mut held) = room_tails().lock() {
                held.insert(path.to_path_buf(), entry);
            }
        }
    } else if buf.is_empty() || !same_stamp {
        if let Ok(mut held) = room_tails().lock() {
            held.remove(path);
        }
    }
    Ok(Some((off, want_end, buf)))
}

/// [`read_cached_slice_spanned`] keeping only the bytes.
fn read_cached_slice(
    path: &std::path::Path,
    expected_ident: Option<(u64, u64)>,
    bounds_for_size: impl Fn(u64) -> Option<(u64, u64)>,
) -> std::io::Result<Option<Vec<u8>>> {
    read_cached_slice_spanned(path, expected_ident, bounds_for_size)
        .map(|got| got.map(|(_, _, bytes)| bytes))
}

pub(crate) fn read_tail_span_cached(
    path: &std::path::Path,
    dev: u64,
    ino: u64,
    width: u64,
) -> std::io::Result<Option<(u64, Vec<u8>)>> {
    read_cached_slice_spanned(path, Some((dev, ino)), |size| {
        Some((size.saturating_sub(width), size))
    })
    .map(|got| got.map(|(off, _, bytes)| (off, bytes)))
}

/// Read the last `max_bytes` of a regular room log through `RoomTailCache` (used by `postop::rows_from`).
pub(crate) fn read_last_bytes_cached(path: &std::path::Path, max_bytes: u64) -> Option<Vec<u8>> {
    if max_bytes == 0 {
        return Some(Vec::new());
    }
    // fail-open-allow: callers (`rows_from`) treat unreadable/missing files as empty tail
    read_cached_slice(path, None, |size| {
        if size == 0 {
            None
        } else {
            Some((size.saturating_sub(max_bytes), size))
        }
    })
    .ok()
    .flatten()
}

/// Read `[from..eof)` of a regular room log pinned to `(dev, ino)` when `eof - from <= max_bytes`,
/// through `RoomTailCache` (used by `doorbell::ack_ids_since` and cold `ackop` legacy-ack checks).
pub(crate) fn read_range_from_cached(
    path: &std::path::Path,
    dev: u64,
    ino: u64,
    from: u64,
    max_bytes: u64,
) -> Option<Vec<u8>> {
    // fail-open-allow: callers fall back to `span_index` when the room moved or exceeded `max_bytes`
    read_cached_slice(path, Some((dev, ino)), |size| {
        (from <= size && size.saturating_sub(from) <= max_bytes).then_some((from, size))
    })
    .ok()
    .flatten()
}

pub fn window(
    store: &ChatStore,
    room: &str,
    cur: &Value,
    cap: Option<usize>,
) -> Result<Option<Window>> {
    window_holding(store, room, cur, cap, true)
}

/// [`window`]; `hold` false leaves the bytes it read out of the shared tails: for a reader that keeps the parsed rows itself
/// and asks again only for what came after them.
pub(crate) fn window_holding(
    store: &ChatStore,
    room: &str,
    cur: &Value,
    cap: Option<usize>,
    hold: bool,
) -> Result<Option<Window>> {
    let cap = cap.unwrap_or_else(|| store.settings().usize("chat.scan_cap_bytes"));
    let path = store.room_path(room);
    let mut st = match fs::symlink_metadata(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !st.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "room log is not a regular file",
        )
        .into());
    }
    use std::os::unix::fs::MetadataExt;
    let compute = |s: &fs::Metadata| {
        let stamp = Some(s.ctime() * 1_000_000_000 + s.ctime_nsec());
        let mut off = int_field(cur, "off").unwrap_or(0);
        let mut suppress: Option<String> = cur.get("skip").and_then(|v| v.as_str()).map(str::to_string);
        if suppress.as_deref() == Some("") {
            suppress = None;
        }
        let fresh = cursor::replaced_in_place(s, cur);
        let (anchored, mut anchor) = cursor::cursor_row(cur);
        let mut at_eof = false;
        if (Some(s.dev()), Some(s.ino())) != (int_field(cur, "dev"), int_field(cur, "ino"))
            || s.size() < off
            || fresh
        {
            off = 0;
            suppress = if anchored {
                anchor.clone()
            } else {
                cur.get("rid").and_then(|v| v.as_str()).map(str::to_string)
            };
            anchor = None;
        } else if s.size() == off {
            at_eof = true;
        }
        (stamp, off, suppress, fresh, anchor, at_eof)
    };
    let (mut stamp, mut off, mut suppress, mut fresh, mut anchor, at_eof) = compute(&st);
    if at_eof {
        return Ok(suppress.map(|_| Window {
            dev: Some(st.dev()),
            ino: Some(st.ino()),
            ct: stamp,
            replaced: fresh,
            file_size: Some(st.size()),
            ..Window::default()
        }));
    }
    let file_stamp = crate::statkey::stamp_of(&st);
    let mut want_end = st.size().min(off.saturating_add(cap as u64));
    let cached = crate::statkey::is_settled(file_stamp)
        .then(|| {
            room_tails()
                .lock()
                .ok()
                .and_then(|mut held| held.slice_if_settled(&path, file_stamp, off, want_end))
        })
        .flatten();
    let data = if let Some(hit) = cached {
        hit
    } else {
        let mut fh = match fleetd_infra::fs::open_no_follow(&path, fs::OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                evict_room_tail(&path);
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        let m = fh.metadata()?;
        if !m.file_type().is_file() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "room log is not a regular file").into());
        }
        let open_stamp = crate::statkey::stamp_of(&m);
        if open_stamp != file_stamp {
            st = m;
            let (s2, o2, sup2, f2, a2, open_eof) = compute(&st);
            stamp = s2;
            off = o2;
            suppress = sup2;
            fresh = f2;
            anchor = a2;
            if open_eof {
                return Ok(suppress.map(|_| Window {
                    dev: Some(st.dev()),
                    ino: Some(st.ino()),
                    ct: stamp,
                    replaced: fresh,
                    file_size: Some(st.size()),
                    ..Window::default()
                }));
            }
            want_end = st.size().min(off.saturating_add(cap as u64));
        }
        let (dev, ino, fsize) = (st.dev(), st.ino(), st.size());
        let prior = room_tails()
            .lock()
            .ok()
            .and_then(|mut held| held.snapshot_for(&path, off, want_end, fsize));
        let mut reused: Option<Vec<u8>> = None;
        if let Some(snap) = prior.filter(|s| {
            (s.dev, s.ino) == (dev, ino)
                && !s.bytes.is_empty()
                && s.end() <= fsize
                && s.size <= fsize
                && (s.size < fsize || (s.mtime_ns, s.ctime_ns) == (open_stamp.3, open_stamp.4))
                && off <= s.end()
                && want_end >= s.base
        }) {
            if probe_tail_matches(&fh, &snap) {
                let head_len = snap.base.saturating_sub(off) as usize;
                let tail_len = want_end.saturating_sub(snap.end()) as usize;
                // fail-open-allow: cache delta read failure falls through to the full fail-closed read below
                if let (Ok(head_delta), Ok(tail_delta)) = (
                    read_exact_at_vec(&fh, off, head_len),
                    read_exact_at_vec(&fh, snap.end(), tail_len),
                ) {
                    let after_meta = fh.metadata().ok();
                    let after_stamp = after_meta.as_ref().map(crate::statkey::stamp_of);
                    let shrunk = after_meta.as_ref().is_some_and(|am| am.size() < snap.end());
                    if !shrunk {
                        let mid_start = (off.max(snap.base) - snap.base) as usize;
                        let mid_end = (want_end.min(snap.end()) - snap.base) as usize;
                        let mut assembled =
                            Vec::with_capacity(head_delta.len() + (mid_end - mid_start) + tail_delta.len());
                        assembled.extend_from_slice(&head_delta);
                        assembled.extend_from_slice(&snap.bytes[mid_start..mid_end]);
                        assembled.extend_from_slice(&tail_delta);
                        if hold && after_stamp == Some(open_stamp) {
                            if let Some(entry) = merge_tail_window(
                                &snap,
                                (off, want_end),
                                &head_delta,
                                &tail_delta,
                                &assembled,
                                open_stamp,
                            ) {
                                if let Ok(mut held) = room_tails().lock() {
                                    held.insert(path.clone(), entry);
                                }
                            }
                        }
                        reused = Some(assembled);
                    }
                }
            }
        }
        if let Some(hit) = reused {
            hit
        } else {
            if fh.seek(std::io::SeekFrom::Start(off)).is_err() {
                return Ok(None);
            }
            let mut buf = Vec::with_capacity(cap.min(fsize.saturating_sub(off) as usize));
            fh.by_ref().take(cap as u64).read_to_end(&mut buf)?;
            let same_stamp = fh.metadata().ok().map(|after| crate::statkey::stamp_of(&after)) == Some(open_stamp);
            if hold && !buf.is_empty() && buf.len() <= TAIL_CACHE_MAX_ENTRY_BYTES && same_stamp {
                let head_len = fsize.min(TAIL_PROBE_BYTES as u64) as usize;
                // fail-open-allow: cache head probe failure only skips populating the cache; the read itself already succeeded
                let file_head = if off == 0 && buf.len() >= head_len {
                    Some(buf[..head_len].to_vec())
                } else {
                    read_exact_at_vec(&fh, 0, head_len).ok()
                };
                if let Some(file_head) = file_head {
                    let entry = RoomTail {
                        dev,
                        ino,
                        size: fsize,
                        mtime_ns: open_stamp.3,
                        ctime_ns: open_stamp.4,
                        settled_stamp: crate::statkey::is_settled(open_stamp).then_some(open_stamp),
                        base: off,
                        bytes: Arc::new(buf.clone()),
                        file_head: Arc::from(file_head),
                        seq: 0,
                    };
                    if let Ok(mut held) = room_tails().lock() {
                        held.insert(path, entry);
                    }
                }
            } else if buf.is_empty() || !same_stamp {
                if let Ok(mut held) = room_tails().lock() {
                    held.remove(&path);
                }
            }
            buf
        }
    };
    let ct = if off + data.len() as u64 > st.size() {
        None
    } else {
        stamp
    };
    let truncated = (off + data.len() as u64) < st.size();
    let mut entries: Vec<(Option<Row>, u64, u64)> = Vec::new();
    let mut pos = off;
    for chunk in data.split(|b| *b == b'\n') {
        let end = pos + chunk.len() as u64 + 1;
        if end > off + data.len() as u64 {
            break;
        }
        if !chunk.is_empty() {
            entries.push((line_row(chunk), pos, end));
        }
        pos = end;
    }
    let base = off;
    let ground: Option<String> = cur.get("rid").and_then(|v| v.as_str()).map(str::to_string);
    let mut out = Window {
        dev: Some(st.dev()),
        ino: Some(st.ino()),
        base,
        entries: entries.clone(),
        ground: ground.clone(),
        skip: None,
        ct,
        anchor: None,
        anchor_unknown: false,
        truncated,
        replaced: fresh,
        file_size: Some(st.size()),
        reset: false,
    };
    let start_anchor = if off > 0 { anchor.clone() } else { None };
    if let Some(suppress) = suppress {
        for (i, (row, _start, end)) in entries.iter().enumerate() {
            if let Some(row) = row {
                if row_key(row) == suppress {
                    out.base = *end;
                    out.entries = entries[i + 1..].to_vec();
                    if !suppress.starts_with('@') {
                        out.ground = Some(suppress.clone());
                    }
                    out.skip = None;
                    out.anchor = Some(suppress);
                    return Ok(Some(out));
                }
            }
        }
        if off + data.len() as u64 == st.size() && (data.is_empty() || data.ends_with(b"\n")) {
            out.base = 0;
            out.entries = if off == 0 { entries } else { Vec::new() };
            out.ground = None;
            out.skip = None;
            out.anchor = None;
            out.anchor_unknown = false;
            out.reset = off > 0;
            return Ok(Some(out));
        }
        out.base = entries.last().map(|e| e.2).unwrap_or(off);
        out.entries = Vec::new();
        out.ground = ground;
        out.skip = Some(suppress);
        out.anchor = None;
        out.anchor_unknown = true;
        return Ok(Some(out));
    }
    out.anchor = start_anchor;
    Ok(Some(out))
}

// ---------------------------------------------------------------------------
// acks in a window (fleet/chatread/wakeack.py)
// ---------------------------------------------------------------------------

/// Which session an ack must record: every one (`EVERY_SESSION`), or the named one (and `None` honours none).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SessionKey {
    Every,
    Of(Option<String>),
}

/// The row ids `row` acks for `seat`. With no session fence it is the seat-level ack the ring reads; given one, the ack
/// counts only when it records that session. A `None` session honours no ack. Sender withdrawals are never recipient acks.
pub(crate) fn acks_of(row: &Row, seat: &str, session: &SessionKey) -> Vec<String> {
    if row.get("ackstate").and_then(Value::as_str) == Some("withdrawn") {
        return Vec::new();
    }
    if let SessionKey::Of(want) = session {
        let ok = match want {
            None => false,
            Some(want) => row
                .get("session")
                .and_then(Value::as_str)
                .is_some_and(|s| s == cursor::sid8(Some(want)).unwrap_or_default()),
        };
        if !ok {
            return Vec::new();
        }
    }
    if names_match(
        &py_str(row.get("from").unwrap_or(&Value::Null)),
        std::iter::once(&seat.to_string()),
    ) {
        crate::render::ack_ids(row)
    } else {
        Vec::new()
    }
}

/// `{ack state path: [stamp, {row id: {sender}} withdrawn, {(seat, session): row ids acked}]}`: what [`recorded`] and
/// [`acked_at`] derive from a room's ack records, kept while the file stands at the settled stamp it was read at.
type AckViews = Mutex<
    HashMap<
        PathBuf,
        (
            crate::statkey::Stamp,
            HashMap<String, BTreeSet<String>>,
            HashMap<(String, String), BTreeSet<String>>,
        ),
    >,
>;

/// `chat.ack_view_max` as the last [`ack_view`] that kept an answer read it, for the census (0 until then).
static ACK_VIEW_MAX: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn ack_views() -> &'static AckViews {
    static VIEWS: OnceLock<AckViews> = OnceLock::new();
    VIEWS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn session_token(session: &SessionKey) -> String {
    match session {
        SessionKey::Every => "*".into(),
        SessionKey::Of(Some(s)) => cursor::sid8(Some(s)).unwrap_or_default(),
        SessionKey::Of(None) => "-".into(),
    }
}

/// `(row ids this seat or session acked, {row id: {sender}} withdrawn)` by the room's ack records, read once per change.
pub fn ack_view(
    store: &ChatStore,
    room: &str,
    seat: Option<&str>,
    session: &SessionKey,
) -> (BTreeSet<String>, HashMap<String, BTreeSet<String>>) {
    ack_view_in(ack_views(), &ACK_VIEW_MAX, store, room, seat, session)
}

fn ack_view_in(
    views: &AckViews,
    max_slot: &std::sync::atomic::AtomicUsize,
    store: &ChatStore,
    room: &str,
    seat: Option<&str>,
    session: &SessionKey,
) -> (BTreeSet<String>, HashMap<String, BTreeSet<String>>) {
    let path = store.ack_path(room);
    let stamp = crate::statkey::settled(&path);
    let key = (seat.unwrap_or("").to_string(), session_token(session));
    if let Some(stamp) = stamp {
        if let Ok(held) = views.lock() {
            if let Some((at, withdrawn, answers)) = held.get(&path) {
                if *at == stamp {
                    if let Some(mine) = answers.get(&key) {
                        return (mine.clone(), withdrawn.clone());
                    }
                }
            }
        }
    }
    let (mine, withdrawn, fault) = crate::pending::ack_view_compact(store, room, seat, session);
    if fault.is_none() {
        if let Some(stamp) = stamp {
            if let Ok(mut held) = views.lock() {
                let cap = store.settings().int("chat.ack_view_max").max(1) as usize;
                max_slot.store(cap, std::sync::atomic::Ordering::Relaxed);
                if held.values().map(|v| v.2.len()).sum::<usize>() >= cap {
                    held.clear();
                }
                let entry = held
                    .entry(path.clone())
                    .or_insert_with(|| (stamp, HashMap::new(), HashMap::new()));
                if entry.0 != stamp {
                    *entry = (stamp, HashMap::new(), HashMap::new());
                }
                entry.1 = withdrawn.clone();
                entry.2.insert(key, mine.clone());
            }
        }
    }
    (mine, withdrawn)
}

/// `recorded(room, seat, session)`: the row ids this seat (or its session) acked by the ack records.
pub fn recorded(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: &SessionKey,
) -> BTreeSet<String> {
    ack_view(store, room, Some(seat), session).0
}

/// `acked_at`: the starts of the rows in `entries` this session of `seat` acked (or whose sender withdrew them).
pub fn acked_at(
    store: &ChatStore,
    room: &str,
    entries: &[(Option<Row>, u64, u64)],
    seat: &str,
    session: &SessionKey,
) -> BTreeSet<u64> {
    if !entries.iter().any(|(row, _, _)| row.as_ref().and_then(|r| r.get("id")).and_then(Value::as_str).is_some()) {
        return BTreeSet::new();
    }
    let mut last: HashMap<String, i64> = HashMap::new();
    for (row, start, _end) in entries {
        if let Some(row) = row {
            for a in acks_of(row, seat, session) {
                last.insert(a, *start as i64);
            }
        }
    }
    let (seen, withdrawn) = ack_view(store, room, Some(seat), session);
    let mut out = BTreeSet::new();
    for (row, start, end) in entries {
        let Some(row) = row else { continue };
        let id = row
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let by_ack_row = last.get(&id).is_some_and(|s| *s >= *end as i64);
        let sender = crate::names::canonical(&py_str(row.get("from").unwrap_or(&Value::Null)))
            .unwrap_or_default();
        let by_withdrawal = withdrawn.get(&id).is_some_and(|who| who.contains(&sender));
        if by_ack_row || seen.contains(&id) || by_withdrawal {
            out.insert(*start);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// still owed: the one test
// ---------------------------------------------------------------------------

/// The still-owed test for one window of one room: [`Reaching::reaches`] answers whether one row is still owed.
pub struct Reaching<'a> {
    dev: u64,
    ino: u64,
    done: BTreeSet<String>,
    held: BTreeSet<String>,
    woke: i64,
    acked: BTreeSet<u64>,
    seat: &'a str,
    room: &'a str,
    settings: &'a Settings,
    scope: &'a Scope,
    ambient: bool,
    beacon: bool,
    admitted: bool,
}

impl<'a> Reaching<'a> {
    /// Build the test from a wake cursor, the seat's acked starts and the window's own file.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        dev: u64,
        ino: u64,
        wake_cur: &Value,
        seat: &'a str,
        room: &'a str,
        settings: &'a Settings,
        scope: &'a Scope,
        acked: BTreeSet<u64>,
        ambient: bool,
        beacon: bool,
        fresh: bool,
        size: Option<u64>,
        admitted: bool,
    ) -> Self {
        let held: BTreeSet<String> = wake_cur
            .get("held")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let done: BTreeSet<String> = wake_cur
            .get("done")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str())
                    .filter(|t| {
                        !fresh
                            || cursor::occurrence_parts(t).map(|p| (p.0, p.1)) != Some((dev, ino))
                    })
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let same_file = !fresh
            && (int_field(wake_cur, "dev"), int_field(wake_cur, "ino")) == (Some(dev), Some(ino));
        let woke = if same_file && size.is_none_or(|s| int_field(wake_cur, "off").unwrap_or(0) <= s)
        {
            int_field(wake_cur, "off").unwrap_or(0) as i64
        } else {
            -1
        };
        Self {
            dev,
            ino,
            done,
            held,
            woke,
            acked,
            seat,
            room,
            settings,
            scope,
            ambient,
            beacon,
            admitted,
        }
    }

    /// Is the row at `(start, end)` still owed delivery?
    /// True when `self.acked` could affect `reaches(row, start, end)` or `held` consumption for this entry;
    /// callers skip reading `.ack.jsonl` when no window entry satisfies this.
    pub(crate) fn needs_acked(&self, row: Option<&Row>, start: u64, end: u64) -> bool {
        let Some(row) = row else { return false };
        let token = cursor::occurrence(self.dev, self.ino, start);
        if self.held.contains(&token) {
            return true;
        }
        if self.done.contains(&token) {
            return false;
        }
        end as i64 > self.woke
            && (self.admitted
                || deliverable::deliverable(
                    self.settings,
                    row,
                    self.seat,
                    self.room,
                    self.scope,
                    self.ambient,
                    self.beacon,
                ))
    }

    pub(crate) fn set_acked(&mut self, acked: BTreeSet<u64>) {
        self.acked = acked;
    }

    pub fn reaches(&self, row: Option<&Row>, start: u64, end: u64) -> bool {
        let Some(row) = row else { return false };
        let token = cursor::occurrence(self.dev, self.ino, start);
        if self.done.contains(&token) || self.acked.contains(&start) {
            return false;
        }
        if self.held.contains(&token) && !self.beacon {
            return true;
        }
        end as i64 > self.woke
            && (self.admitted
                || deliverable::deliverable(
                    self.settings,
                    row,
                    self.seat,
                    self.room,
                    self.scope,
                    self.ambient,
                    self.beacon,
                ))
    }
}

/// `owed`: the room's rows past this session's delivery cursor that are still owed to `seat`, in room order.
pub fn owed(
    store: &ChatStore,
    law: &crate::needs_act::Law<'_>,
    room: &str,
    seat: &str,
    session: Option<&str>,
    scope: &Scope,
) -> Result<Vec<(Option<Row>, u64, u64)>> {
    let Some(session) = session.filter(|s| !s.is_empty()) else {
        return Ok(Vec::new());
    };
    let settings = law.settings;
    let (delivery_cur, fault) = cursor::checked(store, room, seat, Some(session), false);
    let (wake_cur, wake_fault) = cursor::checked(store, room, seat, Some(session), true);
    let (Some(delivery_cur), Some(wake_cur)) = (delivery_cur, wake_cur) else {
        return Ok(Vec::new());
    };
    if fault.is_some() || wake_fault.is_some() {
        return Ok(Vec::new());
    }
    let Some(got) = window(store, room, &delivery_cur, None)? else {
        return Ok(Vec::new());
    };
    let mut reaching = Reaching::new(
        got.dev.unwrap_or(0),
        got.ino.unwrap_or(0),
        &wake_cur,
        seat,
        room,
        settings,
        scope,
        BTreeSet::new(),
        true,
        false,
        got.replaced,
        None,
        false,
    );
    if got
        .entries
        .iter()
        .any(|(row, start, end)| reaching.needs_acked(row.as_ref(), *start, *end))
    {
        reaching.set_acked(acked_at(
            store,
            room,
            &got.entries,
            seat,
            &SessionKey::Of(Some(session.to_string())),
        ));
    }
    let rows: Vec<(Option<Row>, u64, u64)> = got
        .entries
        .into_iter()
        .filter(|(row, start, end)| reaching.reaches(row.as_ref(), *start, *end))
        .collect();
    Ok(superseded_out(rows))
}

/// A state row whose head names what it is the state OF: only the newest under one head from one sender is owed.
/// A cured red of main has one row a seat, from before its change is named until after (fleetd-actuators resident.rs).
pub const STATE_HEADS: [&str; 2] = ["[capacity mode ", "[main red "];

fn state_head(row: &Row) -> Option<(String, String)> {
    let text = row.get("text").and_then(|v| v.as_str())?;
    let head = STATE_HEADS.iter().find(|h| text.starts_with(**h))?;
    let end = text.find(']')?;
    Some((
        py_str(row.get("from").unwrap_or(&Value::Null)),
        text[..=end].to_string() + &head[..0],
    ))
}

/// `superseded_out`: the rows without each state row a later row from the same sender under the same head supersedes.
pub fn superseded_out(rows: Vec<(Option<Row>, u64, u64)>) -> Vec<(Option<Row>, u64, u64)> {
    let mut newest: HashMap<(String, String), usize> = HashMap::new();
    for (i, (row, _s, _e)) in rows.iter().enumerate() {
        if let Some(head) = row.as_ref().and_then(state_head) {
            newest.insert(head, i);
        }
    }
    rows.into_iter()
        .enumerate()
        .filter(
            |(i, (row, _s, _e))| match row.as_ref().and_then(state_head) {
                None => true,
                Some(head) => newest.get(&head) == Some(i),
            },
        )
        .map(|(_, r)| r)
        .collect()
}

// ---------------------------------------------------------------------------
// the crossing
// ---------------------------------------------------------------------------

/// The occurrence tokens of the rows a read showed, as the room stands now. A row that moved under the two calls is no
/// longer the row the read printed, and is dropped: it stays owed.
///
/// The room's row spans come from the bounded incremental span index (`crate::span_index`), so a discharge reads
/// only what was appended since the last sync and never materializes a whole-room `Checked` parse even when the
/// room's parsed heap exceeds `chat.rows_hold_bytes`.
pub fn shown_tokens(store: &ChatStore, room: &str, shown: &[Printed]) -> Result<BTreeSet<String>> {
    let wanted: BTreeSet<&str> = shown.iter().filter_map(|p| p.id.as_deref()).collect();
    if wanted.is_empty() {
        return Ok(BTreeSet::new());
    }
    let Ok(Some((dev, ino, starts))) =
        crate::span_index::first_occurrences_by_ids_path(&store.room_path(room), &wanted)
    else {
        return Ok(BTreeSet::new());
    };
    Ok(starts
        .into_iter()
        .map(|start| cursor::occurrence(dev, ino, start))
        .collect())
}

/// One pass of a read's shown delivery: walk one window past the delivery cursor, up to the first row still owed and not
/// shown, and commit. `true` when the cursor was written.
pub fn cross_shown(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: Option<&str>,
    shown: &BTreeSet<String>,
) -> Result<bool> {
    cross_shown_via(store, room, seat, session, shown, "read")
}

/// Like [`cross_shown`], naming the delivery path recorded in the per-delivery trace log (`"read"`, `"hook_read"`, `"inbox"`).
pub fn cross_shown_via(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: Option<&str>,
    shown: &BTreeSet<String>,
    path: &str,
) -> Result<bool> {
    let _guard = cursor::moving(store, room, seat, session)?;
    cross_held(store, room, seat, session, shown, path)
}

fn cross_held(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: Option<&str>,
    shown: &BTreeSet<String>,
    path: &str,
) -> Result<bool> {
    let settings = store.settings();
    let session = session.filter(|s| !s.is_empty());
    let (delivery_cur, fault) = cursor::checked(store, room, seat, session, false);
    let (wake_cur, wake_fault) = cursor::checked(store, room, seat, session, true);
    let (Some(delivery_cur), Some(wake_cur)) = (delivery_cur, wake_cur) else {
        return Ok(false);
    };
    if fault.is_some() || wake_fault.is_some() {
        return Ok(false);
    }
    let Some(got) = window(store, room, &delivery_cur, None)? else {
        return Ok(false);
    };
    let dev = got.dev.unwrap_or(0);
    let ino = got.ino.unwrap_or(0);
    let fresh = got.replaced;
    let mut held: BTreeSet<String> = wake_cur
        .get("held")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let mut done: BTreeSet<String> = wake_cur
        .get("done")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .filter(|t| {
                    !fresh || cursor::occurrence_parts(t).map(|p| (p.0, p.1)) != Some((dev, ino))
                })
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let session_key = SessionKey::Of(session.map(str::to_string));
    let scope = seat_scope(store, seat);
    let mut reaching = Reaching::new(
        dev,
        ino,
        &wake_cur,
        seat,
        room,
        &settings,
        &scope,
        BTreeSet::new(),
        true,
        false,
        fresh,
        None,
        false,
    );
    let acked = if got
        .entries
        .iter()
        .any(|(row, start, end)| reaching.needs_acked(row.as_ref(), *start, *end))
    {
        let a = acked_at(store, room, &got.entries, seat, &session_key);
        reaching.set_acked(a.clone());
        a
    } else {
        BTreeSet::new()
    };
    let mut crossed: Vec<(Option<Row>, u64, u64)> = Vec::new();
    let mut last_end = got.base;
    let mut last_rid = got.ground.clone();
    let mut last_key: Option<String> = got.anchor.clone();
    let mut unknown = got.anchor_unknown;
    for (row, start, end) in got.entries.clone() {
        if reaching.reaches(row.as_ref(), start, end)
            && !shown.contains(&cursor::occurrence(dev, ino, start))
        {
            break;
        }
        crossed.push((row.clone(), start, end));
        last_end = end;
        if let Some(row) = &row {
            if let Some(id) = row.get("id").and_then(|v| v.as_str()) {
                last_rid = Some(id.to_string());
            }
            last_key = Some(row_key(row));
            unknown = false;
        }
    }
    let mut delivered_ids: Vec<String> = Vec::new();
    for (row, start, end) in &crossed {
        let token = cursor::occurrence(dev, ino, *start);
        let reaches = reaching.reaches(row.as_ref(), *start, *end);
        if held.contains(&token) && (reaches || acked.contains(start)) {
            held.remove(&token);
        }
        if reaches && shown.contains(&token) {
            if let Some(r) = row {
                let rid = r
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| row_key(r));
                delivered_ids.push(rid);
            }
        }
    }
    for token in shown {
        held.remove(token);
    }
    let same_file = !fresh
        && (
            int_field(&delivery_cur, "dev"),
            int_field(&delivery_cur, "ino"),
        ) == (Some(dev), Some(ino));
    let cbase = if same_file {
        int_field(&delivery_cur, "base").unwrap_or(0)
    } else {
        0
    };
    let active =
        delivery_cur.get("active").is_some_and(|v| truthy(Some(v))) || !got.entries.is_empty();
    let anchor = if unknown {
        Anchor::Unknown
    } else {
        last_key.as_deref().map_or(Anchor::Start, Anchor::Key)
    };
    let mut target = cursor::state(
        dev,
        ino,
        last_end,
        last_rid.as_deref(),
        got.ct,
        active,
        cbase,
        anchor,
    );
    if let Some(skip) = &got.skip {
        target.insert("skip".into(), json!(skip));
    }
    let mut wake = wake_cur.as_object().cloned().unwrap_or_default();
    let wake_off = int_field(&wake_cur, "off").unwrap_or(0);
    let ahead = fresh
        || (int_field(&wake_cur, "dev"), int_field(&wake_cur, "ino")) != (Some(dev), Some(ino))
        || last_end > wake_off;
    if ahead && (fresh || held.is_empty()) {
        wake = target.clone();
        let was_active = wake_cur.get("active").is_some_and(|v| truthy(Some(v)));
        wake.insert("active".into(), json!(active || was_active));
        let keep: BTreeSet<String> = done
            .into_iter()
            .filter(|t| match cursor::occurrence_parts(t) {
                Some(p) => p.0 != dev || p.1 != ino || p.2 >= last_end,
                None => true,
            })
            .collect();
        done = keep;
    }
    if !held.is_empty() {
        wake.insert(
            "held".into(),
            json!(held.iter().cloned().collect::<Vec<_>>()),
        );
    } else {
        wake.remove("held");
    }
    if !done.is_empty() {
        wake.insert(
            "done".into(),
            json!(done.iter().cloned().collect::<Vec<_>>()),
        );
    } else {
        wake.remove("done");
    }
    cursor::commit(
        store,
        room,
        seat,
        session,
        Some(target.clone()),
        Some(wake.clone()),
    )?;
    if session.is_some() {
        let seat_cur = cursor::checked(store, room, seat, None, false).0;
        let lagged = seat_cur.as_ref().is_none_or(|c| {
            (int_field(c, "dev"), int_field(c, "ino")) != (Some(dev), Some(ino))
                || int_field(c, "off").unwrap_or(0) < last_end
        });
        if lagged {
            cursor::commit(store, room, seat, None, Some(target), Some(wake))?;
        }
    }
    if !delivered_ids.is_empty() {
        record_deliveries(store, room, seat, session, &delivered_ids, path);
    }
    Ok(true)
}

pub fn seat_scope(store: &ChatStore, seat: &str) -> Scope {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let rows = crate::roster::load_roster_shared(store);
    seat_scope_from_roster(&rows, seat, now)
}

/// Same as [`seat_scope`], reusing an already-loaded shared roster view to avoid redundant
/// `.roster.json` reads inside the racy window.
pub(crate) fn seat_scope_from_roster(rows: &crate::roster::Rows, seat: &str, now: i64) -> Scope {
    let row = crate::roster::seat_row(seat, rows)
        .cloned()
        .unwrap_or_default();
    let home = row
        .get("home_room")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mute: Vec<String> = row
        .get("mute")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(crate::store::slug)
                .collect()
        })
        .unwrap_or_default();
    let tracked = ["joined", "session", "sessions"]
        .iter()
        .any(|k| row.get(*k).is_some_and(|v| truthy(Some(v))));
    let aliases = if seat.is_empty() {
        Vec::new()
    } else {
        crate::roster::alias_names(seat, rows, now)
    };
    Scope {
        home,
        mute,
        tracked,
        aliases,
        project_only: false,
    }
}

// ---------------------------------------------------------------------------
// the discharge and the op answer
// ---------------------------------------------------------------------------

/// `holds_cursor`: does this reader hold a delivery cursor in `room`?
pub fn holds_cursor(store: &ChatStore, room: &str, seat: &str, session: Option<&str>) -> bool {
    cursor::checked(store, room, seat, session, false)
        .0
        .is_some()
}

pub fn receipt(printed: &[Printed]) -> Map<String, Value> {
    let had = !printed.is_empty();
    let texts: Vec<Option<&str>> = printed.iter().map(|p| p.text.as_deref()).collect();
    let n = crate::render::whole(&texts);
    let mut part = false;
    let mut keep = Vec::new();
    for p in &printed[..n.min(printed.len())] {
        if p.text.is_some() {
            part = p.partial;
        }
        if !part {
            keep.push(json!({"i": p.index, "id": p.id}));
        }
    }
    let fits = n == printed.len() && keep.len() == n;
    let first = printed.first();
    let never = keep.is_empty()
        && !first.is_some_and(|p| p.partial)
        && crate::render::whole(&[first.and_then(|p| p.text.as_deref())]) == 0;
    let mut out = Map::new();
    out.insert("rows".into(), json!(keep));
    out.insert("had".into(), json!(had));
    out.insert("fits".into(), json!(fits));
    out.insert("never".into(), json!(never));
    out
}

/// An exact file read, not a sequential room delivery: it acknowledges its own [n] and moves no cursor.
pub fn exact_receipt(had: bool) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("rows".into(), json!([]));
    out.insert("had".into(), json!(had));
    out.insert("fits".into(), json!(false));
    out.insert("never".into(), json!(true));
    out.insert("exact".into(), json!(true));
    out
}

fn delivery_passes(settings: &Settings) -> usize {
    settings.int("chat.delivery_passes").max(0) as usize
}

/// `discharge`: deliver, to `seat`, the rows its read showed whole. -> the stderr lines. A commit that does not land raises
/// (never a silent success); [`delivered`] turns that into the sentence that says the rows stay owed.
pub fn discharge(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: Option<&str>,
    got: &Map<String, Value>,
    cut: Option<&str>,
) -> Result<Vec<String>> {
    let settings = store.settings();
    let mut notes = Vec::new();
    if got.get("exact").is_some_and(|v| truthy(Some(v))) {
        if !truthy(got.get("inbox")) {
            notes.push("[fleet chat] this export delivers only its exact row; no earlier row was shown, and no room cursor moved; `fleet chat read --deliver` shows earlier rows in room order".to_string());
        }
        return Ok(notes);
    }
    let had = got.get("had").is_some_and(|v| truthy(Some(v)));
    if session.filter(|s| !s.is_empty()).is_none() || !had {
        return Ok(notes);
    }
    if !holds_cursor(store, room, seat, session)
        || cursor::checked(store, room, seat, session, true)
            .0
            .is_none()
    {
        return Ok(notes);
    }
    let rows: Vec<Printed> = got
        .get("rows")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .map(|r| Printed {
                    index: r.get("i").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
                    id: r.get("id").and_then(|v| v.as_str()).map(str::to_string),
                    text: None,
                    partial: false,
                })
                .collect()
        })
        .unwrap_or_default();
    let fits = got.get("fits").is_some_and(|v| truthy(Some(v)));
    let never = got.get("never").is_some_and(|v| truthy(Some(v)));
    let marked = delegate_marked(&settings, store, session);
    if cut.is_some() || marked || rows.is_empty() {
        let mark_s = settings.int("chat.delegate_mark_s");
        let mut why: Vec<String> = Vec::new();
        if let Some(cut) = cut {
            why.push(cut.to_string());
        }
        if marked {
            why.push(MARKED.replace("%d", &(mark_s / 60).to_string()));
        }
        if rows.is_empty() {
            why.push("no printed row was shown whole".to_string());
        }
        let why = why.join("; ");
        if never {
            notes.push(std::format!(
                "[fleet chat] this read delivers nothing: {why}; no read shows a row over {kb} KiB or {lines} lines whole, so it stays owed to {seat}'s tool-boundary hook until `fleet chat ack <id>` clears it once you have handled it",
                kb = crate::render::FULL_BYTES / 1024,
                lines = crate::render::FULL_LINES
            ));
            return Ok(notes);
        }
        notes.push(std::format!(
            "[fleet chat] this read delivers nothing: {why}; its rows stay owed to {seat}'s tool-boundary hook, {delivers} them{fits_note}, and `fleet chat ack <id>` clears a row you already handled (`fleet chat read --deliver` asserts they reached you)",
            delivers = delivers(cut.is_some(), marked),
            fits_note = if fits { String::new() } else { fits_note() }
        ));
        return Ok(notes);
    }
    let shown = shown_tokens(store, room, &rows)?;
    touch_seen(store, seat);
    let mut at: Option<(Option<u64>, Option<u64>, u64)> = None;
    for _ in 0..delivery_passes(&settings) {
        let cur = cursor::checked(store, room, seat, session, false)
            .0
            .unwrap_or(Value::Null);
        let now = (
            int_field(&cur, "dev"),
            int_field(&cur, "ino"),
            int_field(&cur, "off").unwrap_or(0),
        );
        if shown.is_empty() || Some(now) == at {
            break;
        }
        at = Some(now);
        if !cross_shown(store, room, seat, session, &shown)? {
            break;
        }
    }
    Ok(notes)
}

pub fn fits_note() -> String {
    std::format!(
        " if it prints them whole in at most {} KiB and {} lines (`fleet chat read --id <id> --full` prints one row whole)",
        crate::render::FULL_BYTES / 1024,
        crate::render::FULL_LINES
    )
}

/// `touch_seen`: the presence beat, fleetd's own (the seat is the key it proved).
pub fn touch_seen(store: &ChatStore, seat: &str) {
    let path = store.state_path(SEEN_FAMILY, &std::format!(".seen.{}", seat_key(seat)));
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let mut opts = fs::OpenOptions::new();
    opts.create(true).write(true).truncate(false);
    let Ok(fh) = fleetd_infra::fs::open_no_follow(&path, &mut opts, true) else {
        return;
    };
    if fh.metadata().is_ok_and(|m| m.file_type().is_file()) {
        let _ = fh.set_modified(std::time::SystemTime::now());
    }
}

/// `consume`: consume only the unique retained exact target printed whole. Numeric legacy markers and UNKNOWN survive reads.
pub fn consume(store: &ChatStore, room: &str, shown: &[Printed], notes: &mut Vec<String>) {
    let mp = owner_marker_path(store, room);
    let unknown = mp.with_extension("owner-unread.unknown");
    let mark = owner_mark(store, room);
    let target = owner_target(mark.as_ref());
    let unknown_present = !matches!(
        fs::symlink_metadata(unknown),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    );
    if unknown_present || (mark.is_some() && target.is_none()) {
        notes.push(UNKNOWN_NOTICE.to_string());
    }
    let Some(target) = target else { return };
    let Some(pos) = crate::span_index::unique_pos_by_id(store, room, &target).unwrap_or(None) else {
        notes.push("fleet chat: owner-unread target identity unproven in current room; marker retained (no missing-ID discharge)".to_string());
        return;
    };
    if !shown
        .iter()
        .any(|p| p.index == pos && p.id.as_deref() == Some(target.as_str()))
    {
        return;
    }
    let _ = fs::remove_file(&mp);
}

/// The owner-unread marker's UNKNOWN notice (`_UNKNOWN_NOTICE`).
pub const UNKNOWN_NOTICE: &str = "fleet chat: owner-unread UNKNOWN retained: historical target/order is unproven; fresh exact targets remain readable, but reading or missing IDs cannot clear UNKNOWN (room lifecycle authority only)";

fn owner_marker_path(store: &ChatStore, room: &str) -> PathBuf {
    store
        .chat_dir
        .join(std::format!("{}.owner-unread", crate::store::slug(room)))
}

fn owner_mark(store: &ChatStore, room: &str) -> Option<Map<String, Value>> {
    let path = owner_marker_path(store, room);
    let bytes = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(Map::new()),
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(m)) => Some(m),
        _ => Some(Map::new()),
    }
}

fn owner_target(mark: Option<&Map<String, Value>>) -> Option<String> {
    let mark = mark?;
    if mark.get("version").and_then(|v| v.as_u64()) != Some(1) {
        return None;
    }
    let id = mark.get("id").and_then(|v| v.as_str())?;
    row_id_ok(id).then(|| id.to_string())
}

/// `delivered`: the second half of a seat's read. -> the op's answer notes. A discharge that raised leaves every row owed
/// and says so; it is never read as a delivery.
pub fn delivered(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: Option<&str>,
    got: &Map<String, Value>,
    cut: Option<&str>,
    whole_ids: &[String],
) -> Vec<String> {
    let mut notes = match discharge(store, room, seat, session, got, cut) {
        Ok(n) => n,
        Err(exc) => vec![format!(
            "[fleet chat] the rows this read printed stay owed (ChatError: {exc})"
        )],
    };
    let exact = got.get("exact").is_some_and(|v| truthy(Some(v)));
    if cut.is_none() && !exact {
        let shown: Vec<Printed> = got
            .get("rows")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .map(|r| Printed {
                        index: r.get("i").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
                        id: r.get("id").and_then(|v| v.as_str()).map(str::to_string),
                        text: None,
                        partial: false,
                    })
                    .collect()
            })
            .unwrap_or_default();
        consume(store, room, &shown, &mut notes);
    }
    if cut.is_none() {
        let settings = store.settings();
        if exact && !whole_ids.is_empty() && !delegate_marked(&settings, store, session) {
            record_deliveries(store, room, seat, session, whole_ids, "read");
        }
        if truthy(got.get("had")) && !delegate_marked(&settings, store, session) {
            let mut ids = whole_ids.to_vec();
            if !exact && !truthy(got.get("inbox")) {
                ids.extend(got.get("rows").and_then(Value::as_array).into_iter().flatten()
                    .filter_map(|r| r.get("id")?.as_str().map(str::to_owned)));
            }
            ids.sort_unstable();
            ids.dedup();
            if let Err(why) = record_whole(store, room, seat, &ids) {
                notes.push(format!("[fleet chat] whole-row receipts not saved: {why}; use an explicit reply or ack"));
            }
        }
        for rid in whole_ids {
            saw_whole(store, &settings, rid, seat, session);
        }
    }
    notes
}

/// The ack views: per room ack file, who acked each row and who withdrew, re-read when the file changes. Its entries are
/// the (seat, session) answers `chat.ack_view_max` counts: past it every view is dropped and read again ([`ack_view`]).
/// Each answer's sets are its room's ack records, which the room's own rotation bounds.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let mut out = census_in(ack_views(), &ACK_VIEW_MAX);
    out.push(
        fleetd_infra::heap::Reading::new(
            "chat.delivery.room_tails",
            "delivery.rs:TAILS",
            "TAIL_CACHE_MAX_BYTES",
        )
        .bound(TAIL_CACHE_MAX_ENTRIES)
        .bound_bytes(TAIL_CACHE_MAX_BYTES as u64)
        .read(room_tails(), |r, held| {
            r.entries(held.len()).bytes(held.heap_bytes() as u64)
        }),
    );
    out
}

fn census_in(views: &AckViews, max_slot: &std::sync::atomic::AtomicUsize) -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::HeapSize;
    let reading = fleetd_infra::heap::Reading::new("chat.delivery.ack_views", "delivery.rs:VIEWS", "chat.ack_view_max");
    let reading = match max_slot.load(std::sync::atomic::Ordering::Relaxed) {
        0 => reading,
        max => reading.bound(max),
    };
    vec![reading.read(views, |r, held| {
        // Each view's own sets are walked as samples past fleetd_infra::heap::SAMPLE; the views themselves are few (one a room).
        let bytes: usize = held
            .iter()
            .map(|(path, (_, acked, withdrawn))| path.heap_bytes() + acked.heap_bytes() + withdrawn.heap_bytes() + std::mem::size_of::<(PathBuf, crate::statkey::Stamp)>())
            .sum();
        r.entries(held.values().map(|v| v.2.len()).sum()).bytes(bytes as u64)
    })]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ------------------------------------------------------------------
    // duty-9 teeth: each one is proven by mutation before it is trusted.
    // ------------------------------------------------------------------

    fn scratch(label: &str) -> (std::path::PathBuf, ChatStore) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "fleetd-chat-tooth-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let store = ChatStore::new(root.join("chat"), root.join("global"));
        store.ensure_dirs().unwrap();
        (root, store)
    }

    #[test]
    fn a_row_naming_the_asks_task_in_its_room_ends_the_ask() {
        let (root, store) = scratch("same-task");
        fs::create_dir_all(&store.global_dir).unwrap();
        fs::write(store.global_dir.join("settings.json"), br#"{"chat.owner_names":["olive"]}"#).unwrap();
        let ts = fleetd_infra::time::epoch_ts_f64(crate::look::epoch_now() - 7200.0);
        let ask = |id: &str, from: &str, text: &str| json!({"id":id, "from":from, "text":format!("@bob [ACT] {text}"), "ts":ts});
        let mut owners = ask("eeeeeeeeeeee", "olive", "answer on task/7 in full");
        owners["origin"] = json!(crate::owneraway::OWNER_RAILS[0]);
        let asks = [ask("aaaaaaaaaaaa", "alice", "do task/7"), ask("bbbbbbbbbbbb", "alice", "do task/8"),
                    ask("cccccccccccc", "alice", "say when"), owners];
        let room = "work";
        fs::write(store.room_path(room), asks.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
        let ids: Vec<String> = asks.iter().map(|r| r["id"].as_str().unwrap().to_string()).collect();
        record_whole(&store, room, "bob", &ids).unwrap();
        crate::testkit::write_roster(&store, json!({"alice": {}, "bob": {}, "olive": {}}));
        let settings = store.settings();
        let view = crate::pending::Pending { store: &store, settings: &settings };
        let owed = |from: &str| {
            let mut ids: Vec<String> = view.owed_asks(from, crate::look::epoch_now()).into_iter().map(|i| i.id).collect();
            ids.sort();
            ids
        };
        assert_eq!(owed("alice"), ["aaaaaaaaaaaa", "bbbbbbbbbbbb", "cccccccccccc"], "control: all three are owed");
        assert_eq!(owed("olive"), ["eeeeeeeeeeee"], "control: the owner's ask is owed too");
        let post = |room: &str, id: &str, text: &str| {
            let now = fleetd_infra::time::epoch_ts_f64(crate::look::epoch_now());
            let mut row: crate::types::ChatRow = serde_json::from_value(json!({"id":id, "from":"bob", "text":text, "ts":now})).unwrap();
            store.append_row_locked(room, &mut row, false).unwrap();
        };
        post("elsewhere", "111111111111", "BEGIN task/8");
        post(room, "222222222222", "BEGIN task/7");
        assert_eq!(owed("alice"), ["bbbbbbbbbbbb", "cccccccccccc"], "only the ask that names task/7, answered in its room");
        assert_eq!(owed("olive"), ["eeeeeeeeeeee"], "the owner's row stays owed until answered in full");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn inbox_only_records_listed_bodies_and_never_publishes_private_ids() {
        let (root, store) = scratch("whole-inbox");
        let room = crate::store::dm_room("bob");
        let ts = fleetd_infra::time::epoch_ts_f64(crate::look::epoch_now() - 30.0);
        let ask = |id: &str, text: &str| json!({"from":"alice","dm":"bob","id":id,"text":text,"ts":ts});
        let a = ask("aaaaaaaaaaaa", "one");
        let b = ask("bbbbbbbbbbbb", "two");
        fs::write(store.room_path(&room), format!("{a}\n{b}\n")).unwrap();
        fs::create_dir_all(&store.global_dir).unwrap();
        fs::write(store.global_dir.join("settings.json"), br#"{"chat.inbox_rows":1}"#).unwrap();
        let settings = store.settings();
        let reader = crate::readop::Reader { store: &store, settings: &settings, seat: "bob", root: &store.global_dir };
        let result = crate::readop::read_op(&reader, json!({"dm":true}).as_object().unwrap(), false).unwrap();
        let r = &result["receipts"][0];
        let ids: Vec<String> = serde_json::from_value(r["whole_ids"].clone()).unwrap();
        assert_eq!(ids.len(), 1, "{result:?}");
        assert_eq!(r["receipt"]["rows"].as_array().unwrap().len(), 2);
        let shown = |row: Value| shown_answers(&store, &room, row.as_object().unwrap()).unwrap();
        let dm = json!({"from":"bob", "dm":"alice", "text":"noted"});
        let receipt = r["receipt"].as_object().unwrap();
        delivered(&store, &room, "bob", None, receipt, Some("pipe"), &ids);
        assert_eq!(shown(dm.clone()), json!([]));
        delivered(&store, &room, "bob", None, receipt, None, &ids);
        assert_eq!(shown(dm), json!(ids));
        assert_eq!(shown(json!({"from":"bob", "text":"@alice hello"})), json!([]));
        let _ = fs::remove_dir_all(root);
    }

    /// An inbox long enough that a harness shows only its head records only the bodies in that head, as a page read's
    /// receipt does: an ask listed past the head was never seen, so a later plain mention must leave it owed.
    #[test]
    fn inbox_past_the_harness_head_records_no_whole_rows() {
        let (root, store) = scratch("whole-inbox-head");
        let room = crate::store::dm_room("bob");
        let ts = fleetd_infra::time::epoch_ts_f64(crate::look::epoch_now() - 30.0);
        let n = 60usize;
        let ids: Vec<String> = (0..n).map(|i| format!("{i:02x}{}", "c".repeat(10))).collect();
        let log: String = ids.iter().enumerate()
            .map(|(i, id)| format!("{}\n", json!({"from":"alice","dm":"bob","id":id,"text":format!("ask {i} {}", "y".repeat(80)),"ts":ts})))
            .collect();
        fs::write(store.room_path(&room), log).unwrap();
        let settings = store.settings();
        let reader = crate::readop::Reader { store: &store, settings: &settings, seat: "bob", root: &store.global_dir };
        let result = crate::readop::read_op(&reader, json!({"dm":true, "last":n}).as_object().unwrap(), false).unwrap();
        let lines: Vec<&str> = result["lines"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        let seen = crate::render::whole(&lines.iter().map(|l| Some(*l)).collect::<Vec<_>>());
        assert!(seen > 0 && seen < lines.len(), "control: the inbox outgrows what a harness shows whole ({seen} of {})", lines.len());
        let head = lines[..seen].join("\n");
        let r = &result["receipts"][0];
        let whole: Vec<String> = serde_json::from_value(r["whole_ids"].clone()).unwrap();
        assert!(!whole.is_empty(), "control: the head lists whole asks: {result:?}");
        let unseen: Vec<&String> = whole.iter().filter(|id| !head.contains(&id[..8])).collect();
        assert!(unseen.is_empty(), "{} of {} whole ids were listed past the harness head: {unseen:?}", unseen.len(), whole.len());
        delivered(&store, &room, "bob", None, r["receipt"].as_object().unwrap(), None, &whole);
        let answered = shown_answers(&store, &room, json!({"from":"bob", "dm":"alice", "text":"noted"}).as_object().unwrap()).unwrap();
        let tail = ids.iter().find(|id| !head.contains(&id[..8])).unwrap();
        assert!(!answered.as_array().unwrap().iter().any(|v| v == tail.as_str()), "an ask past the head was settled: {answered}");
        let _ = fs::remove_dir_all(root);
    }

    /// Its unit is the (seat, session) answer: past it every view is dropped first, so a room's view holds one answer
    /// at a bound of 1, and the census names the key and counts answers.
    #[test]
    fn ack_view_answers_are_held_to_chat_ack_view_max() {
        let views = AckViews::default();
        let max_slot = std::sync::atomic::AtomicUsize::new(0);
        let (root, store) = scratch("ack-view-max");
        fs::create_dir_all(root.join("global")).unwrap();
        fs::write(root.join("global").join("settings.json"), br#"{"chat.ack_view_max": 1}"#).unwrap();
        let room = "ackmax";
        let path = store.ack_path(room);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"{\"row\":\"r1\",\"seat\":\"alice\",\"state\":\"done\"}\n{\"row\":\"r2\",\"seat\":\"bob\",\"state\":\"done\"}\n").unwrap();
        // A file changed inside the racy window is never kept (statkey::settled).
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        assert_eq!(ack_view_in(&views, &max_slot, &store, room, Some("alice"), &SessionKey::Every).0, BTreeSet::from(["r1".to_string()]));
        assert_eq!(ack_view_in(&views, &max_slot, &store, room, Some("bob"), &SessionKey::Every).0, BTreeSet::from(["r2".to_string()]));
        let answers = views.lock().unwrap().get(&path).map(|v| v.2.len());
        assert_eq!(answers, Some(1), "past chat.ack_view_max the kept answers are dropped before the next is kept");
        let reading = census_in(&views, &max_slot).into_iter().next().unwrap();
        assert_eq!(reading.bound_kind, "chat.ack_view_max");
        assert_eq!(reading.bound, Some(1), "{reading:?}");
        let _ = fs::remove_dir_all(&root);
    }

    /// TOOTH 1 (ROUND TRIP): a cursor row carrying a field this crate does not know survives a write it is not part of.
    #[test]
    fn tooth1_a_cursor_survives_an_unrelated_write_with_an_unknown_field() {
        let (root, store) = scratch("roundtrip");
        let room = "ops";
        let dev_ino = {
            fs::write(
                store.room_path(room),
                b"{\"id\":\"aaaaaaaa\",\"from\":\"a\",\"text\":\"x\"}\n",
            )
            .unwrap();
            use std::os::unix::fs::MetadataExt;
            let st = fs::metadata(store.room_path(room)).unwrap();
            (st.dev(), st.ino())
        };
        let mut written = crate::cursor::state(
            dev_ino.0,
            dev_ino.1,
            10,
            None,
            None,
            true,
            0,
            crate::cursor::Anchor::Start,
        );
        written.insert(
            "zz_unknown_from_a_newer_writer".into(),
            json!({"kept": [1, 2, 3]}),
        );
        {
            let _held = crate::cursor::moving(&store, room, "bob", None).unwrap();
            crate::cursor::commit(&store, room, "bob", None, Some(written.clone()), None).unwrap();
        }
        // An unrelated write to a DIFFERENT cursor of the same room must not disturb bob's.
        {
            let _held = crate::cursor::moving(&store, room, "carol", None).unwrap();
            let other = crate::cursor::state(
                dev_ino.0,
                dev_ino.1,
                0,
                None,
                None,
                false,
                0,
                crate::cursor::Anchor::Start,
            );
            crate::cursor::commit(&store, room, "carol", None, Some(other), None).unwrap();
        }
        let (got, fault) = crate::cursor::checked(&store, room, "bob", None, false);
        assert!(fault.is_none());
        let got = got.expect("bob's cursor is still there");
        assert_eq!(
            got.get("zz_unknown_from_a_newer_writer"),
            Some(&json!({"kept": [1, 2, 3]})),
            "the field this crate does not model survives a write it is not part of"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// TOOTH 2 (FAIL CLOSED): the write seam a delivery pass rests on (`cursor::commit`) returns an ERROR when its target
    /// cannot be published, never a success. The cursor directory is replaced by a regular FILE, so no image can land.
    #[test]
    fn tooth2_an_unwritable_cursor_is_an_error_never_success() {
        let (root, store) = scratch("failclosed");
        let room = "ops";
        fs::write(
            store.room_path(room),
            b"{\"id\":\"aaaaaaaa\",\"from\":\"a\",\"text\":\"x\"}\n",
        )
        .unwrap();
        let _held = crate::cursor::moving(&store, room, "bob", None)
            .expect("the lock dir is not the cursor dir");
        // Now make the cursor directory impossible to write into: it is a regular file.
        let dir = crate::cursor::cursor_dir(&store);
        let _ = fs::remove_dir_all(&dir);
        fs::write(&dir, b"not a directory").unwrap();
        let row = crate::cursor::state(1, 2, 2, None, None, true, 0, crate::cursor::Anchor::Start);
        let outcome = crate::cursor::commit(&store, room, "bob", None, Some(row), None);
        assert!(
            outcome.is_err(),
            "an unwritable cursor target returns an error, never success: {outcome:?}"
        );
        drop(_held);
        let _ = fs::remove_dir_all(&root);
    }

    /// TOOTH 4 (CURSOR COMPARISON boundary): a row reaches the seat only when its END is strictly PAST the wake cursor
    /// (`end as i64 > woke`). Exactly at the cursor is not reached, one byte past is, one before is not: the `>` that must
    /// never be `>=`.
    #[test]
    fn tooth4_cursor_comparison_boundary() {
        let (root, store) = scratch("cmp");
        let scope = crate::delivery::seat_scope(&store, "bob");
        let settings = store.settings();
        // Wake cursor stands at offset 100 of file (7, 11); fresh=false keeps it trusted.
        let wake = json!({"dev": 7, "ino": 11, "off": 100});
        let mk = || {
            Reaching::new(
                7,
                11,
                &wake,
                "bob",
                "ops",
                &settings,
                &scope,
                BTreeSet::new(),
                true,
                false,
                false,
                None,
                true,
            )
        };
        let row = json!({"id": "abcd0001", "from": "alice", "text": "x"})
            .as_object()
            .cloned()
            .unwrap();
        // admitted=true bypasses deliverable(), so `reaches` is exactly the end-vs-woke comparison.
        assert!(
            !mk().reaches(Some(&row), 90, 100),
            "a row ending EXACTLY at the cursor is not reached (`>` not `>=`)"
        );
        assert!(
            mk().reaches(Some(&row), 100, 101),
            "a row ending one past the cursor is reached"
        );
        assert!(
            !mk().reaches(Some(&row), 80, 99),
            "a row ending before the cursor is not reached"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_row_key_is_its_id_or_its_canonical_digest() {
        let with_id = json!({"id": "abcd1234", "from": "a"})
            .as_object()
            .cloned()
            .unwrap();
        assert_eq!(row_key(&with_id), "abcd1234");
        let bare = json!({"from": "a", "text": "x"})
            .as_object()
            .cloned()
            .unwrap();
        let key = row_key(&bare);
        assert!(key.starts_with('@') && key.len() == 13, "{key}");
        assert_eq!(key, row_key(&bare), "a function of the row alone");
    }

    #[test]
    fn the_never_whole_sentence_needs_a_first_row_no_read_shows() {
        let none: Vec<Printed> = Vec::new();
        let got = receipt(&none);
        assert_eq!(
            got.get("never").and_then(Value::as_bool),
            Some(false),
            "an empty read owes nothing"
        );
        let big = "x".repeat(20_000); // over FULL_BYTES and HEAD_BYTES, so even the greedy whole() reads none of it
        let one = vec![Printed {
            index: 0,
            id: Some("abcd1234".into()),
            text: Some(big),
            partial: false,
        }];
        let got = receipt(&one);
        assert_eq!(got.get("had").and_then(Value::as_bool), Some(true));
        assert_eq!(
            got.get("never").and_then(Value::as_bool),
            Some(true),
            "a first row no read shows whole"
        );
    }

    #[test]
    fn only_the_newest_capacity_mode_row_is_owed() {
        let mk = |text: &str| {
            json!({"from": "capacity", "text": text})
                .as_object()
                .cloned()
                .unwrap()
        };
        let rows = vec![
            (Some(mk("[capacity mode hot] first")), 0, 10),
            (Some(mk("hello")), 10, 20),
            (Some(mk("[capacity mode hot] second")), 20, 30),
            (Some(mk("[capacity mode cold]")), 30, 40),
        ];
        let kept = superseded_out(rows);
        let texts: Vec<&str> = kept
            .iter()
            .filter_map(|(r, _, _)| {
                r.as_ref()
                    .and_then(|m| m.get("text"))
                    .and_then(Value::as_str)
            })
            .collect();
        assert_eq!(
            texts,
            vec![
                "hello",
                "[capacity mode hot] second",
                "[capacity mode cold]"
            ],
            "the first hot row is superseded by the second; the other head and the plain row stay"
        );
    }

    #[test]
    fn record_whole_tracks_mid_sentence_mention_of_seat() {
        let (root, store) = scratch("whole-mid-sentence");
        let room = "ops";
        let ts = fleetd_infra::time::epoch_ts_f64(crate::look::epoch_now() - 30.0);
        let ask = json!({"from":"alice","id":"aaaaaaaaaaaa","text":"hey @bob please check this","ts":ts});
        fs::write(store.room_path(room), format!("{ask}\n")).unwrap();
        record_whole(&store, room, "bob", &["aaaaaaaaaaaa".to_string()]).unwrap();
        let reply = json!({"from":"bob","text":"@alice checked"});
        assert_eq!(
            shown_answers(&store, room, reply.as_object().unwrap()).unwrap(),
            json!(["aaaaaaaaaaaa"]),
            "mid-sentence mention of a real seat delivered whole must settle on reply"
        );
        let _ = fs::remove_dir_all(root);
    }
}

#[cfg(all(test, unix))]
mod fail_open_wave7_tests {
    use super::*;

    #[test]
    fn fail_open_wave7_delivery_refuses_symlinks() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-deliv-w7-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = ChatStore::new(dir.join("chat"), dir.join("global"));
        store.ensure_dirs().unwrap();

        let out_room = dir.join("out_room.jsonl");
        fs::write(&out_room, "{\"id\":\"abcdef012345\",\"from\":\"a\",\"text\":\"hi\"}\n").unwrap();
        std::os::unix::fs::symlink(&out_room, store.room_path("room")).unwrap();

        let r_win = window(&store, "room", &json!({}), None);
        let printed = vec![Printed { index: 0, id: Some("abcdef012345".into()), text: None, partial: false }];
        let r_tok = shown_tokens(&store, "room", &printed);

        let out_mark = dir.join("out_mark");
        fs::write(&out_mark, r#"{"version":1,"id":"abcdef012345"}"#).unwrap();
        std::os::unix::fs::symlink(&out_mark, owner_marker_path(&store, "room")).unwrap();
        let mark = owner_mark(&store, "room");
        let target = owner_target(mark.as_ref());

        let seen_dir = store.state_family_dir(SEEN_FAMILY);
        fs::create_dir_all(&seen_dir).unwrap();
        let dangling_target = dir.join("should_not_create");
        std::os::unix::fs::symlink(&dangling_target, store.state_path(SEEN_FAMILY, &std::format!(".seen.{}", seat_key("alice")))).unwrap();
        touch_seen(&store, "alice");
        let created_outside = dangling_target.exists();

        let _ = fs::remove_dir_all(&dir);
        assert!(r_win.is_err(), "window must refuse symlink room log: {r_win:?}");
        assert!(r_tok.as_ref().is_ok_and(|s| s.is_empty()), "shown_tokens must not trust symlink room log: {r_tok:?}");
        assert!(target.is_none(), "owner_mark must refuse symlink marker: {mark:?}");
        assert!(!created_outside, "touch_seen must not follow dangling symlink");
    }
}
