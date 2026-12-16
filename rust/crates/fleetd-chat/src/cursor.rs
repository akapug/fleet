//! Delivery cursors (gen3 `fleetd/chatread/cursor.py`): one file per `(room, seat, session)`, a versioned row that
//! names the offset it stands after, and a room journal that commits a set of cursor images durably.
//!
//! The name is `<roomslug>.cursor.<seatkey>[.<sid8>]`, and the wake cursor beside it is the same name behind
//! `.beacon-`. A row is carried as a JSON object end to end, never through a typed struct, so a field this crate does
//! not know (an older or newer writer's) survives a write it is not part of: the round trip the port's teeth pin.
//!
//! Durability is gen3's: [`commit`] writes a journal (`v:3` `{tx,state,paths,before,after}`) into the cursor directory,
//! publishes every after-image by temp+fsync+rename, appends the `committed` outcome witness to the journal's own
//! inode, then (optionally) runs the install a rotation hangs on the same transaction. A failure restores the
//! before-images and [`commit`] raises: an unwritable cursor is an error, never a success.
//!
//! Locks are gen3's order and are NOT reentrant: topology, each room, each seat estate, each room's transaction. A
//! caller takes one of the closure guards ([`moving`], [`minting`], or [`closure`]) and writes inside it; [`commit`]
//! refuses a write no guard holds, because two passes that both believe they own a cursor is exactly how one loses a row.

use crate::error::{ChatError, Result};
use crate::store::{seat_key, slug, ChatStore, LOCK_FAMILY};
use fleetd_infra::fs::LockGuard;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// `.cursor.`, the mark between a room's slug and its seat key (gen3 `_CURSOR_MARK`).
pub const CURSOR_MARK: &str = ".cursor.";
/// `.beacon-`, the wake cursor's prefix (gen3 `_BEACON_PREFIX`).
pub const BEACON_PREFIX: &str = ".beacon-";
/// The cursor row's version, whose `row`/`at` pair a reader trusts (gen3 `CURSOR_VERSION`).
pub const CURSOR_VERSION: u64 = 2;
/// The journal's version (gen3 `_prepare_cursor_txn` writes `v: 3`).
pub const JOURNAL_VERSION: u64 = 3;
/// The old lock census's bound: a journal naming more paths is not a journal (gen3 `_CLOSURE_BOUND`).
pub const CLOSURE_BOUND: usize = 4096;

const TXN_PREFIX: &str = ".cursor-txn-room.";
const TXN_SUFFIX: &str = ".json";
const TOPOLOGY_LOCK: &str = ".cursor-topology.lock";

/// The session's cursor-key token: filename-safe, 8 chars, `None` for no session (gen3 `_sid8`).
pub fn sid8(session: Option<&str>) -> Option<String> {
    session.filter(|s| !s.is_empty()).map(|s| slug(s).chars().take(8).collect())
}

/// The cursor directory (`<chat>/state/cursor`).
pub fn cursor_dir(store: &ChatStore) -> PathBuf {
    store.state_family_dir("cursor")
}

/// `(room, seat, session, beacon)` -> the cursor file (gen3 `_cursor_path`).
pub fn cursor_path(store: &ChatStore, room: &str, seat: &str, session: Option<&str>, beacon: bool) -> PathBuf {
    let mut name = format!("{}{CURSOR_MARK}{}", slug(room), seat_key(seat));
    if let Some(sid) = sid8(session) {
        name.push('.');
        name.push_str(&sid);
    }
    cursor_dir(store).join(if beacon { format!("{BEACON_PREFIX}{name}") } else { name })
}

/// A cursor file's name as its parts (gen3 `parse_cursor_path`); `None` for anything else, `.lock` files included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorName {
    pub room: String,
    pub seat_key: String,
    pub session_key: Option<String>,
    pub beacon: bool,
    pub path: PathBuf,
}

pub fn parse_cursor_path(path: &Path) -> Option<CursorName> {
    let name = path.file_name()?.to_str()?;
    if name.ends_with(".lock") || name.ends_with(".tmp") {
        return None;
    }
    let (beacon, name) = name.strip_prefix(BEACON_PREFIX).map_or((false, name), |s| (true, s));
    let (room, rest) = name.split_once(CURSOR_MARK)?;
    if room.is_empty() || rest.is_empty() {
        return None;
    }
    let (seat_key, session_key) = match rest.split_once('.') {
        Some((k, s)) if !k.is_empty() && !s.is_empty() => (k, Some(s.to_string())),
        Some(_) => return None,
        None => (rest, None),
    };
    Some(CursorName {
        room: room.to_string(),
        seat_key: seat_key.to_string(),
        session_key,
        beacon,
        path: path.to_path_buf(),
    })
}

/// The fault a cursor read can carry (gen3 `_Fault`): kind, where, reason. Only a PROVEN missing file permits a
/// caller's fallback; anything else is an explicit fault and is reported, never silently replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub kind: &'static str,
    pub where_: String,
    pub reason: String,
}

fn reason_of(err: &std::io::Error) -> &'static str {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        return "denied";
    }
    match err.raw_os_error() {
        Some(20 | 21) => "not-a-file", // ENOTDIR / EISDIR
        _ => "unreadable",
    }
}

#[path = "cursor_cache.rs"]
mod cursor_cache;
use cursor_cache::CachedCursor;

const CURSOR_MEMO_MAX: usize = 4096;
const CURSOR_MEMO_MAX_BYTES: usize = 2 << 20;
type MemoStamp = crate::statkey::Stamp;

/// `(stamp, cached cursor, lru seq, write-through)`: a `wt` entry was placed by this process's own durable write, so it is
/// served even inside the racy window (gen3 9201abecc6a0); every other entry is served only at a settled stamp.
type MemoEntry = (MemoStamp, CachedCursor, u64, bool);

#[derive(Default)]
struct CursorMemo {
    entries: HashMap<Arc<Path>, MemoEntry>,
    order: BTreeMap<u64, Arc<Path>>,
    seq: u64,
    bytes: usize,
}

impl CursorMemo {
    fn cost(path: &Path, cached: &CachedCursor) -> usize { path.as_os_str().len().saturating_add(cached.heap_bytes()) }

    fn get(&mut self, path: &Path, stamp: MemoStamp, settled: bool) -> Option<CachedCursor> {
        let entry = self.entries.get_mut(path)?;
        if entry.0 != stamp || !(entry.3 || settled) { return None; }
        let old = entry.2;
        self.seq = self.seq.wrapping_add(1);
        entry.2 = self.seq;
        if let Some(k) = self.order.remove(&old) { self.order.insert(self.seq, k); }
        Some(entry.1.clone())
    }

    fn insert(&mut self, path: &Path, stamp: MemoStamp, cached: CachedCursor, wt: bool) {
        self.remove(path);
        let cost = Self::cost(path, &cached);
        if cost > CURSOR_MEMO_MAX_BYTES { return; }
        while self.entries.len() >= CURSOR_MEMO_MAX || self.bytes.saturating_add(cost) > CURSOR_MEMO_MAX_BYTES {
            let Some((_, oldest)) = self.order.pop_first() else { break; };
            if let Some((_, old_cached, _, _)) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(Self::cost(&oldest, &old_cached));
            }
        }
        let key: Arc<Path> = Arc::from(path);
        self.seq = self.seq.wrapping_add(1);
        self.bytes = self.bytes.saturating_add(cost);
        self.order.insert(self.seq, Arc::clone(&key));
        self.entries.insert(key, (stamp, cached, self.seq, wt));
    }

    fn remove(&mut self, path: &Path) {
        if let Some((_, old_cached, old_seq, _)) = self.entries.remove(path) {
            self.order.remove(&old_seq);
            self.bytes = self.bytes.saturating_sub(Self::cost(path, &old_cached));
        }
    }
}

