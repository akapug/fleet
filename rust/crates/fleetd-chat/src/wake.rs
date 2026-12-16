//! A room's END image and the rooms a seat looks at: the two gen3 `chatread/wake.py` reads that `chat.caught_up` is
//! defined by (`_baseline`, `_tail_rows`, `scan_rooms`, `bootsettle.mark`/`start`, `paths.rooms`). The wake plane's `look` (wall
//! hold, rest aside, busy turn, the doorbell's due and recheck) is `look.rs`; the walk budget is still the idle beacon's own
//! slice; what is here is what a caught-up pass needs.
//!
//! A BASELINE is where a position minted from nothing stands: a cursor at the room's end (or at its start), never one that
//! floods a seat with the restored history a reboot put back. `bootsettle.start` is the rule: a position never stands before
//! this boot's restore marker.

use crate::error::Result;
use crate::settings::Settings;
use crate::store::{dm_room, slug, ChatStore, DM_PREFIX};
use crate::wait::WakePlane;
use fleetd_infra::wait::{Signal, Waiter, Waker};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Seek};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

/// gen3 `wake._TAIL_FIRST`, `_TAIL_GROWTH`: a baseline reads its answer from the last 4096 bytes, widening by 8 up to the cap.
pub const TAIL_FIRST: usize = 4096;
pub const TAIL_GROWTH: usize = 8;

/// The `enough(rows, start)` predicate a tail read widens for: stops once it answers true.
pub type Enough<'a> = Option<&'a dyn Fn(&[TailRow], u64) -> bool>;

/// `bootsettle.Mark`: (dev, ino, end, id): the room file the restore marker is in, the offset just past its row, its id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    pub dev: u64,
    pub ino: u64,
    pub end: u64,
    pub id: String,
}

type MarkCache = Mutex<std::collections::HashMap<(u64, u64), Option<(u64, String)>>>;

/// `chat.wake_marks_max` as the last [`mark`] read it, for the census (0 until a mark is read).
static MARKS_MAX: AtomicU64 = AtomicU64::new(0);

fn marks() -> &'static MarkCache {
    static MARKS: OnceLock<MarkCache> = OnceLock::new();
    MARKS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Keep one room file's marker offset, every kept one dropped first once `max` are kept.
fn keep_mark(held: &mut std::collections::HashMap<(u64, u64), Option<(u64, String)>>, key: (u64, u64), got: Option<(u64, String)>, max: usize) {
    if held.len() >= max && !held.contains_key(&key) {
        held.clear();
    }
    held.insert(key, got);
}

/// `restorejournal.marker`'s id: `sha1("restore-marker|" + room).hexdigest()[:12]` (`restorejournal.py:143`). gen3 uses
/// SHA-1 here, not the SHA-256 the rest of the crate hashes with, so the id matches the marker row the restore writes.
pub(crate) fn marker_id(room: &str) -> String {
    let digest = fleetd_infra::crypto::sha1_hex(format!("restore-marker|{room}").as_bytes());
    digest[..12].to_string()
}

/// `bootsettle._find`: the offset just past the LAST row whose id is `mid` and whose sender is `journal` with `restored`
/// set, read from the file once; `None` when no such row is (or a marker still being written ends no line yet). gen3 locates a
/// candidate by its id substring and then re-parses that line, so the spacing of the JSON never decides the answer; here the
/// id alone is the needle, so a compact row (`serde_json::to_vec`, no spaces) and a spaced one both find.
fn find_marker(data: &[u8], mid: &str) -> Option<u64> {
    let hay = String::from_utf8_lossy(data);
    let needle = mid;
    let mut at = hay.rfind(needle);
    while let Some(pos) = at {
        let begin = hay[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let stop = hay[pos..].find('\n').map(|i| i + pos)?;
        let line = &hay[begin..stop];
        if let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) {
            if row.get("id").and_then(Value::as_str) == Some(mid)
                && row.get("from").and_then(Value::as_str) == Some("journal")
                && row
                    .get("restored")
                    .is_some_and(|v| crate::render::truthy(Some(v)))
            {
                return Some((stop + 1) as u64);
            }
        }
        at = hay[..begin].rfind(needle);
    }
    None
}

fn regular_meta(path: &Path) -> Option<fs::Metadata> {
    fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_file())
}

fn open_regular_read(path: &Path) -> std::io::Result<(fs::File, fs::Metadata)> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    let fh = fleetd_infra::fs::open_no_follow(path, &mut opts, true)?;
    let meta = fh.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "room log is not a regular file"));
    }
    Ok((fh, meta))
}

fn ctime_ns(m: &fs::Metadata) -> i64 { m.ctime() * 1_000_000_000 + m.ctime_nsec() }
fn mtime_ns(m: &fs::Metadata) -> i64 { m.mtime() * 1_000_000_000 + m.mtime_nsec() }
fn map_u64(m: &Map<String, Value>, k: &str) -> Option<u64> { m.get(k).and_then(Value::as_u64) }
fn map_i64(m: &Map<String, Value>, k: &str) -> Option<i64> { m.get(k).and_then(Value::as_i64) }
fn dev_ino(m: &Map<String, Value>) -> (Option<u64>, Option<u64>) { (map_u64(m, "dev"), map_u64(m, "ino")) }

fn commit_both(store: &ChatStore, room: &str, seat: &str, session: Option<&str>, row: Map<String, Value>) -> Result<()> {
    crate::cursor::commit(store, room, seat, session, Some(row.clone()), Some(row.clone()))?;
    if session.is_some() {
        crate::cursor::commit(store, room, seat, None, Some(row.clone()), Some(row))?;
    }
    Ok(())
}

/// `bootsettle.mark`: this boot's restore marker in `room`, else `None`. Kept per `(dev, ino)`: the restore writes a room by
/// replacing it whole, so a file with no marker never gains one, and rows are only appended after it.
pub fn mark(store: &ChatStore, room: &str) -> Option<Mark> {
    if room.starts_with(DM_PREFIX) { return None; } // a DM lane is never put back on the bus, so it holds no marker
    let path = store.room_path(room);
    let st = regular_meta(&path)?;
    let key = (st.dev(), st.ino());
    if let Ok(held) = marks().lock() {
        if let Some(got) = held.get(&key) {
            return got.as_ref().map(|(end, id)| Mark { dev: key.0, ino: key.1, end: *end, id: id.clone() });
        }
    }
    let mid = marker_id(&slug(room));
    let Ok(data) = fleetd_infra::fs::read_regular(&path) else { return None };
    let end = find_marker(&data, &mid);
    if let Ok(mut held) = marks().lock() {
        let max = store.settings().usize("chat.wake_marks_max").max(1);
        MARKS_MAX.store(max as u64, Ordering::Relaxed);
        keep_mark(&mut held, key, end.map(|e| (e, mid.clone())), max);
    }
    end.map(|e| Mark { dev: key.0, ino: key.1, end: e, id: mid })
}

/// `bootsettle.start`: (offset, row id) a position minted from the room's start stands at, past this boot's restore marker
/// when the room holds one, else (0, None).
pub fn start(store: &ChatStore, room: &str) -> (u64, Option<String>) {
    match mark(store, room) {
        Some(got) => (got.end, Some(got.id)),
        None => (0, None),
    }
}

/// One complete row of a tail: `(row or None, its end offset)`.
type TailRow = (Option<Map<String, Value>>, u64);

/// `wake._line_row`'s read: the parsed row of one line, undecodable counting as no row.
fn line_row(chunk: &[u8]) -> Option<Map<String, Value>> {
    let text = String::from_utf8_lossy(chunk);
    match serde_json::from_str::<Value>(text.trim()) {
        Ok(Value::Object(m)) => Some(m),
        _ => None,
    }
}

/// `wake._complete_rows`: the complete rows of `data` that starts at `start`, and the byte offset the first one begins at.
fn complete_rows(data: &[u8], start: u64) -> (Vec<TailRow>, u64) {
    let (start, data) = if start > 0 {
        match data.iter().position(|b| *b == b'\n') {
            None => return (Vec::new(), start),
            Some(cut) => (start + cut as u64 + 1, &data[cut + 1..]),
        }
    } else {
        (start, data)
    };
    let mut rows = Vec::new();
    let mut pos = start;
    let pieces: Vec<&[u8]> = data.split(|b| *b == b'\n').collect();
    for chunk in &pieces[..pieces.len().saturating_sub(1)] {
        pos += chunk.len() as u64 + 1;
        if !chunk.is_empty() {
            rows.push((line_row(chunk), pos));
        }
    }
    (rows, start)
}

/// `wake._tail_rows`: the complete rows of the last `cap` bytes, with their ends. Given `enough(rows, start)`, the read starts
/// at the last [`TAIL_FIRST`] bytes and widens only until `enough` answers.
pub fn tail_rows(
    store: &ChatStore,
    room: &str,
    cap: usize,
    enough: Enough<'_>,
) -> Result<(Vec<TailRow>, u64)> {
    let (mut fh, meta) = open_regular_read(&store.room_path(room))?;
    let size = meta.len();
    let mut width = if enough.is_some() { cap.min(TAIL_FIRST) } else { cap };
    loop {
        let start = size.saturating_sub(width as u64);
        fh.seek(std::io::SeekFrom::Start(start))?;
        let want = size.saturating_sub(start).min(width as u64).min(4 << 20);
        let mut data = Vec::with_capacity((want as usize).saturating_add(1));
        fh.by_ref().take(width as u64).read_to_end(&mut data)?;
        let (rows, begun) = complete_rows(&data, start);
        if enough.is_none_or(|e| begun == 0 || width >= cap || e(&rows, begun)) {
            return Ok((rows, begun));
        }
        width = cap.min(width.saturating_mul(TAIL_GROWTH));
    }
}

fn has_id(rows: &[TailRow], _start: u64) -> bool {
    rows.iter().any(|(row, _)| row.as_ref().is_some_and(|r| r.get("id").and_then(Value::as_str).is_some_and(|s| !s.is_empty())))
}

