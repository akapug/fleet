//! The name is `<roomslug>.cursor.<seatkey>[.<sid8>]`, and the wake cursor beside it is the same name behind
//! `.beacon-`. A row is carried as a JSON object end to end, never through a typed struct, so a field this crate does
//! not know (an older or newer writer's) survives a write it is not part of: the round trip the port's teeth pin.

use crate::error::{ChatError, Result};
use crate::store::{seat_key, slug, ChatStore, LOCK_FAMILY};
use fleetd_infra::fs::LockGuard;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const CURSOR_MARK: &str = ".cursor.";
pub const BEACON_PREFIX: &str = ".beacon-";
pub const CURSOR_VERSION: u64 = 2;
pub const JOURNAL_VERSION: u64 = 3;
pub const CLOSURE_BOUND: usize = 4096;

const TXN_PREFIX: &str = ".cursor-txn-room.";
const TXN_SUFFIX: &str = ".json";
const TOPOLOGY_LOCK: &str = ".cursor-topology.lock";

pub fn sid8(session: Option<&str>) -> Option<String> {
    session.filter(|s| !s.is_empty()).map(|s| slug(s).chars().take(8).collect())
}

/// The cursor directory (`<chat>/state/cursor`).
pub fn cursor_dir(store: &ChatStore) -> PathBuf {
    store.state_family_dir("cursor")
}

pub fn cursor_path(store: &ChatStore, room: &str, seat: &str, session: Option<&str>, beacon: bool) -> PathBuf {
    let mut name = format!("{}{CURSOR_MARK}{}", slug(room), seat_key(seat));
    if let Some(sid) = sid8(session) {
        name.push('.');
        name.push_str(&sid);
    }
    cursor_dir(store).join(if beacon { format!("{BEACON_PREFIX}{name}") } else { name })
}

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

/// One cursor file's JSON, read each time it is asked: the files lie in tmpfs. A link or anything else but a regular file in
/// its place is a fault, never followed (cursor_fail_closed.rs); bytes that are no JSON are `InvalidData`.
pub(crate) fn read_cursor(path: &Path) -> std::io::Result<Value> {
    serde_json::from_slice(&fleetd_infra::fs::read_regular(path)?).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

pub fn checked(store: &ChatStore, room: &str, seat: &str, session: Option<&str>, beacon: bool) -> (Option<Value>, Option<Fault>) {
    checked_path(&cursor_path(store, room, seat, session, beacon))
}

fn checked_path(path: &Path) -> (Option<Value>, Option<Fault>) {
    let reason = match read_cursor(path) {
        Ok(row) if row.as_object().is_some_and(|m| m.get("off").is_some_and(Value::is_i64)) => return (Some(row), None),
        Ok(_) => "malformed",
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (None, None),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => "undecodable",
        Err(e) => reason_of(&e),
    };
    (None, Some(Fault { kind: "cursor", where_: path.display().to_string(), reason: reason.into() }))
}

#[derive(Debug, Clone, Copy)]
pub enum Anchor<'a> {
    /// `row: null`: the room's start, anchored.
    Start,
    /// `row: <key>`: the row the offset stands after.
    Key(&'a str),
    /// No anchor written at all.
    Unknown,
}

#[allow(clippy::too_many_arguments)] // state() takes the whole row: one cursor row needs every field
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
pub fn replaced_in_place(meta: &fs::Metadata, cur: &Value) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(ct) = cur.get("ct").and_then(Value::as_i64) else { return false };
    let (Some(dev), Some(ino), Some(off)) = position(cur) else { return false };
    meta.size() == off && (meta.dev(), meta.ino()) == (dev, ino) && meta.ctime() * 1_000_000_000 + meta.ctime_nsec() != ct
}

pub fn behind(old: (Option<u64>, Option<u64>, Option<u64>), new: (Option<u64>, Option<u64>, Option<u64>)) -> bool {
    old.0.is_some() && old.1.is_some() && (old.0, old.1) == (new.0, new.1) && new.2.unwrap_or(0) < old.2.unwrap_or(0)
}

/// Whether `cur` still looks for the row it stood after (`skip`): its offset is how far it looked, not how far its seat read.
pub(crate) fn parked(cur: &Value) -> bool {
    cur.get("skip").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
}

pub(crate) fn position(cur: &Value) -> (Option<u64>, Option<u64>, Option<u64>) {
    (cur.get("dev").and_then(Value::as_u64), cur.get("ino").and_then(Value::as_u64), cur.get("off").and_then(Value::as_u64))
}

pub fn occurrence(dev: u64, ino: u64, start: u64) -> String {
    format!("{dev}:{ino}:{start}")
}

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

/// Whether each room journal read at a settled stamp, or settled by this process, held a prepared transaction: the census
/// asks [journal_epoch] about four times a seat-session, and every lock of a room asks [txn]. A journal that stands at the
/// stamp it was read at is the same bytes, so it is parsed once (statkey's racy-clean rule).
fn journal_held() -> &'static crate::statkey::StatCache<bool> {
    static HELD: OnceLock<crate::statkey::StatCache<bool>> = OnceLock::new();
    HELD.get_or_init(Default::default)
}