type Memo = Mutex<CursorMemo>;

fn memo() -> &'static Memo {
    static MEMO: OnceLock<Memo> = OnceLock::new();
    MEMO.get_or_init(Default::default)
}

fn read_through_memo_in(target: &Memo, path: &Path) -> std::io::Result<Value> {
    // Fail-closed by design (cursor_fail_closed.rs): a cursor file that is a link is a fault, never
    // followed — cursor state is per-seat and a link there is suspect, unlike gen3's shared front files.
    let st = fs::symlink_metadata(path)?;
    if !st.file_type().is_file() {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    }
    let stamp = crate::statkey::stamp_of(&st);
    let settled = crate::statkey::is_settled(stamp);
    let invalid = |e| std::io::Error::new(std::io::ErrorKind::InvalidData, e);
    if let Ok(mut held) = target.lock() {
        if let Some(cached) = held.get(path, stamp, settled) {
            drop(held);
            return cached.to_value();
        }
    }
    let bytes = fleetd_infra::fs::read_regular(path)?;
    let row: Value = serde_json::from_slice(&bytes).map_err(invalid)?;
    if settled {
        let cached = CachedCursor::from_value(&row)?;
        if let Ok(mut held) = target.lock() { held.insert(path, stamp, cached, false); }
    }
    Ok(row)
}

/// The parsed file through a racy-clean stat memo keyed on `(dev, ino, size, mtime_ns, ctime_ns)` (gen3 9201abecc6a0).
/// Raises what opening it raises.
fn read_through_memo(path: &Path) -> std::io::Result<Value> {
    read_through_memo_in(memo(), path)
}

/// Read a cursor JSON object through the stat-validated memo (used by `wake::furthest`).
pub(crate) fn read_cached_object(path: &Path) -> Option<Map<String, Value>> {
    if let Ok(Value::Object(map)) = read_through_memo(path) { Some(map) } else { None }
}

fn forget_in(target: &Memo, path: &Path) {
    if let Ok(mut held) = target.lock() { held.remove(path); }
}

fn forget(path: &Path) {
    forget_in(memo(), path);
}

/// `(cursor, fault)`: present, proven-missing, or an explicit fault (gen3 `_cursor_checked`).
pub fn checked(store: &ChatStore, room: &str, seat: &str, session: Option<&str>, beacon: bool) -> (Option<Value>, Option<Fault>) {
    let path = cursor_path(store, room, seat, session, beacon);
    let reason = match read_through_memo(&path) {
        Ok(row) if row.as_object().is_some_and(|m| m.get("off").is_some_and(Value::is_i64)) => return (Some(row), None),
        Ok(_) => "malformed",
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (None, None),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => "undecodable",
        Err(e) => reason_of(&e),
    };
    (None, Some(Fault { kind: "cursor", where_: path.display().to_string(), reason: reason.into() }))
}

/// The anchor a new cursor row names: no row written, a key the reader trusts, or an unknown one (gen3's `row_known`).
#[derive(Debug, Clone, Copy)]
pub enum Anchor<'a> {
    /// `row: null`: the room's start, anchored.
    Start,
    /// `row: <key>`: the row the offset stands after.
    Key(&'a str),
    /// No anchor written at all.
    Unknown,
}

/// A cursor row (gen3 `state`). The anchor is trusted only beside the `[dev, ino, off]` it is written with, so a
/// rotation can re-seek it by key.
#[allow(clippy::too_many_arguments)] // gen3 state() takes the whole row: one cursor row needs every field
pub fn state(
    dev: u64, ino: u64, off: u64, rid: Option<&str>,
    ct: Option<i64>, active: bool, base: u64, anchor: Anchor<'_>,
) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("dev".into(), json!(dev));
    out.insert("ino".into(), json!(ino));
    out.insert("off".into(), json!(off));
    out.insert("rid".into(), json!(rid));
    out.insert("active".into(), json!(active));
    out.insert("base".into(), json!(base));
    if let Some(ct) = ct {
        out.insert("ct".into(), json!(ct));
    }
    let row = match anchor {
        Anchor::Unknown => return out,
        Anchor::Start => Value::Null,
        Anchor::Key(key) => json!(key),
    };
    out.insert("v".into(), json!(CURSOR_VERSION));
    out.insert("row".into(), row);
    out.insert("at".into(), json!([dev, ino, off]));
    out
}

/// `(true, key)` when the cursor names the row its offset stands after (`None`: the room's start), else `(false, None)`
/// (gen3 `cursor_row`). The key is trusted only beside the offset it was written with.
pub fn cursor_row(cur: &Value) -> (bool, Option<String>) {
    let Some(map) = cur.as_object() else { return (false, None) };
    let at_matches = map.get("at") == Some(&json!([map.get("dev"), map.get("ino"), map.get("off")]));
    if !fleetd_infra::json::py_eq_int(map.get("v"), CURSOR_VERSION as i64) || !at_matches {
        return (false, None);
    }
    match map.get("row") {
        Some(Value::Null) => (true, None),
        Some(Value::String(s)) => (true, Some(s.clone())),
        _ => (false, None),
    }
}

/// Is the file at the cursor's `(dev, ino)`, at exactly the cursor's offset, a DIFFERENT file from the one it finished?
/// A freed inode comes back on ext4, so the change time is the second signal (gen3 `_replaced_in_place`).
pub fn replaced_in_place(meta: &fs::Metadata, cur: &Value) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(ct) = cur.get("ct").and_then(Value::as_i64) else { return false };
    let (Some(dev), Some(ino), Some(off)) = position(cur) else { return false };
    meta.size() == off && (meta.dev(), meta.ino()) == (dev, ino) && meta.ctime() * 1_000_000_000 + meta.ctime_nsec() != ct
}

/// THE MONOTONIC RULE (gen3 bb7f9ce222ea): a head never moves back on the file it names.
pub fn behind(old: (Option<u64>, Option<u64>, Option<u64>), new: (Option<u64>, Option<u64>, Option<u64>)) -> bool {
    old.0.is_some() && old.1.is_some() && (old.0, old.1) == (new.0, new.1) && new.2.unwrap_or(0) < old.2.unwrap_or(0)
}

pub(crate) fn position(cur: &Value) -> (Option<u64>, Option<u64>, Option<u64>) {
    (cur.get("dev").and_then(Value::as_u64), cur.get("ino").and_then(Value::as_u64), cur.get("off").and_then(Value::as_u64))
}

/// The occurrence token of one physical row (gen3 delivery.py `occurrence`).
pub fn occurrence(dev: u64, ino: u64, start: u64) -> String {
    format!("{dev}:{ino}:{start}")
}