/// `delivery.proves_delivery` (gen3 23458b672457): prove a delivery prefix from `first_hold`,
/// with the bound row key at the exact offset on the wake's file.
fn proves_delivery(store: &ChatStore, room: &str, cur: &Value, wake: &Value, first_hold: u64) -> bool {
    let (known, key) = crate::cursor::cursor_row(cur);
    let Some(key) = key.filter(|k| known && !k.is_empty()) else { return false };
    let u64f = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64);
    let (Some(off), Some(base), Some(wake_off)) = (u64f(cur, "off"), u64f(cur, "base"), u64f(wake, "off")) else { return false };
    let skip_set = |v: &Value| v.get("skip").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    if cur.get("active") != Some(&Value::Bool(true)) || skip_set(cur) || skip_set(wake) || !(base <= first_hold && first_hold < off) { return false; }
    let Ok((mut fh, st)) = open_regular_read(&store.room_path(room)) else { return false };
    let here = (Some(st.dev()), Some(st.ino()));
    if here != (u64f(cur, "dev"), u64f(cur, "ino")) || here != (u64f(wake, "dev"), u64f(wake, "ino"))
        || off == 0 || off > st.size() || wake_off > st.size()
        || crate::cursor::replaced_in_place(&st, cur) || crate::cursor::replaced_in_place(&st, wake)
    { return false; }
    let start = off.saturating_sub((store.settings().usize("chat.scan_cap_bytes") as u64).saturating_add(1));
    let want = (off - start) as usize;
    let mut data = Vec::with_capacity(want);
    if fh.seek(std::io::SeekFrom::Start(start)).is_err() || fh.by_ref().take(want as u64).read_to_end(&mut data).is_err() { return false; }
    let Ok(st_after) = fh.metadata() else { return false };
    if data.len() != want || !data.ends_with(b"\n") || ctime_ns(&st_after) != ctime_ns(&st) { return false; }
    let body = &data[..data.len() - 1];
    let (has_sep, line) = match body.iter().rposition(|&b| b == b'\n') { Some(pos) => (true, &body[pos + 1..]), None => (false, body) };
    (has_sep || start == 0) && line_row(line).is_some_and(|row| crate::delivery::row_key(&row) == key)
}

/// `wake._held_starts` (gen3 23458b672457): byte offsets of occurrences held on the wake cursor's file.
fn held_starts(wake: &Map<String, Value>) -> Vec<u64> {
    let (Some(dev), Some(ino)) = dev_ino(wake) else { return Vec::new() };
    wake.get("held").and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_str).filter_map(crate::cursor::occurrence_parts)
        .filter(|p| (p.0, p.1) == (dev, ino)).map(|p| p.2).collect()
}

fn key_or_start(rid: Option<&str>) -> crate::cursor::Anchor<'_> {
    rid.map_or(crate::cursor::Anchor::Start, crate::cursor::Anchor::Key)
}

/// `wake._baseline`: a cursor at the room's end, or at its start. A room that cannot be read stands at zero on no file.
/// `at_start` puts it at the room's start (past this boot's restore marker). `since` (a native session's join, epoch
/// seconds) puts it where the room stood at that join; a room written `chat.join_mark_margin_s` before the join stands at
/// its end. Past `chat.scan_cap_bytes` of rows written since, the position is where that cap starts.
pub fn baseline(
    store: &ChatStore,
    room: &str,
    at_start: bool,
    since: Option<i64>,
) -> Result<Map<String, Value>> {
    let meta = match fs::symlink_metadata(store.room_path(room)) {
        Ok(m) if m.file_type().is_file() => m,
        Ok(_) => return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "room log is not a regular file").into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(crate::cursor::state(0, 0, 0, None, None, false, 0, crate::cursor::Anchor::Unknown));
        }
        Err(e) => return Err(e.into()),
    };
    let (dev, ino, ct) = (meta.dev(), meta.ino(), ctime_ns(&meta));
    let (min_off, min_rid) = mark(store, room).map_or((0, None), |m| (m.end, Some(m.id)));
    let state = |off: u64, rid: Option<&str>, anchor: crate::cursor::Anchor<'_>| {
        crate::cursor::state(dev, ino, off, rid, Some(ct), false, off, anchor)
    };
    if at_start {
        let (off, rid) = start(store, room);
        return Ok(state(off, rid.as_deref(), key_or_start(rid.as_deref())));
    }
    let cap = store.settings().usize("chat.scan_cap_bytes");
    let margin = store.settings().number("chat.join_mark_margin_s");
    let rows = if let Some(floor) = since.filter(|s| (mtime_ns(&meta) as f64) >= (*s as f64 - margin) * 1e9) {
        let before = |r: &Option<Map<String, Value>>| -> bool {
            r.as_ref().and_then(|m| m.get("ts").and_then(Value::as_str))
                .and_then(crate::readop::parse_ts_epoch).is_none_or(|at| at < floor)
        };
        let (mut rows, tail_start) = tail_rows(store, room, cap, Some(&|rows, _| rows.iter().any(|(r, _)| before(r))))?;
        let Some(cut) = (0..rows.len()).rev().find(|&i| before(&rows[i].0)) else {
            let off = tail_start.max(min_off);
            let rid = (off == min_off).then_some(min_rid.as_deref()).flatten();
            return Ok(state(off, rid, crate::cursor::Anchor::Start));
        };
        rows.truncate(cut + 1);
        rows
    } else {
        tail_rows(store, room, cap, Some(&has_id))?.0
    };
    if rows.is_empty() {
        return Ok(state(min_off, min_rid.as_deref(), key_or_start(min_rid.as_deref())));
    }
    let mut rid = rows.iter().rev()
        .find_map(|(row, _)| row.as_ref().and_then(|r| r.get("id").and_then(Value::as_str)).map(str::to_string));
    let mut end = rows.last().map_or(0, |(_, e)| *e);
    if end < min_off {
        end = min_off;
        rid = min_rid;
    }
    Ok(state(end, rid.as_deref(), crate::cursor::Anchor::Key(rid.as_deref().unwrap_or(""))))
}

// ---------------------------------------------------------------------------
// the rooms a seat looks at (wake.scan_rooms)
// ---------------------------------------------------------------------------

fn has_log(store: &ChatStore, room: &str) -> bool { regular_meta(&store.room_path(room)).is_some() }

/// `paths.rooms(namespace)`: the rooms with a log of that name, sorted; a file whose name is not its own slug is skipped.
pub fn rooms(store: &ChatStore, namespace: &str) -> Vec<String> {
    let (where_, prefix) = if namespace == "room" { (store.chat_dir.clone(), "") } else { (store.chat_dir.join("dm"), DM_PREFIX) };
    let Ok(rd) = fs::read_dir(&where_) else { return Vec::new() };
    let mut names: Vec<String> = rd.flatten()
        .filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".jsonl").map(|stem| format!("{prefix}{stem}")))
        .filter(|n| slug(n) == *n).collect();
    names.sort();
    names
}

fn listed(store: &ChatStore, room: &str) -> bool {
    slug(room) == room && regular_meta(&store.chat_dir.join(format!("{room}.jsonl"))).is_some()
}

fn recent(store: &ChatStore, room: &str, window: f64) -> bool {
    if window <= 0.0 { return true; }
    let Some(st) = regular_meta(&store.room_path(room)) else { return false };
    let mtime = st.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    now - mtime <= window
}

/// `wake.scan_rooms`: the seat's lane, its primary room, its home and main, then every other (those written within
/// `chat.wake_walk_recent_s`), or only those `hint` names.
pub fn scan_rooms(
    store: &ChatStore,
    primary: &str,
    seat: &str,
    home: Option<&str>,
    hint: Option<&[String]>,
) -> Vec<String> {
    let lane = dm_room(seat);
    let mut rooms: Vec<String> = Vec::new();
    if has_log(store, &lane) {
        rooms.push(lane);
    }
    rooms.push(primary.to_string());
    let mut seen: BTreeSet<String> = rooms.iter().map(|r| slug(r)).collect();
    for pin in [home, Some("main")] {
        if let Some(pin) = pin.filter(|p| !p.is_empty()) {
            if !seen.contains(&slug(pin)) && has_log(store, pin) {
                rooms.push(pin.to_string());
                seen.insert(slug(pin));
            }
        }
    }
    match hint {
        None => {
            let window = store.settings().number("chat.wake_walk_recent_s");
            let mut out = rooms;
            for n in rooms_of(store) {
                if !seen.contains(&n) && recent(store, &n, window) {
                    out.push(n);
                }
            }
            out
        }
        Some(hint) => {
            let named: BTreeSet<String> = hint.iter().map(|r| slug(r)).collect();
            let mut out: Vec<String> = rooms
                .into_iter()
                .filter(|r| named.contains(&slug(r)))
                .collect();
            // Each room once, under the first name that lists it: a hint naming a room twice (the owed index's room and
            // the same standing room, 12-12) or under two spellings of one slug is one room, not two.
            let mut extra: Vec<String> = Vec::new();
            for r in hint {
                if !seen.contains(&slug(r)) && listed(store, r) {
                    seen.insert(slug(r));
                    extra.push(r.clone());
                }
            }
            extra.sort();
            out.extend(extra);
            out
        }
    }
}

fn rooms_of(store: &ChatStore) -> Vec<String> {
    let mut out = rooms(store, "room");
    out.extend(rooms(store, "dm"));
    out
}

/// `paths.dm_room` re-exported for the caught-up lane filter (one owner of the name).
pub fn lane_for(seat: &str) -> String {
    dm_room(seat)
}

/// `_baseline`'s zero image: a room that is not a file at all (gen3 `state(None, None, 0, None, base=0)`).
pub fn absent() -> Map<String, Value> {
    json!({"dev": Value::Null, "ino": Value::Null, "off": 0, "rid": Value::Null, "active": false, "base": 0})
        .as_object()
        .cloned()
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// the line a seat is woken with (wake.delivery_line)
// ---------------------------------------------------------------------------

/// `wake.speaker_header`: `""` for the owner's own row (`needs_act.owner_rail`: his door, his name, never a foreign row),
/// else the fixed header — the service one for a fleet subsystem label, the peer one for anything else (wake.py:60-64).
pub fn speaker_header(row: &crate::render::Row, settings: &Settings) -> &'static str {
    if crate::needs_act::owner_rail(row, settings) {
        return "";
    }
    if crate::needs_act::sender_is_machine(row) {
        crate::names::SERVICE_HEADER
    } else {
        crate::names::PEER_HEADER
    }
}

/// `wake.ROW_BYTES_FLOOR`: the least `chat.row_bytes_by_seat` clips a delivery line's body to (gen3 9993ef4ab316).
pub const ROW_BYTES_FLOOR: usize = 120;

/// `_home.seat_word`: the N of the first `seat=N` word in `key` that names `seat`, or `None` (gen3 9993ef4ab316, 97767042151c).
pub fn seat_word(settings: &Settings, key: &str, seat: &str) -> Option<usize> {
    if seat.is_empty() { return None; }
    settings.words(key).into_iter().find_map(|word| {
        let (name, n) = word.split_once('=')?;
        if name.trim() != seat { return None; }
        Some(n.split(':').next().unwrap_or("").trim().parse::<i64>().ok()?.max(0) as usize)
    })
}

/// `wake.row_bytes`: the clip of every row delivered to `seat`, asks included, when `chat.row_bytes_by_seat` names it.
pub fn row_bytes(settings: &Settings, seat: &str) -> Option<usize> {
    seat_word(settings, "chat.row_bytes_by_seat", seat).map(|n| n.max(ROW_BYTES_FLOOR))
}