#[cfg(test)]
thread_local! {
    /// The room journals this thread read from disk: the census's per-seat IO tooth counts it.
    pub(crate) static JOURNAL_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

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
            let state = row.as_ref().and_then(|(r, _)| r.get("state")).and_then(Value::as_str);
            let prepared = state == Some("prepared");
            let after = stat()?;
            if epoch(&after) != before {
                return Err("cursor journal moved during census".to_owned());
            }
            if settled && (prepared || is_terminal(state)) && after.as_ref().is_some_and(|a| crate::statkey::stamp_of(a) == stamp) {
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

fn is_terminal(state: Option<&str>) -> bool { matches!(state, Some("committed" | "rolledback")) }

fn storage_err(msg: &str) -> ChatError {
    ChatError::UnknownStorage(msg.into())
}

fn durable_text(target: &Path, bytes: &[u8]) -> Result<()> {
    let dir = target.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let rand = fleetd_infra::crypto::random_bytes::<12>().map_err(ChatError::Io)?;
    let tmp = dir.join(format!(".fleet-cursor-{}", fleetd_infra::crypto::hex_encode(&rand)));
    let wrote = (|| -> std::io::Result<()> {
        let mut fh = fleetd_infra::fs::open_no_follow(&tmp, fs::OpenOptions::new().create_new(true).write(true), false)?;
        fh.write_all(bytes)?;
        fh.sync_all()?;
        fs::rename(&tmp, target)
    })();
    if let Err(e) = wrote {
        let _ = fs::remove_file(&tmp);
        return Err(ChatError::Io(e));
    }
    if fleetd_infra::fs::sync_dir(dir).is_err() {
        return Err(storage_err("cursor directory fsync failed"));
    }
    Ok(())
}

fn durable_json(target: &Path, row: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(row)?;
    bytes.push(b'\n');
    durable_text(target, &bytes)
}

/// The room's journal with its outcome marks applied and the opened inode's stat stamp; `None` when there is none.
fn journal(path: &Path) -> Result<Option<(Value, crate::statkey::Stamp)>> {
    let (raw, _, meta) = match fleetd_infra::fs::read_no_follow_meta(path, u64::MAX, false) {
        Ok(got) => got,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(storage_err("cursor transaction storage is unreadable")),
    };
    let stamp = crate::statkey::stamp_of(&meta);
    let text = String::from_utf8(raw).map_err(|_| storage_err("cursor transaction storage is unreadable"))?;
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
            if journal_held().get(&journal_path, stamp, settled) == Some(false) { return Ok(None); }
        }
        _ => {}
    }
    let Some((row, stamp)) = journal(&journal_path)? else { return Ok(None) };
    let state = row.get("state").and_then(Value::as_str);
    if is_terminal(state) {
        if crate::statkey::is_settled(stamp) { journal_held().put_settled(journal_path, stamp, false); }
        return Ok(None);
    }
    if state != Some("prepared") { return Err(storage_err("cursor transaction journal is malformed")); }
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

fn publish_outcome(journal_path: &Path, tx: &Value, state: &str) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let mut mark = serde_json::to_vec(&json!({"tx": tx, "state": state}))?;
    mark.push(b'\n');
    let mut fh = fleetd_infra::fs::open_no_follow(journal_path, fs::OpenOptions::new().append(true), false)?;
    fh.write_all(&mark)?;
    fh.sync_all()?;
    if let Some(meta) = fh.metadata().ok().filter(|_| is_terminal(Some(state))) {
        journal_held().put_written(journal_path, false, meta.ino(), meta.len());
    }
    Ok(())
}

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
    durable_json(&journal_path, &row)?;
    Ok(Txn { journal_path, row, paths: paths.to_vec() })
}

/// Journal the images, publish them, mark the outcome, then run `finish` (a rotation's install).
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

fn cursor_crash_seam() {
    let Some(trigger) = std::env::var_os("FLEETD_CURSOR_CRASH_AFTER_PREPARE").map(PathBuf::from).filter(|p| p.exists()) else { return };
    let fname = trigger.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let _ = fs::write(trigger.with_file_name(format!("{fname}.reached_after_prepare")), b"1");
    loop { std::thread::sleep(Duration::from_secs(3600)); }
}


thread_local! {
    static HELD: std::cell::RefCell<BTreeSet<String>> = const { std::cell::RefCell::new(BTreeSet::new()) };
}

/// One held closure; released when it drops.
pub struct Closure {
    _guards: Vec<LockGuard>,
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
    let poll = crate::settings::LOCK_POLL;
    check_cutoff(cutoff)?;
    let guard = LockGuard::exclusive_until(&path, cutoff.map_or(deadline, |at| at.min(deadline)), poll)?;
    check_cutoff(cutoff)?;
    Ok(guard)
}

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
        return Ok(Closure { _guards: guards });
    }
}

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