/// `(dev, ino, start)` from an occurrence token, `None` when it does not parse (gen3 `_occurrence_parts`).
pub fn occurrence_parts(token: &str) -> Option<(u64, u64, u64)> {
    let mut it = token.splitn(3, ':');
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

// ---------------------------------------------------------------------------
// the journal: one room's transaction, its outcome witnesses, and recovery
// ---------------------------------------------------------------------------

fn txn_pointer(store: &ChatStore, room: &str) -> PathBuf {
    cursor_dir(store).join(format!("{TXN_PREFIX}{}{TXN_SUFFIX}", slug(room)))
}

/// Whether each room journal read at a settled stamp held a prepared transaction: the census asks [journal_epoch] twice
/// per cursor pair and twice per pair per (seat, session, room), so the beacon pass read and parsed every room's journal
/// about four times a seat-session (12-12 live hub: 3716 opens, 29452 reads, 5.6 MB a 300 s pass). A journal that stands
/// at the settled stamp it was read at is the same bytes, so it is parsed once (statkey's racy-clean rule).
fn journal_held() -> &'static crate::statkey::StatCache<bool> {
    static HELD: OnceLock<crate::statkey::StatCache<bool>> = OnceLock::new();
    HELD.get_or_init(Default::default)
}

#[cfg(test)]
thread_local! {
    /// The room journals this thread read from disk: the census's per-seat IO tooth counts it.
    pub(crate) static JOURNAL_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The room journal's epoch for a consistent read of a cursor pair (gen3 `Backlog._epoch`): the journal file's
/// `(dev, ino, size, mtime_ns)` (null when absent). A prepared transaction is not a coherent pair, so it is an error, and
/// so is a journal that moved while it was read or will not parse. A journal standing at a settled stamp it was already
/// read at is answered from [journal_held], one stat and no read.
pub(crate) fn journal_epoch(store: &ChatStore, room: &str) -> std::result::Result<Value, String> {
    use std::os::unix::fs::MetadataExt;
    let path = txn_pointer(store, room);
    let stat = || match fs::symlink_metadata(&path) {
        Ok(st) if !st.file_type().is_file() => Err("cursor transaction storage is unreadable".to_owned()),
        Ok(st) => Ok(Some(st)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    };
    let epoch = |st: &Option<fs::Metadata>| {
        st.as_ref().map_or(Value::Null, |st| json!([st.dev(), st.ino(), st.size(), st.mtime() * 1_000_000_000 + st.mtime_nsec()]))
    };
    let Some(st) = stat()? else { return Ok(Value::Null) };
    let before = epoch(&Some(st.clone()));
    let stamp = crate::statkey::stamp_of(&st);
    let settled = crate::statkey::is_settled(stamp);
    let prepared = match journal_held().get(&path, stamp, settled) {
        Some(prepared) => prepared,
        None => {
            #[cfg(test)]
            JOURNAL_READS.with(|n| n.set(n.get() + 1));
            let row = journal(&path).map_err(|e| e.to_string())?;
            let prepared = row.as_ref().and_then(|(r, _)| r.get("state")).and_then(Value::as_str) == Some("prepared");
            let after = stat()?;
            if epoch(&after) != before {
                return Err("cursor journal moved during census".to_owned());
            }
            if settled && after.as_ref().is_some_and(|a| crate::statkey::stamp_of(a) == stamp) {
                journal_held().put_settled(path.clone(), stamp, prepared);
            }
            prepared
        }
    };
    if prepared {
        return Err("cursor transaction is prepared".to_owned());
    }
    Ok(before)
}

fn storage_err(msg: &str) -> ChatError {
    ChatError::UnknownStorage(msg.into())
}

/// Write `bytes` beside `target` and rename it over, fsynced (gen3 `_durable_text`). Returns the written temp inode.
fn durable_text(target: &Path, bytes: &[u8]) -> Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let dir = target.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let rand = fleetd_infra::crypto::random_bytes::<12>().map_err(ChatError::Io)?;
    let tmp = dir.join(format!(".fleet-cursor-{}", fleetd_infra::crypto::hex_encode(&rand)));
    let wrote = (|| -> std::io::Result<u64> {
        let mut fh = fleetd_infra::fs::open_no_follow(&tmp, fs::OpenOptions::new().create_new(true).write(true), false)?;
        fh.write_all(bytes)?;
        fh.sync_all()?;
        let ino = fh.metadata()?.ino();
        fs::rename(&tmp, target)?;
        Ok(ino)
    })();
    let ino = match wrote {
        Ok(ino) => ino,
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            return Err(ChatError::Io(e));
        }
    };
    if fleetd_infra::fs::sync_dir(dir).is_err() {
        return Err(storage_err("cursor directory fsync failed"));
    }
    forget(target);
    Ok(ino)
}

fn durable_json(target: &Path, row: &Value) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let mut bytes = serde_json::to_vec(row)?;
    bytes.push(b'\n');
    let ino = durable_text(target, &bytes)?;
    // Write-through (gen3 9201abecc6a0): the file this process just renamed is served from the memo even inside the
    // racy window, once its post-rename stat proves it is still the inode and length we wrote.
    if let Ok(st) = fs::symlink_metadata(target) {
        if st.file_type().is_file() && st.ino() == ino && st.size() == bytes.len() as u64 {
            let stamp = crate::statkey::stamp_of(&st);
            if let Ok(cached) = CachedCursor::from_value(row) {
                if let Ok(mut held) = memo().lock() {
                    held.insert(target, stamp, cached, true);
                }
            }
        }
    }
    Ok(())
}

const TXN_MEMO_MAX: usize = 512;

#[derive(Default)]
struct TxnSettledMemo {
    entries: HashMap<Arc<Path>, (MemoStamp, u64, bool)>,
    order: BTreeMap<u64, Arc<Path>>,
    seq: u64,
    bytes: usize,
}

impl TxnSettledMemo {
    fn get(&mut self, path: &Path, stamp: MemoStamp, settled: bool) -> bool {
        let Some(entry) = self.entries.get_mut(path) else { return false };
        if entry.0 != stamp || !(entry.2 || settled) {
            return false;
        }
        let old = entry.1;
        self.seq = self.seq.wrapping_add(1);
        entry.1 = self.seq;
        if let Some(k) = self.order.remove(&old) {
            self.order.insert(self.seq, k);
        }
        true
    }

    fn insert(&mut self, path: &Path, stamp: MemoStamp, wt: bool) {
        self.remove(path);
        while self.entries.len() >= TXN_MEMO_MAX {
            let Some((_, oldest)) = self.order.pop_first() else { break };
            if self.entries.remove(&oldest).is_some() {
                self.bytes = self.bytes.saturating_sub(oldest.as_os_str().len());
            }
        }
        let key: Arc<Path> = Arc::from(path);
        self.seq = self.seq.wrapping_add(1);
        self.bytes = self.bytes.saturating_add(key.as_os_str().len());
        self.order.insert(self.seq, Arc::clone(&key));
        self.entries.insert(key, (stamp, self.seq, wt));
    }

    fn remove(&mut self, path: &Path) {
        if let Some((_, old_seq, _)) = self.entries.remove(path) {
            self.order.remove(&old_seq);
            self.bytes = self.bytes.saturating_sub(path.as_os_str().len());
        }
    }
}

static TXN_SETTLED_MEMO: OnceLock<Mutex<TxnSettledMemo>> = OnceLock::new();

fn txn_memo() -> &'static Mutex<TxnSettledMemo> {
    TXN_SETTLED_MEMO.get_or_init(Default::default)
}

fn forget_txn(path: &Path) {
    if let Ok(mut held) = txn_memo().lock() {
        held.remove(path);
    }
}