/// `wake.act_row_bytes`: how much of an `[ACT]` ask to this seat its delivery line carries (setting `chat.act_row_chars`),
/// never under the 200-byte clip (wake.py:82-84).
pub fn act_row_bytes(settings: &Settings) -> usize {
    crate::names::MAX_BYTES.max(settings.usize("chat.act_row_chars"))
}

/// `wake.delivery_line`: one row as the line a seat is woken with (wake.py:67-79). The body is `names.row_text`'s: a row
/// past the clip ends with the exact command that prints it whole, never a bare "…" (owner 11-22). AN ASK ARRIVES WHOLE: a
/// row that is an `[ACT]` ask of this seat (`pending.is_ask`) is carried up to `act_row_bytes`, every other row at the
/// 200-byte clip, unless `chat.row_bytes_by_seat` names this seat (gen3 9993ef4ab316). The header spends the clip, never
/// adds to it; `needs_act.lead_mention` prepends this seat's @mention when the clip would cut every one of them.
pub fn delivery_line(
    row: &crate::render::Row,
    where_: &str,
    seat: &str,
    names: &[String],
    settings: &Settings,
) -> String {
    let cap = match row_bytes(settings, seat) {
        Some(own) => own,
        None if crate::pending::is_ask(row, names) => act_row_bytes(settings),
        None => crate::names::MAX_BYTES,
    };
    let header = speaker_header(row, settings);
    let cap = cap.saturating_sub(header.len()).max(1); // the header spends the clip, never adds to it
    let text = row.get("text").and_then(Value::as_str).unwrap_or("");
    let body = crate::needs_act::lead_mention(text, names, cap);
    let rid = row.get("id").and_then(Value::as_str);
    let ts = match row.get("ts") {
        Some(v) if crate::render::truthy(Some(v)) => crate::render::py_str(v),
        _ => "?".to_string(),
    };
    let from = match row.get("from") {
        Some(v) if crate::render::truthy(Some(v)) => crate::render::py_str(v),
        _ => "?".to_string(),
    };
    let body = format!("{header}{}", crate::names::row_text(&body, rid, cap));
    let from = crate::names::sentence_safe(&from);
    format!("[fleet chat{where_} \u{2192} {seat} @{ts}] {from}: {body}")
}

// ---------------------------------------------------------------------------
// a seat's cursors in a room (wake._joined_at and its kin)
// ---------------------------------------------------------------------------

/// `wake._joined_of`: when `session` joined natively (the row's `runtime_sessions[session]["joined_at"]`, epoch seconds),
/// else `None` — an old-release join stamps nothing (wake.py:1044-1048).
fn joined_of(row: Option<&crate::render::Row>, session: Option<&str>) -> Option<f64> {
    let session = session.filter(|s| !s.is_empty())?;
    let held = row?.get("runtime_sessions")?.as_object()?.get(session)?;
    let at = held.as_object()?.get("joined_at")?;
    // gen3: float(at) when isinstance(at, (int, float)) and not bool.
    at.as_f64().filter(|_| !at.is_boolean())
}

/// `wake._joined_at` (wake.py:849-857): `joined_of` over the one roster row this identity owns (`roster.canonical_keys`,
/// uniquely). `None` when the roster failed, when no session is named, or when the join stamped nothing.
pub fn joined_at(store: &ChatStore, seat: &str, session: Option<&str>) -> Option<f64> {
    let session = session.filter(|s| !s.is_empty())?;
    let (rows, failed) = crate::roster::roster_checked_shared(store);
    if failed {
        return None;
    }
    joined_of(crate::roster::seat_row(seat, &rows), Some(session))
}

/// `wake._seat_ids` (wake.py:1051-1060): the ids whose cursor files in a room are this seat's — the seat's own (`None`),
/// the sessions its roster row keeps, and the ones the caller names. gen5 has no in-memory alias table (`_ALIASES`), so the
/// alias set is empty here; `sessions` carries any the caller already holds (a look's `seat_view`). `None` first, then
/// sorted ids.
fn seat_ids(row: Option<&crate::render::Row>, session: Option<&str>, extra: &[String]) -> Vec<Option<String>> {
    let mut sessions: BTreeSet<String> = BTreeSet::new();
    if let Some(row) = row {
        if let Some(s) = row.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            sessions.insert(s.to_string());
        }
        if let Some(list) = row.get("sessions").and_then(Value::as_array) {
            for s in list.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()) {
                sessions.insert(s.to_string());
            }
        }
        if let Some(map) = row.get("runtime_sessions").and_then(Value::as_object) {
            for s in map.keys().filter(|s| !s.is_empty()) {
                sessions.insert(s.clone());
            }
        }
    }
    if let Some(s) = session.filter(|s| !s.is_empty()) {
        sessions.insert(s.to_string());
    }
    for s in extra.iter().filter(|s| !s.is_empty()) {
        sessions.insert(s.clone());
    }
    let mut out: Vec<Option<String>> = vec![None];
    out.extend(sessions.into_iter().map(Some));
    out
}

/// `wake.seat_view` (wake.py:1063-1071): `(the join's stamp, the ids whose cursor files in a room are this seat's)` from ONE
/// roster read. A look that reads every room takes this once for both, never one roster copy per room.
pub fn seat_view(
    store: &ChatStore,
    seat: &str,
    session: Option<&str>,
) -> (Option<f64>, Vec<Option<String>>) {
    let (rows, failed) = crate::roster::roster_checked_shared(store);
    let row = if failed {
        None
    } else {
        crate::roster::seat_row(seat, &rows)
    };
    (joined_of(row, session), seat_ids(row, session, &[]))
}

/// `wake.seat_sessions` (wake.py:1074-1077): the ids whose cursor files in a room are this seat's (`seat_files`).
pub fn seat_sessions(store: &ChatStore, seat: &str, session: Option<&str>) -> Vec<Option<String>> {
    seat_view(store, seat, session).1
}

/// `wake.seat_files` (wake.py:1080-1087): the cursor-file names this seat's sessions may hold in `room` (never a listing of
/// the cursor directory, which holds every seat's file of every room). `sessions` is `seat_sessions`'s answer when a look
/// that reads every room already took it.
pub fn seat_files(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: Option<&str>,
    sessions: Option<&[Option<String>]>,
) -> Vec<String> {
    let owned;
    let ids = match sessions {
        Some(s) => s,
        None => {
            owned = seat_sessions(store, seat, session);
            &owned
        }
    };
    ids.iter()
        .map(|s| {
            crate::cursor::cursor_path(store, room, seat, s.as_deref(), false)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        })
        .collect()
}

// ---------------------------------------------------------------------------
// a room's cursor leaves (wake._clean, _furthest, quiet_since_join, _born_after_join)
// ---------------------------------------------------------------------------

/// `wake._clean` (wake.py:931-935): a cursor row without the transient `held`/`done` fields a mint carries forward.
pub fn clean(row: &Map<String, Value>) -> Map<String, Value> {
    let mut out = row.clone();
    out.remove("held");
    out.remove("done");
    out
}

enum CutForward { NotCut, NoFloor, Moved(Map<String, Value>) }

/// `wake._cut_forward` (gen3 ba1af5b78f6e + faf5e6d54623).
fn cut_forward(store: &ChatStore, room: &str, row: &Map<String, Value>, st: &fs::Metadata) -> CutForward {
    let (Some(dev), Some(ino), Some(off)) = (map_u64(row, "dev"), map_u64(row, "ino"), map_u64(row, "off")) else {
        return CutForward::NotCut;
    };
    let (cut, new_off) = crate::rotate::carried_forward(store, room, dev, ino, off, (st.dev(), st.ino()));
    if !cut { return CutForward::NotCut; }
    let Some(new_off) = new_off.filter(|&o| o <= st.len()) else { return CutForward::NoFloor };
    CutForward::Moved(crate::cursor::state(st.dev(), st.ino(), new_off, None, Some(ctime_ns(st)), false, new_off, crate::cursor::Anchor::Unknown))
}

/// `wake._furthest` (wake.py:938-962, ba1af5b78f6e, faf5e6d54623): the delivery cursor of this
/// seat's (`names`) that stands furthest on the room's current file, or None. A cursor on a file
/// replaced by a recorded window cut carries forward by the cut bytes (never back to the restore
/// marker); a cut-past-bounded-record in a this-boot-trimmed log is no floor; only an unrecorded
/// remount stands at this boot's restore marker.
pub fn furthest(store: &ChatStore, room: &str, names: &[String]) -> Option<Map<String, Value>> {
    let st = regular_meta(&store.room_path(room))?;
    let (dev, ino, ct) = (st.dev(), st.ino(), ctime_ns(&st));
    // Only scan the room log for a boot restore marker if a cursor actually stands on another (dev, ino)
    // with no recorded cut (reboot tmpfs remount); eager `mark()` read entire multi-MB room logs on every
    // cold `carried_position` / `carried_quiet` check even when the cursor matched the current file.
    let (mut m, mut best): (Option<Option<Mark>>, Option<Map<String, Value>>) = (None, None);
    let bump = |best: &mut Option<Map<String, Value>>, off: i64, cand: Map<String, Value>| {
        if best.as_ref().is_none_or(|b| off > map_i64(b, "off").unwrap_or(-1)) { *best = Some(cand); }
    };
    for name in names {
        let Some(row) = crate::cursor::read_cached_object(&crate::cursor::cursor_dir(store).join(name)) else { continue };
        let Some(off) = map_i64(&row, "off") else { continue };
        if dev_ino(&row) == (Some(dev), Some(ino)) {
            if off >= 0 && (off as u64) <= st.len() { bump(&mut best, off, row); }
            continue;
        }
        match cut_forward(store, room, &row, &st) {
            CutForward::Moved(carried) => bump(&mut best, map_i64(&carried, "off").unwrap_or(0), carried),
            CutForward::NoFloor => {}
            CutForward::NotCut => {
                if let Some(m) = m.get_or_insert_with(|| mark(store, room)).as_ref() {
                    // The file dev/ino changed (reboot tmpfs remount) and no recorded cut replaced it:
                    // pre-reboot cursors stand at least at this boot's restore marker.
                    if best.as_ref().is_none_or(|b| m.end > map_u64(b, "off").unwrap_or(0)) {
                        best = Some(crate::cursor::state(dev, ino, m.end, Some(&m.id), Some(ct), false, m.end, crate::cursor::Anchor::Key(&m.id)));
                    }
                }
            }
        }
    }
    best
}