pub fn lock_room(store: &ChatStore, room: &str) -> Result<Closure> {
    lock_room_until(store, room, None)
}

/// The native bound wait uses one absolute cutoff for lock acquisition, closure retries, and recovery.
pub(crate) fn lock_room_until(store: &ChatStore, room: &str, cutoff: Option<Instant>) -> Result<Closure> {
    closure_until(store, &[cursor_path(store, room, "_", None, false)], false, cutoff)
}

pub fn moving(store: &ChatStore, room: &str, seat: &str, session: Option<&str>) -> Result<Closure> {
    closure(store, &pass_paths(store, room, seat, session), false)
}

pub fn minting(store: &ChatStore, room: &str, seat: &str, session: Option<&str>) -> Result<Closure> {
    closure(store, &pass_paths(store, room, seat, session), true)
}

/// Move this `(room, seat, session)`'s cursors in one transaction, inside [`moving`] or [`minting`].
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

/// A rename changes the reader, not the room (even for an old DM or a pair room). Hold the
/// roster writer above this pass. Keep the old images for a running reader and for reversal;
/// the same merge in the opposite direction then takes any further progress back with it.
/// Never use a wake position as delivery: a row announced there can still be owed.
pub(crate) fn carry_reader(store: &ChatStore, old: &str, new: &str) -> Result<()> {
    let dir = cursor_dir(store);
    let files = match fs::read_dir(&dir) {
        Ok(files) => files,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let key = seat_key(old);
    let mut rooms = BTreeMap::<String, Vec<CursorName>>::new();
    for entry in files {
        let Some(name) = parse_cursor_path(&entry?.path()) else { continue };
        if name.seat_key == key {
            rooms.entry(name.room.clone()).or_default().push(name);
        }
    }
    let read = |path: &Path| match checked_path(path) {
        (_, Some(f)) => Err(storage_err(&format!("cannot carry {}: {}", f.where_, f.reason))),
        (row, None) => Ok(row),
    };
    for (room, names) in rooms {
        // Serialise with mint, rotation and delivery; recover the room's journal before comparing.
        let _held = closure(store, &[cursor_path(store, &room, old, None, false), cursor_path(store, &room, new, None, false)], true)?;
        let mut updates = BTreeMap::new();
        for name in names {
            let Some(src) = read(&name.path)? else { continue };
            let mut target = cursor_path(store, &room, new, None, name.beacon);
            // The session token is already slugged and truncated; slugging it twice can lose a final '-'.
            if let Some(sid) = name.session_key { target.add_extension(sid); }
            if let Some(dst) = read(&target)? {
                if parked(&src) || (!parked(&dst) && position(&src) == position(&dst))
                    || !crate::rotate::can_advance(store, &room, &dst, &src) {
                    continue;
                }
            }
            updates.insert(target, src);
        }
        if !updates.is_empty() && !commit_updates(store, &updates, None) {
            return Err(storage_err(&format!("could not carry {old}'s cursors in {room}")));
        }
    }
    Ok(())
}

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

#[cfg(test)]
mod tests {
    use super::*;

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "fleetd-cursor-{tag}-{}-{}",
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
    fn a_prepared_journal_is_recovered_after_the_room_was_settled_here() {
        let scratch = ScratchDir::new("txn-settled-memo");
        let store = ChatStore::new(scratch.path().join("chat"), scratch.path().join("global"));

        // Commit a real cursor transaction so `.cursor-txn-room.ops.json` exists in `committed` state.
        let cpath = cursor_path(&store, "ops", "seat-a", None, false);
        {
            let _held = moving(&store, "ops", "seat-a", None).unwrap();
            let row = state(1, 2, 128, Some("r1"), Some(100), true, 0, Anchor::Key("r1"));
            commit(&store, "ops", "seat-a", None, Some(row), None).unwrap();
        }
        let jpath = txn_pointer(&store, "ops");
        assert!(jpath.exists(), "commit must leave a committed room journal");
        // The room is locked over this process's own settled journal, which is then held as settled.
        drop(lock_room(&store, "ops").unwrap());

        // Now simulate a crashed process replacing the journal with a fresh `prepared` transaction whose
        // after-image overwrote the cursor: the very next lock_room MUST recover and restore the before-image!
        let before_raw = fs::read_to_string(&cpath).unwrap();
        let after_row = state(1, 2, 9999, Some("r9"), Some(200), true, 0, Anchor::Key("r9"));
        let cname = cpath.file_name().unwrap().to_str().unwrap().to_string();
        let after_raw = serde_json::to_string_pretty(&Value::Object(after_row)).unwrap() + "\n";
        let prepared = json!({
            "v": JOURNAL_VERSION,
            "room": "ops",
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
            let _g = lock_room(&store, "ops").unwrap();
        }
        let restored = fs::read_to_string(&cpath).unwrap();
        assert_eq!(restored, before_raw, "prepared journal must never be skipped for a settled one held and must roll back");
    }
}