/// The room's journal with its outcome marks applied and the opened inode's stat stamp;
/// `None` when there is none. An unreadable or malformed journal is an `UnknownStorage` error,
/// never absence (gen3 `_cursor_journal`).
fn journal(path: &Path) -> Result<Option<(Value, MemoStamp)>> {
    let (raw, _, meta) = match fleetd_infra::fs::read_no_follow_meta(path, u64::MAX, false) {
        Ok(got) => got,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(storage_err("cursor transaction storage is unreadable")),
    };
    let stamp = crate::statkey::stamp_of(&meta);
    let text = String::from_utf8(raw).map_err(|_| storage_err("cursor transaction storage is unreadable"))?;
    // Gen3's rule: every piece but a final UNTERMINATED one is a complete line; a torn tail is ignored, a blank
    // interior line is malformed (it parses as no record), and no complete line at all is malformed.
    let mut complete: Vec<&str> = text.split('\n').collect();
    complete.pop();
    let Some((&first, rest)) = complete.split_first() else {
        return Err(storage_err("cursor transaction journal is malformed"));
    };
    let Value::Object(mut map) = serde_json::from_str::<Value>(first)
        .map_err(|_| storage_err("cursor transaction journal is malformed"))?
    else {
        return Err(storage_err("cursor transaction journal is malformed"));
    };
    for &line in rest {
        if line.is_empty() {
            return Err(storage_err("cursor transaction journal is malformed"));
        }
        let mark: Value = serde_json::from_str(line)
            .map_err(|_| storage_err("cursor outcome witness is malformed"))?;
        let ok = mark.get("tx") == map.get("tx")
            && mark.get("state").and_then(Value::as_str).is_some_and(|s| matches!(s, "prepared" | "committed" | "rolledback"));
        if !ok {
            return Err(storage_err("cursor outcome witness is malformed"));
        }
        map.insert("state".into(), mark["state"].clone());
    }
    Ok(Some((Value::Object(map), stamp)))
}

struct Txn {
    journal_path: PathBuf,
    row: Value,
    paths: Vec<PathBuf>,
}

/// `(journal path, row, the paths it names)` while a transaction is prepared, else `None` (gen3 `_cursor_txn`).
/// Terminal (`committed`/`rolledback`) journals whose inode stamp is settled (or write-through from this process)
/// short-circuit on stat without re-opening or re-parsing; `prepared` journals are never cached.
fn txn(store: &ChatStore, path: &Path) -> Result<Option<Txn>> {
    let Some(parsed) = parse_cursor_path(path) else {
        return Err(storage_err("cursor transaction path is malformed"));
    };
    let journal_path = txn_pointer(store, &parsed.room);
    match fs::symlink_metadata(&journal_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Ok(st) if st.file_type().is_file() => {
            let stamp = crate::statkey::stamp_of(&st);
            let settled = crate::statkey::is_settled(stamp);
            if let Ok(mut held) = txn_memo().lock() {
                if held.get(&journal_path, stamp, settled) {
                    return Ok(None);
                }
            }
        }
        _ => {}
    }
    let Some((row, stamp)) = journal(&journal_path)? else { return Ok(None) };
    match row.get("state").and_then(Value::as_str).unwrap_or("") {
        "prepared" => {
            forget_txn(&journal_path);
        }
        "committed" | "rolledback" => {
            if crate::statkey::is_settled(stamp) {
                if let Ok(mut held) = txn_memo().lock() {
                    held.insert(&journal_path, stamp, false);
                }
            }
            return Ok(None);
        }
        _ => return Err(storage_err("cursor transaction journal is malformed")),
    }
    let (Some(names), Some(before), Some(after)) = (
        row.get("paths").and_then(Value::as_array),
        row.get("before").and_then(Value::as_object),
        row.get("after").and_then(Value::as_object),
    ) else {
        return Err(storage_err("cursor transaction images are malformed"));
    };
    let mut seen = BTreeSet::new();
    if names.iter().any(|n| n.as_str().is_none_or(|s| !seen.insert(s))) {
        return Err(storage_err("cursor transaction images are malformed"));
    }
    let mut paths = Vec::with_capacity(names.len());
    for name in names {
        let name = name.as_str().unwrap_or_default();
        if Path::new(name).file_name().and_then(|n| n.to_str()) != Some(name) {
            return Err(storage_err("cursor transaction path escaped chat storage"));
        }
        let other = cursor_dir(store).join(name);
        let before_ok = before.get(name).is_none_or(|v| v.is_null() || v.is_string());
        let after_ok = after.get(name).is_some_and(Value::is_string);
        if parse_cursor_path(&other).is_none_or(|p| txn_pointer(store, &p.room) != journal_path) || !before_ok || !after_ok {
            return Err(storage_err("cursor transaction image is malformed"));
        }
        paths.push(other);
    }
    Ok(Some(Txn { journal_path, row, paths }))
}

pub(crate) fn check_cutoff(cutoff: Option<Instant>) -> Result<()> {
    if cutoff.is_some_and(|at| Instant::now() >= at) {
        return Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into());
    }
    Ok(())
}

fn txn_closure(store: &ChatStore, paths: &[PathBuf], cutoff: Option<Instant>) -> Result<(BTreeSet<PathBuf>, BTreeMap<PathBuf, Txn>)> {
    let mut out: BTreeSet<PathBuf> = paths.iter().cloned().collect();
    let mut prepared: BTreeMap<PathBuf, Txn> = BTreeMap::new();
    for path in paths {
        check_cutoff(cutoff)?;
        if let Some(t) = txn(store, path)? {
            out.extend(t.paths.iter().cloned());
            prepared.insert(t.journal_path.clone(), t);
        }
    }
    if out.len() > CLOSURE_BOUND {
        return Err(storage_err("cursor transaction lock census exceeds bound"));
    }
    Ok((out, prepared))
}

/// Append the outcome to the journal's own inode, so settling it changes no directory entry (gen3 `_publish_cursor_outcome`).
fn publish_outcome(journal_path: &Path, tx: &Value, state: &str) -> Result<()> {
    if state == "prepared" {
        forget_txn(journal_path);
    }
    let mut mark = serde_json::to_vec(&json!({"tx": tx, "state": state}))?;
    mark.push(b'\n');
    let mut fh = fleetd_infra::fs::open_no_follow(journal_path, fs::OpenOptions::new().append(true), false)?;
    fh.write_all(&mark)?;
    fh.sync_all()?;
    if matches!(state, "committed" | "rolledback") {
        if let (Ok(fd_meta), Ok(path_meta)) = (fh.metadata(), fs::symlink_metadata(journal_path)) {
            let stamp = crate::statkey::stamp_of(&fd_meta);
            if path_meta.file_type().is_file() && crate::statkey::stamp_of(&path_meta) == stamp {
                if let Ok(mut held) = txn_memo().lock() {
                    held.insert(journal_path, stamp, true);
                }
            }
        }
    }
    Ok(())
}

/// Restore the before-images, in reverse, then mark `rolledback` (gen3 `_restore_cursor_txn`). A cut-off
/// leaves the witness prepared, so the next locker can repeat the idempotent rollback from the same images.
fn restore(t: &Txn, cutoff: Option<Instant>) -> Result<bool> {
    let (Some(names), Some(before)) = (
        t.row.get("paths").and_then(Value::as_array),
        t.row.get("before").and_then(Value::as_object),
    ) else {
        return Ok(false);
    };
    for name in names.iter().rev() {
        check_cutoff(cutoff)?;
        let Some(name) = name.as_str() else { return Ok(false) };
        let path = t.journal_path.parent().unwrap_or(Path::new(".")).join(name);
        match before.get(name) {
            None | Some(Value::Null) => {
                if fs::remove_file(&path).is_ok()
                    && fleetd_infra::fs::sync_dir(path.parent().unwrap_or(Path::new("."))).is_err()
                {
                    return Ok(false);
                }
                forget(&path);
            }
            Some(Value::String(raw)) => {
                if durable_text(&path, raw.as_bytes()).is_err() {
                    return Ok(false);
                }
            }
            Some(_) => return Ok(false),
        }
    }
    check_cutoff(cutoff)?;
    Ok(publish_outcome(&t.journal_path, &t.row["tx"], "rolledback").is_ok())
}