/// `wake.quiet_since_join` (wake.py:863-881): a room this natively joined session holds no position in, and nor does its
/// seat, last written before the join — nothing in it is owed, so a look passes it on a stat and mints nothing. A DM lane
/// is never quiet. `since` is the join the caller already read (`joined_at`); `None` reads it here.
pub fn quiet_since_join(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: Option<&str>,
    since: Option<f64>,
) -> bool {
    if room.starts_with(DM_PREFIX) { return false; }
    let Some(since) = since.or_else(|| joined_at(store, seat, session)) else { return false };
    if crate::cursor::checked(store, room, seat, session, false).0.is_some() { return false; }
    let meta = match fs::symlink_metadata(store.room_path(room)) {
        Ok(m) if m.file_type().is_file() => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
        _ => return false,
    };
    (mtime_ns(&meta) as f64) < (since - store.settings().number("chat.join_mark_margin_s")) * 1e9
}

/// `wake._born_after_join` (wake.py:792-805): a room whose FIRST row was written after every roster join of this seat's
/// identity — the room was created for it, so a session with no position there starts at its start. False when the roster
/// failed, when no join is stamped, when the first entry does not begin at offset 0, or when the first row is not past
/// every join.
pub fn born_after_join(store: &ChatStore, room: &str, seat: &str) -> bool {
    let (rows, failed) = crate::roster::roster_checked_shared(store);
    if failed { return false; }
    let key = crate::store::seat_key(seat);
    let Some(max_joined) = rows.iter()
        .filter(|(name, _)| crate::store::seat_key(name) == key)
        .filter_map(|(_, row)| row.as_object()?.get("joined").and_then(Value::as_str))
        .filter_map(crate::readop::parse_ts_epoch).max()
    else { return false };
    // Read only the first complete line starting at offset 0 (bounded by `chat.scan_cap_bytes`),
    // avoiding a full 512 KB `delivery::window` read & parse when only line 1's `ts` is inspected.
    let cap = store.settings().usize("chat.scan_cap_bytes");
    if cap == 0 { return false; }
    let Ok((mut fh, _)) = open_regular_read(&store.room_path(room)) else { return false };
    let (mut line, mut chunk, mut found_nl) = (Vec::new(), [0u8; 4096], false);
    while line.len() < cap {
        let want = chunk.len().min(cap - line.len());
        let Ok(n) = fh.read(&mut chunk[..want]) else { break };
        if n == 0 { break; }
        if let Some(pos) = chunk[..n].iter().position(|&b| b == b'\n') {
            line.extend_from_slice(&chunk[..pos]);
            found_nl = true;
            break;
        }
        line.extend_from_slice(&chunk[..n]);
    }
    if !found_nl || line.is_empty() { return false; }
    let born = line_row(&line)
        .and_then(|r| r.get("ts").and_then(Value::as_str).and_then(crate::readop::parse_ts_epoch));
    born.is_some_and(|b| b > max_joined)
}

// ---------------------------------------------------------------------------
// carrying a position into a room (wake.carried_position, carried_quiet, init_cursor)
// ---------------------------------------------------------------------------

/// `wake.carried_position` (wake.py:1089-1093): where a session with no cursor of its own in `room` starts — the furthest
/// of its seat's positions here on the room's current file (`seat_files`), or None.
pub fn carried_position(store: &ChatStore, room: &str, seat: &str, session: Option<&str>) -> Option<Map<String, Value>> {
    let files = seat_files(store, room, seat, session, None);
    furthest(store, room, &files)
}

/// `wake.carried_quiet` (wake.py:1096-1105): a row-less room for a session with no cursor here — the position it would be
/// carried to (`files`, the names a mint reads) stands at the end of the file it names, so nothing in `room` is past it and
/// the look passes the room on a stat, minting nothing. Proven, never assumed: a replaced or truncated log, a parked search,
/// or no position at all is not this.
pub fn carried_quiet(store: &ChatStore, room: &str, files: &[String]) -> bool {
    let at = if files.is_empty() {
        None
    } else {
        furthest(store, room, files)
    };
    match at {
        Some(at) => match crate::delivery::window(store, room, &Value::Object(clean(&at)), None) {
            Ok(w) => w.is_none(),
            Err(_) => false,
        },
        None => false,
    }
}

/// `wake.init_cursor` (wake.py:1108-1117): give this session a delivery and a wake cursor here. `-> True` when it
/// inherited a position or stands where the room was at its native join (`baseline`), False when it baselined at the end
/// (which for a room with no position means the backlog does not flood it). `carried` names the seat's cursor files in
/// this room, the furthest of which is where it stands already; unnamed, they are the seat's own and its kept sessions'.
/// All of it under the mint lock (`cursor.minting`), so it reads what an old process just wrote.
pub fn init_cursor(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: Option<&str>,
    at_start: bool,
    carried: Option<&[String]>,
) -> Result<bool> {
    let _held = crate::cursor::minting(store, room, seat, session)?;
    let owned;
    let files = match carried {
        Some(f) => f,
        None => {
            owned = if session.is_some() {
                seat_files(store, room, seat, session, None)
            } else {
                Vec::new()
            };
            &owned
        }
    };
    init_held(store, room, seat, session, at_start, files)
}

/// `wake._init_held` (wake.py:1119-1173): `init_cursor`'s body, under the mint lock the caller took. Every branch mirrors a
/// gen3 line; the `carried` position, when it stands further than the session's own, is inherited (delivery and wake, and
/// the seat's own cursor when a session is named), and a native join places the room where it stood at the join.
fn init_held(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: Option<&str>,
    at_start: bool,
    files: &[String],
) -> Result<bool> {
    let obj = |v: &Option<Value>| v.as_ref().and_then(Value::as_object).cloned();
    let mut existing = obj(&crate::cursor::checked(store, room, seat, session, false).0);
    let wake = obj(&crate::cursor::checked(store, room, seat, session, true).0);
    let carried = (!files.is_empty()).then(|| furthest(store, room, files)).flatten();
    if let Some(ex) = existing.as_ref() {
        // A session's own position on a file a window cut replaced is carried forward and healed
        // there, never compared as a stranger on another file against a pre-reboot marker (gen3 ba1af5b78f6e).
        if let Some(st) = regular_meta(&store.room_path(room)).filter(|st| dev_ino(ex) != (Some(st.dev()), Some(st.ino()))) {
            if let CutForward::Moved(moved) = cut_forward(store, room, ex, &st) {
                let moved_off = map_i64(&moved, "off").unwrap_or(0);
                if carried.as_ref().is_none_or(|c| map_i64(c, "off").unwrap_or(0) <= moved_off) {
                    crate::cursor::commit(store, room, seat, session, Some(moved.clone()), None)?;
                }
                existing = Some(moved);
            }
        }
    }
    if let Some(existing) = &existing {
        // A position stands; carry it forward when `carried` is further, else mint the wake beside it.
        if let Some(carried) = &carried {
            if dev_ino(existing) != dev_ino(carried)
                || map_i64(carried, "off").unwrap_or(0) > map_i64(existing, "off").unwrap_or(0)
            {
                commit_both(store, room, seat, session, clean(carried))?;
                return Ok(true);
            }
        }
        if wake.is_none() {
            crate::cursor::commit(store, room, seat, session, None, Some(clean(existing)))?;
        }
        return Ok(true);
    }
    if let Some(wake) = &wake {
        let starts = held_starts(wake);
        let first = starts.iter().copied().min();
        if let Some(carried) = &carried {
            let can_carry = dev_ino(wake) != dev_ino(carried)
                || (map_i64(carried, "off").unwrap_or(0) > map_i64(wake, "off").unwrap_or(0)
                    && first.is_none_or(|f| proves_delivery(store, room, &Value::Object(carried.clone()), &Value::Object(wake.clone()), f)));
            if can_carry {
                commit_both(store, room, seat, session, clean(carried))?;
                return Ok(true);
            }
        }
        // A wake only announces rows. On a lost session cursor, rewind to its first hold unless
        // delivery proves the seat crossed it (gen3 23458b672457).
        let (mut row, mut start) = (wake.clone(), first);
        if let Some(f) = first.filter(|_| session.is_some()) {
            if let Some(seat_cur) = crate::cursor::checked(store, room, seat, None, false).0 {
                if proves_delivery(store, room, &seat_cur, &Value::Object(wake.clone()), f) {
                    let seat_off = seat_cur.get("off").and_then(Value::as_u64).unwrap_or(0);
                    start = starts.iter().copied().filter(|&pos| pos >= seat_off).min();
                }
            }
        }
        if let Some(min_start) = start {
            let off = map_u64(&row, "off").unwrap_or(0).min(min_start);
            let base = map_u64(&row, "base").unwrap_or(0).min(off);
            row.insert("off".into(), json!(off));
            row.insert("base".into(), json!(base));
            row.insert("rid".into(), Value::Null);
        }
        crate::cursor::commit(store, room, seat, session, Some(clean(&row)), None)?;
        return Ok(true);
    }
    if let Some(carried) = &carried {
        commit_both(store, room, seat, session, clean(carried))?;
        return Ok(true);
    }
    if let Some(inherited) = session.and_then(|_| obj(&crate::cursor::checked(store, room, seat, None, false).0)) {
        let row = clean(&inherited);
        crate::cursor::commit(store, room, seat, session, Some(row.clone()), Some(row))?;
        return Ok(true);
    }
    // A natively joined session's room with no position stands where it was at the join, measured (never the "born after it
    // was tracked" guess `at_start` makes): the join no longer baselines every room. A DM lane still starts at zero.
    let since = (!room.starts_with(DM_PREFIX)).then(|| joined_at(store, seat, session).map(|s| s as i64)).flatten();
    let row = baseline(store, room, at_start && since.is_none(), since)?;
    commit_both(store, room, seat, session, row)?;
    // Placed where the room stood at the session's join: what came after is owed now, as an inherited position's is.
    Ok(since.is_some())
}

// ---------------------------------------------------------------------------
// the room watch (wake.RoomWatch): the kernel's word that a room log changed
// ---------------------------------------------------------------------------

/// gen3 `_ROOM_SUFFIX`: only a file named this ends a room (wake.py:611).
pub const ROOM_SUFFIX: &str = ".jsonl";
/// gen3 `_READ_BYTES`: bytes one read of the kernel queue takes (wake.py:613).
pub const READ_BYTES: usize = 65536;

/// `wake._refused` (wake.py:649-657): `call` failed with `err` — the words a reader acts on, naming the per-user limit the
/// kernel counts it against. The kernel counts inotify instances per user across every process of that user, so on a fab
/// node every job's residents share `fs.inotify.max_user_instances`; a silent refusal there read as "0 rows" (11-23 08:32Z).
pub fn refused(call: &str, err: Option<&std::io::Error>, limit: &str) -> String {
    let proc_path = PathBuf::from(format!("/proc/sys/fs/inotify/{limit}"));
    let have = fleetd_infra::fs::read_regular(&proc_path)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "unread".to_string());
    let what = match err {
        Some(e) => crate::render::strerror(e),
        None => "no errno".to_string(),
    };
    format!("{call} failed: {what} (fs.inotify.{limit}={have}, counted per user across all its processes)")
}