/// Roll back what a process that died mid-commit left prepared (gen3 `_recover_cursor_txns`),
/// consuming the prepared transactions already collected under the exclusive room transaction locks.
fn recover_prepared(transactions: BTreeMap<PathBuf, Txn>, locked: &BTreeSet<PathBuf>, cutoff: Option<Instant>) -> Result<()> {
    for (_, t) in transactions {
        check_cutoff(cutoff)?;
        if !t.paths.iter().all(|p| locked.contains(p)) || !restore(&t, cutoff)? {
            return Err(storage_err("cursor transaction recovery is incomplete"));
        }
    }
    Ok(())
}

fn prepare(
    store: &ChatStore, paths: &[PathBuf],
    before: &BTreeMap<PathBuf, Option<String>>, updates: &BTreeMap<PathBuf, Value>,
) -> Result<Txn> {
    let parsed: Vec<Option<CursorName>> = paths.iter().map(|p| parse_cursor_path(p)).collect();
    let rooms: BTreeSet<String> = parsed.iter().flatten().map(|n| n.room.clone()).collect();
    if rooms.len() != 1 || parsed.iter().any(Option::is_none) {
        return Err(storage_err("cursor transaction must belong to one room"));
    }
    let (mut names, mut after, mut before_map) = (Vec::with_capacity(paths.len()), Map::new(), Map::new());
    for path in paths {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
        names.push(json!(name));
        after.insert(name.clone(), json!(serde_json::to_string_pretty(&updates[path])? + "\n"));
        before_map.insert(name, before.get(path).and_then(Option::as_deref).map_or(Value::Null, |r| json!(r)));
    }
    let tx = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<16>().map_err(ChatError::Io)?);
    let room = rooms.into_iter().next().unwrap_or_default();
    let row = json!({"v": JOURNAL_VERSION, "room": room, "tx": tx, "state": "prepared", "paths": names, "before": before_map, "after": after});
    let journal_path = txn_pointer(store, &room);
    forget_txn(&journal_path);
    durable_json(&journal_path, &row)?;
    Ok(Txn { journal_path, row, paths: paths.to_vec() })
}

/// Journal the images, publish them, mark the outcome, then run `finish` (a rotation's install). A failure restores the
/// before-images. `true` when they landed (gen3 `_commit_cursor_updates`).
fn commit_updates(store: &ChatStore, updates: &BTreeMap<PathBuf, Value>, finish: Option<&dyn Fn() -> std::io::Result<()>>) -> bool {
    let mut before: BTreeMap<PathBuf, Option<String>> = BTreeMap::new();
    for path in updates.keys() {
        let prior = match fleetd_infra::fs::read_regular(path) {
            Ok(bytes) => {
                let Ok(text) = String::from_utf8(bytes) else { return false };
                Some(text)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return false,
        };
        before.insert(path.clone(), prior);
    }
    let paths: Vec<PathBuf> = updates.keys().cloned().collect();
    let Ok(t) = prepare(store, &paths, &before, updates) else { return false };
    cursor_crash_seam();
    let published = (|| -> Result<()> {
        for path in &t.paths {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            let text = t.row["after"].get(name).and_then(Value::as_str).unwrap_or_default();
            durable_text(path, text.as_bytes())?;
        }
        publish_outcome(&t.journal_path, &t.row["tx"], "committed")
    })();
    if published.is_err() {
        let _ = restore(&t, None);
        return false;
    }
    if finish.is_some_and(|f| f().is_err()) {
        let _ = publish_outcome(&t.journal_path, &t.row["tx"], "prepared");
        let _ = restore(&t, None);
        return false;
    }
    true
}

/// Crash-window seam called after the `prepared` journal is durable and before any after-image is
/// published (gen3 `cursor.rs::cursor_crash_seam`). Inert unless `FLEETD_CURSOR_CRASH_AFTER_PREPARE`
/// names an existing file; then writes `<file>.reached_after_prepare` and blocks until killed.
fn cursor_crash_seam() {
    let Some(trigger) = std::env::var_os("FLEETD_CURSOR_CRASH_AFTER_PREPARE").map(PathBuf::from).filter(|p| p.exists()) else { return };
    let fname = trigger.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let _ = fs::write(trigger.with_file_name(format!("{fname}.reached_after_prepare")), b"1");
    loop { std::thread::sleep(Duration::from_secs(3600)); }
}

// ---------------------------------------------------------------------------
// locks: gen3's order, not reentrant
// ---------------------------------------------------------------------------

thread_local! {
    static HELD: std::cell::RefCell<BTreeSet<String>> = const { std::cell::RefCell::new(BTreeSet::new()) };
}

/// One held closure; released when it drops.
pub struct Closure {
    _guards: Vec<LockGuard>,
    rooms: BTreeSet<String>,
}

impl Closure {
    pub fn rooms(&self) -> &BTreeSet<String> { &self.rooms }
}

impl Drop for Closure {
    fn drop(&mut self) { HELD.with(|h| h.borrow_mut().clear()); }
}

fn lock_key(path: &Path) -> (u8, String, String, bool, String, bool) {
    match parse_cursor_path(path) {
        None => (1, path.display().to_string(), String::new(), false, String::new(), false),
        Some(n) => (0, n.room, n.seat_key, n.session_key.is_some(), n.session_key.unwrap_or_default(), n.beacon),
    }
}

fn take_lock(store: &ChatStore, name: &str, cutoff: Option<Instant>) -> Result<LockGuard> {
    let path = store.state_path(LOCK_FAMILY, name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let settings = store.settings();
    let deadline = Instant::now() + fleetd_infra::time::safe_duration_secs(settings.number("chat.shared_lock_wait_s").max(0.0));
    let poll = Duration::from_millis(settings.int("chat.lock_poll_ms").max(1) as u64);
    check_cutoff(cutoff)?;
    let guard = LockGuard::exclusive_until(&path, cutoff.map_or(deadline, |at| at.min(deadline)), poll)?;
    check_cutoff(cutoff)?;
    Ok(guard)
}

/// Hold the closure over `paths` in gen3's order: topology, each room, each seat estate, each room's transaction, then
/// recover any prepared transaction a dead process left (gen3 `_cursor_closure_locks`). Not reentrant within a thread.
pub fn closure(store: &ChatStore, paths: &[PathBuf], estate: bool) -> Result<Closure> {
    closure_until(store, paths, estate, None)
}

fn closure_until(store: &ChatStore, paths: &[PathBuf], estate: bool, cutoff: Option<Instant>) -> Result<Closure> {
    let already = HELD.with(|h| h.borrow().clone());
    if !already.is_empty() {
        return Err(ChatError::Conflict(format!("cursor locks are not reentrant: this thread already holds {already:?}")));
    }
    let mut wanted: Vec<PathBuf> = paths.to_vec();
    loop {
        let (before_set, _) = txn_closure(store, &wanted, cutoff)?;
        let mut ordered: Vec<PathBuf> = before_set.iter().cloned().collect();
        ordered.sort_by_key(|p| lock_key(p));
        let parsed: Vec<CursorName> = ordered.iter().filter_map(|p| parse_cursor_path(p)).collect();
        let rooms: BTreeSet<String> = parsed.iter().map(|n| n.room.clone()).collect();
        let seats: BTreeSet<String> = parsed.iter().map(|n| n.seat_key.clone()).collect();
        let mut guards = Vec::new();
        if estate {
            guards.push(take_lock(store, TOPOLOGY_LOCK, cutoff)?);
            for key in &rooms {
                guards.push(take_lock(store, &format!(".cursor-room.{key}.lock"), cutoff)?);
            }
            for key in &seats {
                guards.push(take_lock(store, &format!(".cursor-estate.{key}.lock"), cutoff)?);
            }
        }
        for key in &rooms {
            guards.push(take_lock(store, &format!(".cursor-txn-room.{key}.lock"), cutoff)?);
        }
        let (closed, prepared) = txn_closure(store, &ordered, cutoff)?;
        if closed != before_set {
            wanted = closed.into_iter().collect();
            continue;
        }
        recover_prepared(prepared, &closed, cutoff)?;
        check_cutoff(cutoff)?;
        HELD.with(|h| *h.borrow_mut() = rooms.clone());
        return Ok(Closure { _guards: guards, rooms });
    }
}

/// `(room, seat, session)`'s delivery and wake pair (gen3 `_pair`).
pub fn pair(store: &ChatStore, room: &str, seat: &str, session: Option<&str>) -> Vec<PathBuf> {
    vec![cursor_path(store, room, seat, session, false), cursor_path(store, room, seat, session, true)]
}

fn pass_paths(store: &ChatStore, room: &str, seat: &str, session: Option<&str>) -> Vec<PathBuf> {
    let mut paths = pair(store, room, seat, session);
    if session.is_some() {
        paths.extend(pair(store, room, seat, None));
    }
    paths
}

/// Hold the room's cursor-transaction lock (`.cursor-txn-room.<slug>.lock`) and recover any prepared journal (gen3 faf5e6d54623).
pub fn lock_room(store: &ChatStore, room: &str) -> Result<Closure> {
    lock_room_until(store, room, None)
}

/// The native bound wait uses one absolute cutoff for lock acquisition, closure retries, and recovery.
pub(crate) fn lock_room_until(store: &ChatStore, room: &str, cutoff: Option<Instant>) -> Result<Closure> {
    closure_until(store, &[cursor_path(store, room, "_", None, false)], false, cutoff)
}

/// What a delivery pass holds from its first read of a cursor to its commit (gen3 `moving`).
pub fn moving(store: &ChatStore, room: &str, seat: &str, session: Option<&str>) -> Result<Closure> {
    closure(store, &pass_paths(store, room, seat, session), false)
}

/// What creating a session's cursors holds: topology and estate too (gen3 `minting`).
pub fn minting(store: &ChatStore, room: &str, seat: &str, session: Option<&str>) -> Result<Closure> {
    closure(store, &pass_paths(store, room, seat, session), true)
}

/// Move this `(room, seat, session)`'s cursors in one transaction, inside [`moving`] or [`minting`]. Raises when it did
/// not land: an unwritable cursor is an error, never success (gen3 `commit`).
pub fn commit(
    store: &ChatStore, room: &str, seat: &str, session: Option<&str>,
    delivery: Option<Map<String, Value>>, wake: Option<Map<String, Value>>,
) -> Result<()> {
    let held = HELD.with(|h| h.borrow().clone());
    if !held.contains(&slug(room)) {
        return Err(ChatError::Conflict(format!("a cursor of {room} written outside its lock")));
    }
    let mut updates: BTreeMap<PathBuf, Value> = BTreeMap::new();
    for (beacon, opt) in [(true, wake), (false, delivery)] {
        if let Some(m) = opt {
            let val = Value::Object(m);
            if crate::rotate::cursor_write_allowed(store, room, seat, session, beacon, &val) {
                updates.insert(cursor_path(store, room, seat, session, beacon), val);
            }
        }
    }
    if updates.is_empty() {
        return Ok(());
    }
    if !commit_updates(store, &updates, None) {
        return Err(storage_err("cursor transaction failed"));
    }
    Ok(())
}

/// A rotation's remap: commit every changed cursor of the room as one transaction, with `finish` (the install) hanging
/// on it (gen3 `rotate.remap_cursors` / `_commit_cursor_updates(updates, finish=install)`). Returns `false` on a failed
/// transaction, which is what a rotation reports so its caller can fall back to a full rewrite.
pub fn commit_with_finish(
    store: &ChatStore, updates: BTreeMap<PathBuf, Value>, finish: &dyn Fn() -> std::io::Result<()>,
) -> bool {
    if updates.is_empty() {
        return finish().is_ok();
    }
    commit_updates(store, &updates, Some(finish))
}

/// Write one cursor image directly, for a caller already holding the closure (a redaction's remap).
pub fn write_image(path: &Path, row: &Value) -> Result<()> {
    durable_json(path, row)
}

/// Every cursor of `room` in the cursor directory (gen3 `rotate._entries`), delivery and beacon, any session.
pub fn entries(store: &ChatStore, room: &str) -> Result<Vec<CursorName>> {
    let key = slug(room);
    let rd = match fs::read_dir(cursor_dir(store)) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(ChatError::Io(e)),
    };
    let mine = [format!("{key}{CURSOR_MARK}"), format!("{BEACON_PREFIX}{key}{CURSOR_MARK}")];
    Ok(rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|s| mine.iter().any(|m| s.starts_with(m.as_str()))))
        .filter_map(|p| parse_cursor_path(&p))
        .filter(|n| n.room == key)
        .collect())
}

/// Read at most `cap` bytes of a room file from `off`, from one open fd (the delivery window's read).
pub fn read_window(path: &Path, off: u64, cap: usize) -> std::io::Result<(Vec<u8>, fs::Metadata)> {
    let mut fh = fleetd_infra::fs::open_no_follow(path, fs::OpenOptions::new().read(true), true)?;
    let meta = fh.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    fh.seek(std::io::SeekFrom::Start(off))?;
    let avail = meta.len().saturating_sub(off).min(cap as u64).min(4 << 20);
    let mut buf = Vec::with_capacity((avail as usize).saturating_add(1));
    fh.take(cap as u64).read_to_end(&mut buf)?;
    Ok((buf, meta))
}

/// Modify a row's `held`/`done` token lists: sorted, deduped, and the key dropped when empty.
pub fn set_tokens(row: &mut Map<String, Value>, field: &str, tokens: BTreeSet<String>) {
    if tokens.is_empty() {
        row.remove(field);
    } else {
        row.insert(field.into(), json!(tokens));
    }
}

/// The wall clock in nanoseconds, the unit a cursor's `ct` holds.
pub fn now_ns() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64)
}