/// What a change the watch saw is reported to. gen3 reports to the live plane (`plane.note`, `plane.lost`); the gen5
/// resident's one wake signal is `WakePlane::notify`, so [`PlaneSink`] rings it. A test supplies its own recorder.
pub trait WatchSink: Send + Sync {
    /// A named room changed (gen3 `plane.note`).
    fn note(&self, room: &str);
    /// A room changed and nothing says which (gen3 `plane.lost`).
    fn lost(&self);
}

/// The live sink: a `WakePlane` rings every parked wait, on a named room or a lost one (its `notify` is the one wake
/// signal the read-side plane supplies; `watched`/`watch_why` live on [`RoomWatch`] because `WakePlane` keeps no such
/// field — see the module note).
pub struct PlaneSink(pub Arc<WakePlane>);

impl WatchSink for PlaneSink {
    fn note(&self, room: &str) {
        self.0.notify_room(room);
    }
    fn lost(&self) {
        self.0.notify();
    }
}

/// The state the watch thread shares with the `RoomWatch` handle.
struct WatchShared {
    stop: AtomicBool,
    watched: AtomicBool,
    why: Mutex<Option<String>>,
    /// A `drain` bumps this; the thread completes the pass, publishes it in `drain_done`, then rings the condvar.
    drain_req: AtomicU64,
    drain_done: Mutex<u64>,
    drain_cv: Condvar,
    sink: Arc<dyn WatchSink>,
    chat_dir: PathBuf,
}

/// `wake.RoomWatch` (wake.py:660-786): tells the plane which room logs changed, whoever changed them. One thread and one
/// inotify fd for every seat, so an old timer's append wakes a wait the way a post here does, and a rotation's rename is
/// one more note. A room this fleetd wrote is noted twice, and the second look finds nothing.
///
/// gen5 sits on `fleetd_infra::wait::Waiter`, which owns the fd, the mask and the raw event-header unpack (the substrate's
/// `drain_inotify` is gen3's `_events` header loop, wake.py:722-739). What is left for this class is the room NAME an event
/// means ([`room_of`]) and the thread/lifecycle gen3's `_run`/`start`/`stop`/`drain` own. Because the substrate fuses
/// poll+read in a single-owner `wait`, the fd is owned by the thread alone (no second reader exists, so gen3's `_reading`
/// lock is not needed to guard a shared fd): `drain` asks that one thread for a zero-timeout pass and waits for it.
pub struct RoomWatch {
    chat_dir: PathBuf,
    shared: Arc<WatchShared>,
    /// The shared state with the sink installed; the `Arc<WatchShared>` the thread reads, built by `new`.
    waker: Mutex<Option<Waker>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl RoomWatch {
    pub fn new(chat_dir: impl Into<PathBuf>, sink: Arc<dyn WatchSink>) -> Self {
        let chat_dir = chat_dir.into();
        Self {
            shared: Arc::new(WatchShared {
                stop: AtomicBool::new(false),
                watched: AtomicBool::new(false),
                why: Mutex::new(None),
                drain_req: AtomicU64::new(0),
                drain_done: Mutex::new(0),
                drain_cv: Condvar::new(),
                sink,
                chat_dir: chat_dir.clone(),
            }),
            chat_dir,
            waker: Mutex::new(None),
            thread: Mutex::new(None),
        }
    }

    /// Whether the kernel's watch holds now (gen3 `plane.watched`). On gen5 this lives on the watch, because the read-side
    /// `WakePlane` carries no such field.
    pub fn watched(&self) -> bool {
        self.shared.watched.load(Ordering::SeqCst)
    }

    /// Why the watch does not hold, once it found it would not (gen3 `plane.watch_why`), else `None`.
    pub fn watch_why(&self) -> Option<String> {
        self.shared.why.lock().ok().and_then(|g| g.clone())
    }

    fn set_why(&self, why: Option<String>) {
        if let Ok(mut g) = self.shared.why.lock() { *g = why; }
    }

    fn fail_start(&self, why: String) -> bool {
        self.set_why(Some(why));
        self.shared.watched.store(false, Ordering::SeqCst);
        false
    }

    fn join_thread(&self) {
        if let Some(handle) = self.thread.lock().ok().and_then(|mut g| g.take()) {
            let _ = handle.join();
        }
    }

    /// `start` (wake.py:680-710): make the kernel tell this watch which room logs change. `-> whether it will.` When it
    /// won't, a hold's expiry still walks every room, and [`watch_why`](Self::watch_why) names the refusal (never silent).
    pub fn start(&self) -> bool {
        let mut waiter = match Waiter::new(READ_BYTES) {
            Ok(w) => w,
            Err(e) => return self.fail_start(format!("inotify is unavailable here ({})", crate::render::strerror(&e))),
        };
        let add_watch_err = |e: std::io::Error| {
            refused(&format!("inotify_add_watch({})", self.chat_dir.display()), Some(&e), "max_user_watches")
        };
        // The chat dir must exist to be watched (gen3 makedirs it 0700 first, wake.py:697).
        if let Err(e) = crate::store::ensure_dir_following_dangling_link(&self.chat_dir) {
            return self.fail_start(add_watch_err(e));
        }
        if let Err(e) = waiter.watch_dir(&self.chat_dir) {
            return self.fail_start(add_watch_err(e));
        }
        // The dm dir is watched too, but a missing one is tolerated and retried by the thread the first time a `dm` entry
        // under the root arrives (gen3's `dm_wd` retry, wake.py:733-735).
        let _ = waiter.watch_dir(&self.chat_dir.join("dm"));

        if let Ok(mut g) = self.waker.lock() { *g = Some(waiter.waker()); }
        self.shared.stop.store(false, Ordering::SeqCst);
        self.shared.watched.store(true, Ordering::SeqCst);
        self.set_why(None);

        let shared = self.shared.clone();
        let thread = std::thread::Builder::new().name("chat-roomwatch".into()).spawn(move || run_watch(waiter, shared)).ok();
        if let Ok(mut g) = self.thread.lock() { *g = thread; }
        true
    }

    /// `stop` (wake.py:712-727): end the watch thread and close the fd (the `Waiter` is dropped with the thread). A
    /// checkpoint (`seal`) is the plane's, not the watch's, so nothing is sealed here; the thread clears `watched` itself.
    pub fn stop(&self) {
        self.shared.watched.store(false, Ordering::SeqCst);
        self.shared.stop.store(true, Ordering::SeqCst);
        self.ring();
        self.join_thread();
    }

    /// `drain` (wake.py:767-775): note every event the kernel holds now. The kernel queues a room's event inside the write
    /// that made it, so after this a row whose append finished before the call is in the plane's stream: a wait that answers
    /// from `since` can't miss it. The fd is the thread's, so `drain` asks that thread for a zero-timeout pass and waits for
    /// it: the same "returning means noted" contract gen3 keeps by reading the fd under `_reading` on the caller's thread.
    pub fn drain(&self) {
        if !self.watched() { return; }
        let want = self.shared.drain_req.fetch_add(1, Ordering::SeqCst) + 1;
        self.ring();
        if let Ok(mut done) = self.shared.drain_done.lock() {
            while *done < want {
                let (g, timeout) = self.shared.drain_cv
                    .wait_timeout(done, std::time::Duration::from_secs(5))
                    .unwrap_or_else(|e| e.into_inner());
                done = g;
                if timeout.timed_out() { break; }
            }
        }
    }

    fn ring(&self) {
        if let Ok(g) = self.waker.lock() {
            if let Some(w) = g.as_ref() { let _ = w.wake(); }
        }
    }
}

impl Drop for RoomWatch {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.ring();
        self.join_thread();
    }
}

/// `wake._events`'s room name (wake.py:733-739): the room this directory entry means. The root dir names a room by its
/// `*.jsonl` stem; the `dm` dir names one by `dm-<stem>`. A dotfile is never a room; a file that is not `*.jsonl` is never
/// a room. `dm_missing` is gen3's `dm_wd < 0`: an entry named `dm` under the root then re-watches `<chat>/dm` instead of
/// naming a room.
pub fn room_of(dir_is_dm: bool, name: &str, dm_missing: bool) -> RoomEvent {
    if !dir_is_dm && name == "dm" && dm_missing {
        return RoomEvent::RetryDm;
    }
    if name.starts_with('.') || !name.ends_with(ROOM_SUFFIX) {
        return RoomEvent::Nothing;
    }
    let stem = &name[..name.len() - ROOM_SUFFIX.len()];
    let prefix = if dir_is_dm { "dm-" } else { "" };
    RoomEvent::Room(format!("{prefix}{stem}"))
}

/// What one directory entry under the watch means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoomEvent {
    /// The entry names this room.
    Room(String),
    /// An entry named `dm` under the root while the dm dir is unwatched: try to watch it again (gen3's `dm_wd` retry).
    RetryDm,
    /// The entry names no room (a dotfile, a non-`.jsonl` file, a bare directory event).
    Nothing,
}

fn dispatch_signals(waiter: &mut Waiter, signals: &[Signal], shared: &WatchShared, dm: &Path) {
    if note_signals(signals, shared, &shared.chat_dir, !waiter.watching(dm)) {
        // gen3 `_events` (wake.py:744-745): a `dm` entry under the root while the dm dir is unwatched re-watches it,
        // and notes any `*.jsonl` already written inside `dm` before the watch attached.
        watch_dm_and_note(waiter, dm, shared);
    }
}

/// The watch thread (gen3 `_run`, wake.py:777-786): wait on the kernel, note each room a signal names, note a loss on an
/// overflow, and complete a pending `drain` before going back to waiting.
fn run_watch(mut waiter: Waiter, shared: Arc<WatchShared>) {
    let dm = shared.chat_dir.join("dm");
    while !shared.stop.load(Ordering::SeqCst) {
        let Ok(signals) = waiter.wait(None) else {
            // gen3 `_run`: only a failed read is `_unwatched`; a stop just returns.
            unwatched(&shared);
            return;
        };
        dispatch_signals(&mut waiter, &signals, &shared, &dm);
        // A drain asked for before this pass: the waker brought us here, and the poll above already read the queue. One
        // more zero-timeout poll catches anything a write queued between the wake and now, then the pass is complete.
        let want = shared.drain_req.load(Ordering::SeqCst);
        let done = shared.drain_done.lock().map(|g| *g).unwrap_or(0);
        if want > done {
            if let Ok(more) = waiter.wait(Some(std::time::Duration::ZERO)) {
                dispatch_signals(&mut waiter, &more, &shared, &dm);
            }
            if let Ok(mut g) = shared.drain_done.lock() { *g = want; }
            shared.drain_cv.notify_all();
        }
    }
    // A stop (gen3 `_run` returning on its stop pipe): `stop` already cleared `watched`; nothing is lost.
    shared.watched.store(false, Ordering::SeqCst);
}