/// The cursor-file memo: one cursor file's bytes per cursor file read, replaced when the file changes, least recently
/// read dropped first past CURSOR_MEMO_MAX_BYTES of paths and bytes.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{shallow_hash, shallow_tree, Reading};
    let mut out = vec![Reading::new("chat.cursor.memo", "cursor.rs:MEMO", "CURSOR_MEMO_MAX_BYTES")
        .bound_bytes(CURSOR_MEMO_MAX_BYTES as u64)
        .read(memo(), |r, held| {
            // `bytes` is the memo's own running count of paths and raw bytes; the order's paths are the entries' own
            // Arcs, so only its nodes are added.
            let bytes = shallow_hash(&held.entries) + shallow_tree(&held.order) + held.bytes;
            r.entries(held.entries.len()).bytes(bytes as u64)
        })];
    if let Some(txn) = TXN_SETTLED_MEMO.get() {
        out.push(
            Reading::new("chat.cursor.txn_memo", "cursor.rs:TXN_SETTLED_MEMO", "TXN_MEMO_MAX")
                .bound(TXN_MEMO_MAX)
                .read(txn, |r, held| {
                    let bytes = shallow_hash(&held.entries) + shallow_tree(&held.order) + held.bytes;
                    r.entries(held.entries.len()).bytes(bytes as u64)
                }),
        );
    }
    out
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    fn table_bytes(cap: usize, slot: usize) -> usize {
        if cap == 0 { return 0; }
        let buckets = ((cap.saturating_mul(8).saturating_add(6)) / 7).next_power_of_two().max(4);
        buckets.saturating_mul(slot + 1)
    }

    fn btree_nodes_bytes(len: usize, entry_size: usize) -> usize {
        if len == 0 { return 0; }
        let nodes = len.div_ceil(6);
        nodes * (11 * entry_size + 32)
    }

    fn measure_cursor_memo_heap(held: &CursorMemo) -> usize {
        let mut bytes = table_bytes(
            held.entries.capacity(),
            size_of::<Arc<Path>>() + size_of::<MemoEntry>(),
        );
        bytes += btree_nodes_bytes(held.order.len(), size_of::<u64>() + size_of::<Arc<Path>>());
        for (k, (_, cached, _, _)) in &held.entries {
            bytes += 16 + k.as_os_str().len() + cached.heap_bytes();
        }
        bytes
    }

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "fleetd-cursor-memo-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cursor_memo_is_bounded_and_compact() {
        let scratch = ScratchDir::new("tooth");
        let store = ChatStore::new(scratch.path(), scratch.path());
        // Test an isolated CursorMemo instance so parallel unit tests reading/forgetting cursors
        // through the process-global memo() never race exact entry-count assertions or get evicted.
        let local_memo: Memo = Mutex::new(CursorMemo::default());

        // Write 4,500 realistic v2 cursor files (matching live ~216 B hub cursor files).
        let n_cursors = 4500usize;
        let payload = "{\n  \"active\": true,\n  \"at\": [\n    27,\n    73391,\n    1823436\n  ],\n  \"base\": 0,\n  \"ct\": 1796703932785731310,\n  \"dev\": 27,\n  \"ino\": 73391,\n  \"off\": 1823436,\n  \"rid\": \"499353945a15\",\n  \"row\": \"499353945a15\",\n  \"v\": 2\n}\n";
        let cur_dir = scratch.path().join("state").join("cursor");
        fs::create_dir_all(&cur_dir).unwrap();
        let mut paths = Vec::with_capacity(n_cursors);
        for i in 0..n_cursors {
            let p = cur_dir.join(format!("meld-0-standing-room-{i:04}.cursor.example-alpha-seat-c22a1b8a"));
            fs::write(&p, payload).unwrap();
            paths.push(p);
        }
        let extra_path = cur_dir.join("extra-fields.cursor.seat-a");
        let extra_json = json!({"v": 2, "off": 99, "row": null, "held": ["a1", "b2"], "future_field": {"nested": [1, true, "ok"]}});
        fs::write(&extra_path, serde_json::to_vec_pretty(&extra_json).unwrap()).unwrap();
        let big_path = cur_dir.join("oversized.cursor.seat-a");
        let big_pad = "x".repeat(CURSOR_MEMO_MAX_BYTES + 1024);
        let big_json = json!({"v": 2, "off": 7, "pad": big_pad});
        fs::write(&big_path, serde_json::to_vec(&big_json).unwrap()).unwrap();

        // Settle all fixture files past statkey::RACY_NS (2 s) so read_through_memo_in populates CursorMemo
        // and exercises LRU eviction and heap bounds rather than vacuously holding 0 entries.
        std::thread::sleep(std::time::Duration::from_millis(2_100));

        for p in &paths {
            let v = read_through_memo_in(&local_memo, p).unwrap();
            assert_eq!(v.get("off").and_then(Value::as_i64), Some(1823436));
        }

        let (entries, heap_bytes) = {
            let held = local_memo.lock().unwrap();
            assert_eq!(
                held.entries.len(),
                held.order.len(),
                "cursor memo LRU index drifted from entries map"
            );
            assert!(
                held.bytes <= CURSOR_MEMO_MAX_BYTES,
                "cursor memo tracked bytes exceeded cap: {}",
                held.bytes
            );
            let bytes = measure_cursor_memo_heap(&held);
            eprintln!(
                "MEASURE cursor_memo: entries={} tracked_bytes={} heap={bytes} B ({} B/entry)",
                held.entries.len(),
                held.bytes,
                bytes / held.entries.len().max(1)
            );
            (held.entries.len(), bytes)
        };
        assert_eq!(
            entries, CURSOR_MEMO_MAX,
            "cursor memo tooth must populate and evict at CURSOR_MEMO_MAX (got {entries} after {n_cursors} settled cursors)"
        );

        // Re-read the hottest entry to verify roundtrip with unknown extra fields, and verify oversized cursor does not evict existing entries.
        assert_eq!(read_through_memo_in(&local_memo, &extra_path).unwrap(), extra_json);
        assert!(local_memo.lock().unwrap().entries.contains_key(extra_path.as_path()));
        assert_eq!(read_through_memo_in(&local_memo, &extra_path).unwrap(), extra_json);
        forget_in(&local_memo, &extra_path);
        assert!(!local_memo.lock().unwrap().entries.contains_key(extra_path.as_path()));

        // Oversized cursor (> CURSOR_MEMO_MAX_BYTES) must read cleanly without wiping existing memo entries.
        let before_big = local_memo.lock().unwrap().entries.len();
        assert!(before_big > 0, "memo must hold entries before oversized cursor check");
        assert_eq!(read_through_memo_in(&local_memo, &big_path).unwrap().get("off").and_then(Value::as_i64), Some(7));
        let after_big = local_memo.lock().unwrap().entries.len();
        assert_eq!(after_big, before_big, "oversized cursor must not evict healthy memo entries");

        // Smoke-check the process-global memo() wiring on this test's unique path without clearing global state.
        assert_eq!(read_through_memo(&extra_path).unwrap(), extra_json);
        assert_eq!(read_through_memo(&extra_path).unwrap(), extra_json);
        forget(&extra_path);
        assert!(!memo().lock().unwrap().entries.contains_key(extra_path.as_path()));
        let _ = store;

        assert!(
            entries <= CURSOR_MEMO_MAX,
            "chat.cursor.memo is unbounded: held {entries} entries (> {CURSOR_MEMO_MAX} cap) after reading {n_cursors} cursors"
        );
        assert!(
            heap_bytes <= 2_500_000,
            "chat.cursor.memo heap bloat: {heap_bytes} bytes for {entries} cursors (> 2.5 MiB budget)"
        );
    }

    #[test]
    fn cursor_memo_test_is_isolated_from_concurrent_global_readers() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let scratch = ScratchDir::new("race");
        let mut sibling_paths = Vec::new();
        for i in 0..32usize {
            let p = scratch.path().join(format!("sibling-{i:02}.cursor.seat-b"));
            fs::write(&p, r#"{"v":2,"off":42,"row":null}"#).unwrap();
            sibling_paths.push(p);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let bg_paths = sibling_paths.clone();
        let reader = std::thread::spawn(move || {
            let mut idx = 0usize;
            while !stop_bg.load(Ordering::Relaxed) {
                let p = &bg_paths[idx % bg_paths.len()];
                let _ = read_through_memo(p);
                forget(p);
                idx = idx.wrapping_add(1);
            }
        });

        let result = std::panic::catch_unwind(cursor_memo_is_bounded_and_compact);
        stop.store(true, Ordering::Relaxed);
        let _ = reader.join();
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }

        let held = memo().lock().unwrap();
        assert!(held.entries.len() <= CURSOR_MEMO_MAX);
        assert_eq!(held.entries.len(), held.order.len());
        assert!(held.bytes <= CURSOR_MEMO_MAX_BYTES);
    }

    #[test]
    fn cursor_memo_hit_roundtrips_all_shapes_and_measures_cpu() {
        let scratch = ScratchDir::new("parsed-hit");
        let local_memo: Memo = Mutex::new(CursorMemo::default());
        let fixtures = [
            ("v2-full", json!({"active": true, "at": [27, 73391, 1823436], "base": 0, "ct": 1796703932785731310i64, "dev": 27, "ino": 73391, "off": 1823436, "rid": "499353945a15", "row": "499353945a15", "v": 2})),
            ("v2-null-row", json!({"active": false, "at": [27, 73391, 0], "base": 0, "ct": 1796703932785731310i64, "dev": 27, "ino": 73391, "off": 0, "rid": null, "row": null, "v": 2})),
            ("v2-diff-row", json!({"active": true, "at": [1, 2, 100], "base": 10, "dev": 1, "ino": 2, "off": 100, "rid": "aaaa", "row": "bbbb", "skip": "cccc", "v": 2})),
            ("v1-no-anchor", json!({"active": true, "base": 0, "dev": 9, "ino": 8, "off": 512, "rid": "r1"})),
            ("extra-fields", json!({"v": 2, "off": 99, "row": null, "held": ["a1", "b2"], "done": ["c3"], "future": {"k": [1, true, "x"]}})),
            ("weird-at", json!({"v": 2, "dev": 1, "ino": 2, "off": 3, "at": [1, 2, 999], "row": "r1"})),
        ];
        let mut paths = Vec::new();
        for (name, val) in &fixtures {
            let p = scratch.path().join(format!("{name}.cursor.seat-a"));
            fs::write(&p, serde_json::to_vec_pretty(val).unwrap()).unwrap();
            paths.push((p, val.clone()));
        }
        std::thread::sleep(Duration::from_millis(2_100));
        // Cold populate + warm hit round-trip verification.
        for (p, expected) in &paths {
            assert_eq!(&read_through_memo_in(&local_memo, p).unwrap(), expected);
            assert_eq!(&read_through_memo_in(&local_memo, p).unwrap(), expected);
        }

        // Measure 50,000 settled cache hits on the realistic v2 cursor.
        let hot_path = &paths[0].0;
        let cpu_before = fleetd_infra::time::thread_cpu().unwrap_or_default();
        let wall_before = Instant::now();
        let mut sum = 0i64;
        for _ in 0..50_000 {
            let v = read_through_memo_in(&local_memo, hot_path).unwrap();
            sum += v.get("off").and_then(Value::as_i64).unwrap_or(0);
        }
        let cpu_ms = fleetd_infra::time::thread_cpu().unwrap_or_default().saturating_sub(cpu_before).as_secs_f64() * 1000.0;
        let wall_ms = wall_before.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(sum, 50_000 * 1_823_436);
        eprintln!("MEASURE cursor_memo_50k_hits: cpu={cpu_ms:.2} ms wall={wall_ms:.2} ms");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn txn_settled_memo_cuts_lock_room_rchar_and_still_recovers_prepared_txn() {
        let scratch = ScratchDir::new("txn-settled-memo");
        let store = ChatStore::new(scratch.path().join("chat"), scratch.path().join("global"));

        // Commit a real cursor transaction so `.cursor-txn-room.fleet-rebuild.json` exists in `committed` state.
        let cpath = cursor_path(&store, "fleet-rebuild", "seat-a", None, false);
        {
            let _held = moving(&store, "fleet-rebuild", "seat-a", None).unwrap();
            let row = state(1, 2, 128, Some("r1"), Some(100), true, 0, Anchor::Key("r1"));
            commit(&store, "fleet-rebuild", "seat-a", None, Some(row), None).unwrap();
        }
        let jpath = txn_pointer(&store, "fleet-rebuild");
        assert!(jpath.exists(), "commit must leave a committed room journal");

        let thread_io = || -> (u64, u64) {
            let text = fs::read_to_string("/proc/thread-self/io").expect("/proc/thread-self/io");
            let get = |k: &str| -> u64 {
                text.lines().find_map(|l| l.strip_prefix(k)).and_then(|v| v.trim().parse().ok()).expect(k)
            };
            (get("rchar:"), get("syscr:"))
        };

        // Immediately after our own commit (write-through!), 50x lock_room should do 0 journal file reads!
        let (r0, s0) = thread_io();
        for _ in 0..50 {
            let _g = lock_room(&store, "fleet-rebuild").unwrap();
        }
        let (r1, s1) = thread_io();
        let dr = r1 - r0;
        let ds = s1 - s0;
        eprintln!("MEASURE lock_room_50x_wt: rchar={dr} B syscr={ds}");
        assert!(
            dr < 4_096 && ds < 20,
            "50x lock_room on write-through committed journal read {dr} B / {ds} syscr (expected < 4 KiB / < 20 syscr; uncached reads ~150x journal = ~240 KiB / ~1200 syscr)"
        );

        // Now simulate a crashed process replacing the journal with a fresh `prepared` transaction whose
        // after-image overwrote the cursor: the very next lock_room MUST recover and restore the before-image!
        let before_raw = fs::read_to_string(&cpath).unwrap();
        let after_row = state(1, 2, 9999, Some("r9"), Some(200), true, 0, Anchor::Key("r9"));
        let cname = cpath.file_name().unwrap().to_str().unwrap().to_string();
        let after_raw = serde_json::to_string_pretty(&Value::Object(after_row)).unwrap() + "\n";
        let prepared = json!({
            "v": JOURNAL_VERSION,
            "room": "fleet-rebuild",
            "tx": "crash-test-tx",
            "state": "prepared",
            "paths": [cname],
            "before": { cname.clone(): before_raw },
            "after": { cname: after_raw }
        });
        fs::write(&cpath, &after_raw).unwrap();
        let jtmp = jpath.with_extension("tmp");
        fs::write(&jtmp, serde_json::to_string(&prepared).unwrap() + "\n").unwrap();
        fs::rename(&jtmp, &jpath).unwrap();

        {
            let _g = lock_room(&store, "fleet-rebuild").unwrap();
        }
        let restored = fs::read_to_string(&cpath).unwrap();
        assert_eq!(restored, before_raw, "prepared journal must NEVER be skipped by settled memo and must roll back");

        let readings = census();
        assert!(readings.iter().any(|r| r.owner == "chat.cursor.txn_memo" && r.bound == Some(TXN_MEMO_MAX)));
    }
}