fn watch_dm_and_note(waiter: &mut Waiter, dm: &Path, shared: &WatchShared) {
    if waiter.watch_dir(dm).is_ok() {
        if let Ok(entries) = fs::read_dir(dm) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if let RoomEvent::Room(room) = room_of(true, &name, false) {
                    shared.sink.note(&room);
                }
            }
        }
    }
}

/// gen3 `_unwatched` (wake.py:748-753): the watch no longer tells, so the plane stops standing for it. Only when it stood.
fn unwatched(shared: &WatchShared) {
    if shared.watched.swap(false, Ordering::SeqCst) {
        if let Ok(mut g) = shared.why.lock() {
            *g = Some("the watch's read failed".to_string());
        }
        shared.sink.lost();
    }
}

/// Note every room `signals` names, and a loss on an overflow (gen3 `_read`'s loop, wake.py:756-765). Returns whether a
/// `dm` entry arrived under the root while the dm dir is unwatched, so the caller (who owns the fd) re-watches it.
fn note_signals(signals: &[Signal], shared: &WatchShared, chat_dir: &Path, dm_missing: bool) -> bool {
    let mut retry_dm = false;
    let dm_dir = chat_dir.join("dm");
    for signal in signals {
        match signal {
            Signal::Overflow => shared.sink.lost(),
            Signal::Dir { dir, name, .. } => {
                let Some(name) = name.as_ref().map(|n| n.to_string_lossy().to_string()) else {
                    continue;
                };
                let dir_is_dm = *dir == dm_dir;
                match room_of(dir_is_dm, &name, dm_missing) {
                    RoomEvent::Room(room) => shared.sink.note(&room),
                    RoomEvent::RetryDm => retry_dm = true,
                    RoomEvent::Nothing => {}
                }
            }
            _ => {}
        }
    }
    retry_dm
}

/// The restore-marker offsets, one per room file (device, inode) looked at, all dropped past `chat.wake_marks_max`.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let reading = fleetd_infra::heap::Reading::new("chat.wake.marks", "wake.rs:MARKS", "chat.wake_marks_max");
    let reading = match MARKS_MAX.load(Ordering::Relaxed) {
        0 => reading,
        max => reading.bound(max as usize),
    };
    vec![reading.read(marks(), |r, held| r.of(held.len(), held))]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::Row;
    use crate::store::ChatStore;

    fn temp_store(tag: &str) -> (std::path::PathBuf, ChatStore) {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-chat-wake-{tag}-{}",
            fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap())
        ));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        (dir, store)
    }

    /// A store whose settings override the catalog default (e.g. `chat.act_row_chars`), as the live resident reads it.
    fn temp_store_with(tag: &str, overrides: Value) -> (std::path::PathBuf, ChatStore) {
        let (dir, store) = temp_store(tag);
        fs::write(dir.join("settings.json"), serde_json::to_vec(&overrides).unwrap()).unwrap();
        (dir, store)
    }

    fn write_room(store: &ChatStore, room: &str, rows: &[Value]) {
        let mut body = Vec::new();
        for row in rows {
            body.extend_from_slice(&serde_json::to_vec(row).unwrap());
            body.push(b'\n');
        }
        fs::write(store.room_path(room), &body).unwrap();
    }

    /// 12-12: the census's hint named a room twice (the owed index's room and the same standing room), and scan_rooms
    /// listed it twice, so each pass read it twice and counted its rows twice.
    #[test]
    fn a_hint_naming_a_room_twice_lists_it_once() {
        let (dir, store) = temp_store("hint-twice");
        for room in ["main", "meld-x", "zeta"] {
            write_room(&store, room, &[json!({"id": "a"})]);
        }
        let hint: Vec<String> = ["main", "meld-x", "zeta", "meld-x"].map(String::from).to_vec();
        assert_eq!(scan_rooms(&store, "main", "seat-a", None, Some(&hint)), vec!["main", "meld-x", "zeta"]);
        let _ = fs::remove_dir_all(dir);
    }

    fn write_roster(store: &ChatStore, roster: Value) {
        fs::write(
            store.chat_dir.join(".roster.json"),
            serde_json::to_vec(&roster).unwrap(),
        )
        .unwrap();
    }

    fn row(v: Value) -> Row {
        v.as_object().cloned().unwrap()
    }

    /// 12-07 heap census: the marker offsets were held at a literal 4096 the census could not name. The bound is
    /// `chat.wake_marks_max`: past it every kept offset goes, and the census names the key.
    #[test]
    fn marker_offsets_are_held_to_chat_wake_marks_max() {
        let mut held = std::collections::HashMap::new();
        for ino in 0..5u64 {
            keep_mark(&mut held, (1, ino), None, 3);
            assert!(held.len() <= 3, "{held:?}");
        }
        keep_mark(&mut held, (1, 4), Some((9, "x".into())), 3);
        assert_eq!(held.get(&(1, 4)), Some(&Some((9, "x".to_string()))), "a kept file is replaced, not a clear");
        let (dir, store) = temp_store_with("marks-max", json!({"chat.wake_marks_max": 2}));
        assert_eq!(store.settings().usize("chat.wake_marks_max"), 2);
        let (ddir, default) = temp_store("marks-default");
        assert_eq!(default.settings().usize("chat.wake_marks_max"), 4096);
        let _ = fs::remove_dir_all(ddir);
        let kinds: Vec<String> = census().into_iter().map(|r| r.bound_kind).collect();
        assert_eq!(kinds, vec!["chat.wake_marks_max".to_string()]);
        let _ = fs::remove_dir_all(dir);
    }

    // ---- the restore marker and baseline (already-landed helpers; the tests bind them) ----

    #[test]
    fn the_restore_marker_id_is_gen3s_first_twelve_hex() {
        assert_eq!(marker_id("rebuild"), "7af3b4f9ec7a");
    }

    #[test]
    fn a_room_with_no_restore_marker_starts_at_zero() {
        let (dir, store) = temp_store("start");
        let (off, rid) = start(&store, "rebuild");
        assert_eq!((off, rid), (0, None), "no marker: the room's start");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_restore_marker_moves_the_start_past_its_own_row() {
        let (dir, store) = temp_store("mark");
        let mid = marker_id("rebuild");
        let row = json!({"id": mid, "ts": "2026-12-03T01:00:00Z", "from": "journal", "restored": 1, "text": "-- rows above were RESTORED --"});
        let mut body = serde_json::to_vec(&row).unwrap();
        body.push(b'\n');
        let after = json!({"id": "beef0001", "ts": "2026-12-03T01:01:00Z", "from": "alice", "text": "hi"});
        body.extend_from_slice(&serde_json::to_vec(&after).unwrap());
        body.push(b'\n');
        fs::write(store.room_path("rebuild"), &body).unwrap();
        let (off, rid) = start(&store, "rebuild");
        assert!(off > 0, "the start stands past the marker");
        assert_eq!(rid.as_deref(), Some(mid.as_str()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_baseline_at_start_is_not_the_baseline_at_end() {
        let (dir, store) = temp_store("baseline");
        let ts = crate::store::now_ts();
        write_room(&store, "rebuild", &[
            json!({"id":"abcd0000","ts":ts,"from":"alice","text":"row 0"}),
            json!({"id":"abcd0001","ts":ts,"from":"alice","text":"row 1"}),
            json!({"id":"abcd0002","ts":ts,"from":"alice","text":"row 2"}),
        ]);
        let at_start = baseline(&store, "rebuild", true, None).unwrap();
        let at_end = baseline(&store, "rebuild", false, None).unwrap();
        assert_eq!(at_start.get("off").and_then(Value::as_u64), Some(0));
        assert_eq!(
            at_end.get("off").and_then(Value::as_u64),
            Some(fs::metadata(store.room_path("rebuild")).unwrap().len())
        );
        assert_eq!(at_end.get("rid").and_then(Value::as_str), Some("abcd0002"));
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- delivery_line (wake.py:60-84) ----

    #[test]
    fn speaker_header_reads_the_owner_rail_service_label_and_peer() {
        // gen3's harness binds chat.owner_names=['owner']; the catalog default is empty, so bind it here too.
        let (dir, store) = temp_store_with("hdr", json!({"chat.owner_names": ["owner"]}));
        let st = store.settings();
        // gen3 run 2026-12-03: owner through his own tui door -> "" (no header).
        assert_eq!(
            speaker_header(&row(json!({"from":"owner","origin":"tui"})), &st),
            ""
        );
        // A foreign row is never his, whatever its from/origin (machine.owner_rail).
        assert_eq!(
            speaker_header(&row(json!({"from":"owner","origin":"tui","foreign":{"x":1}})), &st),
            crate::names::PEER_HEADER
        );
        // gen3 run: a SENDERS subsystem label -> the service header.
        assert_eq!(
            speaker_header(&row(json!({"from":"actuator-review"})), &st),
            crate::names::SERVICE_HEADER
        );
        // an ordinary seat -> the peer header.
        assert_eq!(speaker_header(&row(json!({"from":"alice"})), &st), crate::names::PEER_HEADER);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delivery_line_carries_an_ask_whole_and_a_plain_row_at_the_clip() {
        let (dir, store) = temp_store_with("line", json!({"chat.act_row_chars": 1500, "chat.owner_names": ["owner"]}));
        let st = store.settings();
        let names = vec!["seat-b".to_string()];
        // gen3 run 2026-12-03 (act_row_chars=1500), non-ask body 250 'y' -> a 250-byte clip envelope, 253 bytes with the
        // header, and it names the read that prints it whole.
        let peer = row(json!({"id":"p1","ts":"2026-12-03T01:00:00Z","from":"alice","text":"y".repeat(250)}));
        let d = delivery_line(&peer, "", "seat-b", &names, &st);
        assert_eq!(d.len(), 253, "the 200-byte clip plus the header spends it: {d:?}");
        assert!(d.ends_with("\u{2026} [fleet chat read --id p1 --full]"), "{d:?}");
        assert!(d.contains(crate::names::PEER_HEADER));
        // A true [ACT] ask of seat-b carries up to act_row_bytes (1500), not the 200 clip: gen3 run -> 1553 bytes.
        let act = row(json!({"id":"a1","ts":"2026-12-03T01:00:00Z","from":"alice","text":format!("@seat-b [ACT] {}", "x".repeat(2000))}));
        let da = delivery_line(&act, "", "seat-b", &names, &st);
        assert_eq!(da.len(), 1553, "an ask arrives whole: {da:?}");
        assert!(da.ends_with("\u{2026} [fleet chat read --id a1 --full]"));
        // an owner-rail row loses its header, so its body has the whole clip.
        let own = row(json!({"id":"o1","ts":"2026-12-03T01:00:00Z","from":"owner","origin":"tui","text":"z".repeat(250)}));
        let do_ = delivery_line(&own, " dm", "seat-b", &names, &st);
        assert_eq!(do_.len(), 256, "no header, so 200 clipped bytes + env: {do_:?}");
        assert!(do_.starts_with("[fleet chat dm \u{2192} seat-b @"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn act_row_bytes_never_sinks_below_the_clip() {
        // catalog default 1500; min in the catalog is 200. The floor is MAX_BYTES, so a 0 or tiny setting still clips at 200.
        let (dir, store) = temp_store("arb");
        assert_eq!(act_row_bytes(&store.settings()), 1500);
        let (dir2, store2) = temp_store_with("arb2", json!({"chat.act_row_chars": 200}));
        assert_eq!(act_row_bytes(&store2.settings()), crate::names::MAX_BYTES);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    // ---- room_of mirrors gen3 _events (wake.py:722-739) ----

    #[test]
    fn room_of_names_the_room_a_directory_entry_means() {
        // gen3 _events run 2026-12-03: root "main.jsonl" -> "main"; root dotfile / non-jsonl -> none; dm "seat-a.jsonl" -> "dm-seat-a".
        assert_eq!(room_of(false, "main.jsonl", false), RoomEvent::Room("main".into()));
        assert_eq!(room_of(false, ".roster.json", false), RoomEvent::Nothing);
        assert_eq!(room_of(false, "notes.txt", false), RoomEvent::Nothing);
        assert_eq!(room_of(true, "seat-a.jsonl", false), RoomEvent::Room("dm-seat-a".into()));
        // a bare `dm` entry under the root re-watches the dm dir only when it is unwatched (dm_wd < 0).
        assert_eq!(room_of(false, "dm", true), RoomEvent::RetryDm);
        assert_eq!(room_of(false, "dm", false), RoomEvent::Nothing);
    }

    // ---- _clean / _furthest / quiet_since_join / _joined_at / _born_after_join (wake.py:849-962) ----

    #[test]
    fn clean_drops_only_the_transient_held_and_done() {
        let got = clean(&row(json!({"off":5,"rid":"r","held":["a"],"done":["b"],"dev":1})));
        assert_eq!(got.get("held"), None);
        assert_eq!(got.get("done"), None);
        assert_eq!(got.get("off").and_then(Value::as_u64), Some(5));
        assert_eq!(got.get("rid").and_then(Value::as_str), Some("r"));
    }

    #[test]
    fn joined_of_reads_a_stamped_join_and_refuses_a_bool() {
        let r = row(json!({"runtime_sessions":{"s1":{"joined_at":1700000000.0},"s2":{"joined_at":true}}}));
        // gen3 run 2026-12-03: 1700000000.0 for a float; None for a bool; None for a session the row does not keep.
        assert_eq!(joined_of(Some(&r), Some("s1")), Some(1700000000.0));
        assert_eq!(joined_of(Some(&r), Some("s2")), None);
        assert_eq!(joined_of(Some(&r), Some("sX")), None);
        assert_eq!(joined_of(None, Some("s1")), None);
    }

    #[test]
    fn quiet_since_join_is_true_only_for_a_room_written_before_the_join() {
        let (dir, store) = temp_store("quiet");
        // A room written long ago, a join now -> quiet (nothing owed).
        write_room(&store, "old", &[json!({"id":"a1","ts":"2020-01-01T00:00:00Z","from":"alice","text":"hi"})]);
        // An mtime far in the past, so it reads "written before the join".
        let path = store.room_path("old");
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        fs::File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
        assert!(quiet_since_join(&store, "old", "seat-b", Some("s1"), Some(now_secs())));
        // A DM lane is never quiet.
        assert!(!quiet_since_join(&store, "dm-seat-b", "seat-b", Some("s1"), Some(now_secs())));
        // A room written after the join is not quiet.
        write_room(&store, "new", &[json!({"id":"n1","ts":"2026-12-03T01:00:00Z","from":"alice","text":"hi"})]);
        assert!(!quiet_since_join(&store, "new", "seat-b", Some("s1"), Some(now_secs() - 100_000.0)));
        // A room that is not a file is quiet (nothing to owe).
        assert!(quiet_since_join(&store, "absent", "seat-b", Some("s1"), Some(now_secs())));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn furthest_takes_the_highest_cursor_on_the_current_file() {
        let (dir, store) = temp_store("furthest");
        write_room(&store, "main", &[json!({"id":"m1","ts":"2026-12-03T01:00:00Z","from":"alice","text":"one"})]);
        use std::os::unix::fs::MetadataExt;
        let st = fs::metadata(store.room_path("main")).unwrap();
        let (dev, ino) = (st.dev(), st.ino());
        let set = |name: &str, off: u64| {
            fs::write(
                crate::cursor::cursor_dir(&store).join(name),
                serde_json::to_vec(&json!({"dev":dev,"ino":ino,"off":off,"rid":"m1","active":true,"base":0})).unwrap(),
            )
            .unwrap();
        };
        let files = ["main.cursor.seat-b-aaa", "main.cursor.seat-b-aaa.s1"];
        fs::create_dir_all(crate::cursor::cursor_dir(&store)).unwrap();
        set(files[0], 2);
        set(files[1], 9);
        let got = furthest(&store, "main", &files.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
        assert_eq!(got.get("off").and_then(Value::as_u64), Some(9), "the furthest stands");
        // A cursor naming another file is not taken when the room has no restore marker.
        let none = furthest(&store, "main", &["main.cursor.seat-b-aaa".to_string()]);
        assert!(none.is_none() || none.unwrap().get("off").and_then(Value::as_u64) == Some(2));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn born_after_join_is_true_only_for_a_room_created_after_the_join() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-chat-wake-born-{}",
            fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap())
        ));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        // A roster with a join stamp at 2026-12-02.
        write_roster(&store, json!({"seat-b": {"joined":"2026-12-02T00:00:00Z"}}));
        write_room(&store, "born", &[json!({"id":"b1","ts":"2026-12-04T00:00:00Z","from":"x","text":"a"})]);
        assert!(born_after_join(&store, "born", "seat-b"), "first row after the join");
        write_room(&store, "before", &[json!({"id":"bb1","ts":"2026-12-01T00:00:00Z","from":"x","text":"a"})]);
        assert!(!born_after_join(&store, "before", "seat-b"), "first row before the join");
        // No roster -> no join -> false.
        write_roster(&store, json!({}));
        assert!(!born_after_join(&store, "born", "seat-b"));
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- seat_view / seat_sessions / seat_files ----

    #[test]
    fn seat_files_lists_the_seats_own_and_its_kept_sessions() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-chat-wake-seatfiles-{}",
            fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap())
        ));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        write_roster(&store, json!({"seat-b": {"session":"s1","sessions":["s2"],"runtime_sessions":{"s3":{}}}}));
        // The seat's own file first, then sorted kept sessions.
        let files = seat_files(&store, "rj", "seat-b", Some("s4"), None);
        let own = crate::cursor::cursor_path(&store, "rj", "seat-b", None, false)
            .file_name().unwrap().to_string_lossy().to_string();
        assert_eq!(files.first(), Some(&own), "the seat's own file comes first");
        assert!(files.len() >= 4, "own + s1..s4: {files:?}");
        // seat_view reads the same ids and the join from one roster read.
        let (_joined, ids) = seat_view(&store, "seat-b", Some("s4"));
        assert_eq!(ids.first(), Some(&None));
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- init_cursor / _init_held (wake.py:1108-1173) ----

    #[test]
    fn init_cursor_baselines_at_the_end_and_returns_false() {
        let (dir, store) = temp_store("init-fresh");
        write_room(&store, "main", &[
            json!({"id":"m1","ts":"2026-12-03T01:00:00Z","from":"alice","text":"one"}),
            json!({"id":"m2","ts":"2026-12-03T01:00:01Z","from":"bob","text":"two"}),
        ]);
        // gen3 run 2026-12-03: a fresh session with no carried position baselines at the end and returns false.
        let inherited = init_cursor(&store, "main", "seat-b", Some("s1"), false, None).unwrap();
        assert!(!inherited, "a baselined-at-end position means the backlog does not flood it");
        let cur = crate::cursor::checked(&store, "main", "seat-b", Some("s1"), false).0.unwrap();
        assert_eq!(cur.get("rid").and_then(Value::as_str), Some("m2"), "stands at the room's last row");
        // The seat's own cursor is minted beside a named session's.
        assert!(crate::cursor::checked(&store, "main", "seat-b", None, false).0.is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn init_cursor_inherits_a_further_carried_position_and_returns_true() {
        let (dir, store) = temp_store("init-inherit");
        write_room(&store, "r", &[
            json!({"id":"a1","ts":"2026-12-03T01:00:00Z","from":"x","text":"a".repeat(10)}),
            json!({"id":"a2","ts":"2026-12-03T01:00:01Z","from":"x","text":"b".repeat(10)}),
        ]);
        use std::os::unix::fs::MetadataExt;
        let st = fs::metadata(store.room_path("r")).unwrap();
        fs::create_dir_all(crate::cursor::cursor_dir(&store)).unwrap();
        // The seat's own cursor at off 40; a new session s9 has none, so it is carried to the seat's position.
        fs::write(
            crate::cursor::cursor_path(&store, "r", "seat-b", None, false),
            serde_json::to_vec(&json!({"dev":st.dev(),"ino":st.ino(),"off":40,"rid":"a1","active":true,"base":0})).unwrap(),
        )
        .unwrap();
        // gen3 run 2026-12-03: the carried position (off 40, rid a1) is inherited and the call returns true.
        let inherited = init_cursor(&store, "r", "seat-b", Some("s9"), false, None).unwrap();
        assert!(inherited, "a carried position is an inheritance");
        let cur = crate::cursor::checked(&store, "r", "seat-b", Some("s9"), false).0.unwrap();
        assert_eq!(cur.get("off").and_then(Value::as_u64), Some(40));
        assert_eq!(cur.get("rid").and_then(Value::as_str), Some("a1"));
        let wake_cur = crate::cursor::checked(&store, "r", "seat-b", Some("s9"), true).0.unwrap();
        assert_eq!(wake_cur.get("off").and_then(Value::as_u64), Some(40));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn init_cursor_carries_a_further_position_over_an_existing_one() {
        // gen3 wake.py:1108-1113: an existing position stands, and `carried` is further than it, so the carried position is
        // inherited (delivery and wake) and the seat's own cursor is moved too — this is the branch `further()` decides.
        let (dir, store) = temp_store("init-further");
        write_room(&store, "r", &[
            json!({"id":"a1","ts":"2026-12-03T01:00:00Z","from":"x","text":"a".repeat(10)}),
            json!({"id":"a2","ts":"2026-12-03T01:00:01Z","from":"x","text":"b".repeat(10)}),
        ]);
        use std::os::unix::fs::MetadataExt;
        let st = fs::metadata(store.room_path("r")).unwrap();
        let len = st.len();
        fs::create_dir_all(crate::cursor::cursor_dir(&store)).unwrap();
        // The seat's own (no-session) cursor stands at the end of the room.
        fs::write(
            crate::cursor::cursor_path(&store, "r", "seat-b", None, false),
            serde_json::to_vec(&json!({"dev":st.dev(),"ino":st.ino(),"off":len,"rid":"a2","active":true,"base":0})).unwrap(),
        )
        .unwrap();
        // Session s9 already has a position at the START, which the carried end stands further than.
        fs::write(
            crate::cursor::cursor_path(&store, "r", "seat-b", Some("s9"), false),
            serde_json::to_vec(&json!({"dev":st.dev(),"ino":st.ino(),"off":0,"rid":null,"active":true,"base":0})).unwrap(),
        )
        .unwrap();
        // gen3 run 2026-12-03: the carried end (off len) is further than s9's own start, so it is inherited and the call is true.
        let inherited = init_cursor(&store, "r", "seat-b", Some("s9"), false, None).unwrap();
        assert!(inherited, "a carried position further than the existing one is an inheritance");
        let cur = crate::cursor::checked(&store, "r", "seat-b", Some("s9"), false).0.unwrap();
        assert_eq!(cur.get("off").and_then(Value::as_u64), Some(len), "s9 inherited the carried end, not its own start");
        assert_eq!(cur.get("rid").and_then(Value::as_str), Some("a2"));
        let wake_cur = crate::cursor::checked(&store, "r", "seat-b", Some("s9"), true).0.unwrap();
        assert_eq!(wake_cur.get("off").and_then(Value::as_u64), Some(len), "the wake cursor moved to the carried end too");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn init_cursor_places_a_native_join_where_the_room_stood_and_returns_true() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-chat-wake-initjoin-{}",
            fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap())
        ));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        write_room(&store, "rj", &[json!({"id":"j1","ts":"2026-12-03T01:00:00Z","from":"x","text":"a"})]);
        // A join stamped in the past; the room was written after it, so it stands at its end (all of it owed).
        write_roster(&store, json!({"seat-b": {"joined":"2026-12-02T00:00:00Z","runtime_sessions":{"s1":{"joined_at":1796300000.0}}}}));
        assert_eq!(joined_at(&store, "seat-b", Some("s1")), Some(1796300000.0));
        // gen3 run 2026-12-03: a native join places the room where it stood at the join and returns true.
        let inherited = init_cursor(&store, "rj", "seat-b", Some("s1"), false, None).unwrap();
        assert!(inherited, "a join-placed position is an inheritance");
        let cur = crate::cursor::checked(&store, "rj", "seat-b", Some("s1"), false).0.unwrap();
        assert_eq!(cur.get("off").and_then(Value::as_u64), Some(fs::metadata(store.room_path("rj")).unwrap().len()));
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- carried_quiet ----

    #[test]
    fn carried_quiet_is_true_only_when_the_furthest_stands_at_the_end() {
        let (dir, store) = temp_store("carried-quiet");
        write_room(&store, "r", &[json!({"id":"a1","ts":"2026-12-03T01:00:00Z","from":"x","text":"a"})]);
        use std::os::unix::fs::MetadataExt;
        let st = fs::metadata(store.room_path("r")).unwrap();
        fs::create_dir_all(crate::cursor::cursor_dir(&store)).unwrap();
        let name = "r.cursor.seat-b-at";
        // A cursor past the end: window from there is None (nothing owed) -> carried_quiet true.
        fs::write(
            crate::cursor::cursor_dir(&store).join(name),
            serde_json::to_vec(&json!({"dev":st.dev(),"ino":st.ino(),"off":st.len(),"rid":"a1","active":true,"base":0})).unwrap(),
        )
        .unwrap();
        assert!(carried_quiet(&store, "r", &[name.to_string()]), "the position stands at the end");
        // A cursor before the end (off 0 on a non-empty room): window is Some -> not quiet.
        let name2 = "r.cursor.seat-b-before";
        fs::write(
            crate::cursor::cursor_dir(&store).join(name2),
            serde_json::to_vec(&json!({"dev":st.dev(),"ino":st.ino(),"off":0,"rid":null,"active":true,"base":0})).unwrap(),
        )
        .unwrap();
        assert!(!carried_quiet(&store, "r", &[name2.to_string()]), "there is a row past it");
        // No files at all -> not quiet (nothing proven).
        assert!(!carried_quiet(&store, "r", &[]));
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- RoomWatch: refused text and the watch lifecycle ----

    #[test]
    fn refused_names_the_per_user_limit_it_counts_against() {
        // gen3 _refused (wake.py:649-657): the words name the limit and that it is counted per user across processes.
        let err = std::io::Error::from_raw_os_error(libc_enoent());
        let text = refused("inotify_init1", Some(&err), "max_user_instances");
        assert!(text.contains("fs.inotify.max_user_instances="), "{text:?}");
        assert!(text.contains("counted per user across all its processes"), "{text:?}");
        // A None errno still names it.
        let none = refused("inotify_add_watch(/x)", None, "max_user_watches");
        assert!(none.contains("no errno"), "{none:?}");
        assert!(none.contains("fs.inotify.max_user_watches="), "{none:?}");
    }

    fn libc_enoent() -> i32 {
        2
    }

    /// A sink that records what the watch noted, so a test proves the watch reported the room (not just that it built).
    struct Recorder {
        rooms: Mutex<Vec<String>>,
        lost: AtomicU64,
    }

    impl Recorder {
        fn new() -> Arc<Self> {
            Arc::new(Self { rooms: Mutex::new(Vec::new()), lost: AtomicU64::new(0) })
        }
        fn rooms(&self) -> Vec<String> {
            self.rooms.lock().unwrap().clone()
        }
    }

    impl WatchSink for Recorder {
        fn note(&self, room: &str) {
            self.rooms.lock().unwrap().push(room.to_string());
        }
        fn lost(&self) {
            self.lost.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn drain_until(watch: &RoomWatch, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            watch.drain();
            if pred() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn a_started_watch_notes_a_room_the_kernel_reports_and_stops_without_a_thread_left() {
        let (dir, _store) = temp_store("watch");
        let chat = dir.join("chat");
        fs::create_dir_all(chat.join("dm")).unwrap();
        let sink = Recorder::new();
        let watch = RoomWatch::new(&chat, sink.clone());
        assert!(watch.start(), "a fresh dir watches");
        assert!(watch.watched());
        assert_eq!(watch.watch_why(), None);
        // Write a room log; the kernel reports it and the thread notes it. A write is delivered on the next pass — drain
        // asks for one, which is exactly the contract: after drain returns, the write that finished before it is noted.
        write_room(&_store, "main", &[json!({"id":"w1","ts":"2026-12-03T01:00:00Z","from":"alice","text":"hi"})]);
        assert!(
            drain_until(&watch, || sink.rooms().iter().any(|r| r == "main")),
            "the write is noted: {:?}",
            sink.rooms()
        );
        // A DM room in the dm subdir is noted as dm-<stem>.
        let dmpath = chat.join("dm").join("seat-b.jsonl");
        fs::write(&dmpath, b"{\"id\":\"d1\"}\n").unwrap();
        assert!(
            drain_until(&watch, || sink.rooms().iter().any(|r| r == "dm-seat-b")),
            "the dm room is prefixed: {:?}",
            sink.rooms()
        );
        watch.stop();
        assert!(!watch.watched());
        // Dropping must not panic (the thread has already joined in stop).
        drop(watch);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dm_dir_made_after_start_is_watched_and_a_stop_loses_nothing() {
        // gen3 `_events` (wake.py:744-745): with no dm dir at start, the `dm` entry's arrival under the root re-watches it,
        // so a DM room written afterwards is noted. gen3 `_run` returns on stop without `_unwatched`: a stop is no loss.
        let (dir, _store) = temp_store("watch-dm-late");
        let chat = dir.join("chat");
        // temp_store makes chat/dm; this case starts without it.
        fs::remove_dir_all(chat.join("dm")).unwrap();
        let sink = Recorder::new();
        let watch = RoomWatch::new(&chat, sink.clone());
        assert!(watch.start(), "a fresh dir watches");
        fs::create_dir_all(chat.join("dm")).unwrap();
        // Drain synchronously processes the inotify CREATE for `dm` and attaches its watch.
        watch.drain();
        fs::write(chat.join("dm").join("seat-c.jsonl"), b"{\"id\":\"d2\"}\n").unwrap();
        assert!(
            drain_until(&watch, || sink.rooms().iter().any(|r| r == "dm-seat-c")),
            "the late dm dir is watched: {:?}",
            sink.rooms()
        );
        // Positive control: a room in the root is noted as before.
        write_room(&_store, "late", &[json!({"id":"w2","ts":"2026-12-03T01:00:00Z","from":"alice","text":"hi"})]);
        assert!(
            drain_until(&watch, || sink.rooms().iter().any(|r| r == "late")),
            "{:?}",
            sink.rooms()
        );
        watch.stop();
        assert_eq!(sink.lost.load(Ordering::SeqCst), 0, "a stop is not a lost watch");
        assert_eq!(watch.watch_why(), None, "a stop names no failure");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_watch_that_cannot_start_says_why_and_reports_not_watched() {
        // A chat path under a file (not a directory) cannot be created: start refuses and names the failure.
        let dir = std::env::temp_dir().join(format!(
            "fleetd-chat-wake-nowatch-{}",
            fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap())
        ));
        fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("blocker");
        fs::write(&blocker, b"x").unwrap();
        let bad = blocker.join("chat"); // parent is a file: create_dir_all fails
        let sink = Recorder::new();
        let watch = RoomWatch::new(&bad, sink.clone());
        assert!(!watch.start(), "a path under a file cannot be watched");
        assert!(!watch.watched());
        assert!(watch.watch_why().is_some(), "the refusal is named, never silent: {:?}", watch.watch_why());
        // drain on an unwatched watch is a no-op (returns at once, names nothing).
        watch.drain();
        assert!(sink.rooms().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    fn now_secs() -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    }
}
