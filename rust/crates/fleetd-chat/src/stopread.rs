
use crate::boundary;
use crate::cursor;
use crate::delivery;
use crate::deliverable;
use crate::names::canonical;
use crate::needs_act;
use crate::pending;
use crate::render::Row;
use crate::statkey::{self, Lru, Stamp};
use crate::store::{dm_room, seat_key, slug, ChatStore, DM_PREFIX};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// `stopclean.INBOX_LATCH`: the told-rows latch's kind.
pub const INBOX_LATCH: &str = "stopfp";
/// `stopclean.READ_STATES`: this seat's ack of either state releases a row from the stop.
pub const READ_STATES: [&str; 2] = ["done", "blocked"];
/// The told latch is one small JSON document; past this it is not read.
const LATCH_MAX_BYTES: u64 = 1 << 20;

/// One Stop's inbox read: the rows holding it, in `_order`, each with its room.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Pending {
    pub rows: Vec<(String, Row)>,
    /// Of `rows`, those whose addressees are another seat's (`pending::foreign`, the test `fleet chat ack` refuses by): id to the names the row shows.
    pub foreign: BTreeMap<String, String>,
    /// What this read could not read (a rooms listing, a room, a cursor, the roster), each named.
    pub unread: Vec<String>,
    /// Rooms whose unread tail was too long to count and whose owed record — the one `fleet chat pending` reads —
    /// named no row waiting for this seat: [`advance`] moves the seat's read position in each past that tail, so the
    /// next Stop does not count it again. A room with a waiting row, or whose record did not read, is not here.
    pub advance: Vec<String>,
}

/// `latch_path(room, seat, session, kind)`: `<chat>/<slug(room)>.<kind>.<seat key>[.<sid8>]`.
pub fn latch_path(store: &ChatStore, room: &str, seat: &str, session: Option<&str>, kind: &str) -> PathBuf {
    let name = format!("{}.{kind}.{}", slug(room), seat_key(seat));
    let name = match cursor::sid8(session) {
        Some(sid) if !sid.is_empty() => format!("{name}.{sid}"),
        _ => name,
    };
    store.chat_dir.join(name)
}

/// `_told(latch)`: the ids the told-rows latch holds, or None (no latch, unreadable, or not a list of ids).
pub fn told(store: &ChatStore, primary: &str, seat: &str, session: Option<&str>) -> Option<Vec<Value>> {
    let path = latch_path(store, primary, seat, session, INBOX_LATCH);
    // A latch over the bound is an Err (no tail read), so a read that answers is whole.
    let (bytes, _cut) = fleetd_infra::fs::read_no_follow(&path, LATCH_MAX_BYTES, false).ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    doc.get("ids").and_then(Value::as_array).cloned()
}

/// `_order`: the seat's lane, its primary room, its home (else main) and main first, then the rest by name.
fn order(rooms: &BTreeSet<String>, seat: &str, primary: &str, home: Option<&str>) -> Vec<String> {
    let mut pins: Vec<String> = Vec::new();
    for room in [dm_room(seat), primary.to_string(), home.unwrap_or("main").to_string(), "main".to_string()] {
        if rooms.contains(&room) && !pins.contains(&room) {
            pins.push(room);
        }
    }
    let rest: Vec<String> = rooms.iter().filter(|r| !pins.contains(r)).cloned().collect();
    pins.extend(rest);
    pins
}

fn held_starts(wakes: &[Option<Value>], dev: u64, ino: u64) -> BTreeSet<u64> {
    wakes
        .iter()
        .flatten()
        .filter_map(|w| w.get("held").and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(cursor::occurrence_parts)
        .filter(|(d, i, _)| (*d, *i) == (dev, ino))
        .map(|(_, _, off)| off)
        .collect()
}

/// Bounded stat-validated per-room memo (`stopclean._SEEN`).
const SEEN_MEMO_MAX: usize = 2048;

type SeenKey = (PathBuf, PathBuf, String, String, String);

/// Effective settings consulted by `stopread::pending` (`boundary::pending_rows`, `delivery`, `needs_act`, `wake`).
/// Keying `SeenStamp` on these values instead of raw `settings.json` mtime keeps `seen_memo` warm across unrelated
/// setting writes while invalidating immediately when any Stop-relevant setting changes.
#[derive(Clone, PartialEq, Eq)]
struct StopSettingsKey {
    scan_cap_bytes: usize,
    pair_room_addressed: bool,
    broadcast_lead_only: bool,
    broadcast_any_room: bool,
    broadcast_act_crosses_projects: bool,
    owner_names: Vec<String>,
    lean: bool,
}

impl StopSettingsKey {
    fn of(store: &ChatStore, s: &crate::settings::Settings) -> Self {
        Self {
            scan_cap_bytes: store.scan_cap_bytes,
            pair_room_addressed: crate::deliverable::PAIR_ROOM_ADDRESSED,
            broadcast_lead_only: s.flag("wake.broadcast_lead_only"),
            broadcast_any_room: true,
            broadcast_act_crosses_projects: true,
            owner_names: needs_act::owner_names(s),
            lean: s.flag("chat.lean"),
        }
    }

}

#[derive(Clone, PartialEq, Eq)]
struct SeenStamp {
    room: Option<Stamp>,
    deliv_cur: Option<Stamp>,
    wake_cur: Option<Stamp>,
    seat_deliv_cur: Option<Stamp>,
    seat_wake_cur: Option<Stamp>,
    ack: Option<Stamp>,
    settings_key: StopSettingsKey,
    roster: Option<Stamp>,
    names: Vec<String>,
}

struct SeenEntry {
    stamp: SeenStamp,
    rows: Vec<Row>,
}

#[derive(Default)]
struct SeenMemo {
    lru: Lru<SeenKey, SeenEntry>,
}

impl SeenMemo {
    fn get(&mut self, key: &SeenKey, stamp: &SeenStamp) -> Option<Vec<Row>> {
        let entry = self.lru.get_mut(key)?;
        if &entry.stamp != stamp {
            return None;
        }
        Some(entry.rows.clone())
    }

    fn insert(&mut self, key: SeenKey, stamp: SeenStamp, rows: Vec<Row>) {
        self.lru.insert(key, SeenEntry { stamp, rows }, SEEN_MEMO_MAX);
    }

}

fn seen_memo() -> &'static Mutex<SeenMemo> {
    static MEMO: OnceLock<Mutex<SeenMemo>> = OnceLock::new();
    MEMO.get_or_init(Default::default)
}

#[cfg(test)]
fn clear_seen_memo_for_rooms(store: &ChatStore, rooms: &[&str], seat: &str, session: &str) {
    let settings_root = fleetd_infra::fs::effective_settings_root(store.settings_root()).to_path_buf();
    if let Ok(mut memo) = seen_memo().lock() {
        for room in rooms {
            let key: SeenKey = (
                store.chat_dir.clone(),
                settings_root.clone(),
                (*room).to_string(),
                seat.to_string(),
                session.to_string(),
            );
            memo.lru.remove(&key);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn room_seen_stamp(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: &str,
    settings_key: &StopSettingsKey,
    roster_stamp: Option<Option<Stamp>>,
    names: &[String],
) -> Option<SeenStamp> {
    let roster = roster_stamp?;
    let room_s = statkey::settled_opt(&store.room_path(room))?;
    let deliv_cur = statkey::settled_opt(&cursor::cursor_path(store, room, seat, Some(session), false))?;
    let wake_cur = statkey::settled_opt(&cursor::cursor_path(store, room, seat, Some(session), true))?;
    let (seat_deliv_cur, seat_wake_cur) = if deliv_cur.is_none() {
        (
            statkey::settled_opt(&cursor::cursor_path(store, room, seat, None, false))?,
            statkey::settled_opt(&cursor::cursor_path(store, room, seat, None, true))?,
        )
    } else {
        (None, None)
    };
    let ack = statkey::settled_opt(&store.ack_path(room))?;
    Some(SeenStamp {
        room: room_s,
        deliv_cur,
        wake_cur,
        seat_deliv_cur,
        seat_wake_cur,
        ack,
        settings_key: settings_key.clone(),
        roster,
        names: names.to_vec(),
    })
}

fn cursor_at_eof(cur: &Value, st: &std::fs::Metadata) -> bool {
    let u64f = |k: &str| cur.get(k).and_then(Value::as_u64);
    (u64f("dev"), u64f("ino"), u64f("off")) == (Some(st.dev()), Some(st.ino()), Some(st.size()))
}

/// `_room_rows` split so the fast stat-only empty cases (at-EOF or no held wake rows) bypass the `_SEEN` memo lock.
enum RoomPlan {
    Empty,
    Scan { start: Option<Value>, keep: Option<BTreeSet<u64>> },
}

/// A room, cursor or listing that will not read is named in `unread` (fail closed), never passed as empty.
fn plan_room(store: &ChatStore, room: &str, seat: &str, session: &str, unread: &mut Vec<String>) -> RoomPlan {
    let st = match std::fs::symlink_metadata(store.room_path(room)) {
        Ok(st) if st.file_type().is_file() => st,
        Ok(_) => { unread.push(format!("room {room}: not a regular file")); return RoomPlan::Empty; }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return RoomPlan::Empty,
        Err(e) => { unread.push(format!("room {room}: {e}")); return RoomPlan::Empty; }
    };
    let check_cur = |who: Option<&str>, wake: bool, unread: &mut Vec<String>| -> Option<Option<Value>> {
        let (cur, fault) = cursor::checked(store, room, seat, who, wake);
        match fault {
            Some(f) => { unread.push(format!("room {room}: cursor {} ({})", f.kind, f.reason)); None }
            None => Some(cur),
        }
    };
    let Some(cur) = check_cur(Some(session), false, unread) else { return RoomPlan::Empty };
    if let Some(ref c) = cur {
        if cursor_at_eof(c, &st) {
            return RoomPlan::Empty;
        }
    }
    let (mut start, mut keep) = (None, None);
    if cur.is_none() && room.starts_with(DM_PREFIX) {
        let Some(seat_cur) = check_cur(None, false, unread) else { return RoomPlan::Empty };
        let same = seat_cur.as_ref().is_some_and(|c| {
            (c.get("dev").and_then(Value::as_u64), c.get("ino").and_then(Value::as_u64)) == (Some(st.dev()), Some(st.ino()))
        });
        start = Some(if same { seat_cur.unwrap_or_default() } else { json!({"dev": st.dev(), "ino": st.ino(), "off": 0}) });
    } else if cur.is_none() {
        let Some(w1) = check_cur(Some(session), true, unread) else { return RoomPlan::Empty };
        let Some(w2) = check_cur(None, true, unread) else { return RoomPlan::Empty };
        let held = held_starts(&[w1, w2], st.dev(), st.ino());
        if !held.is_empty() {
            let first = *held.iter().next().expect("held non-empty");
            (start, keep) = (Some(json!({"dev": st.dev(), "ino": st.ino(), "off": first})), Some(held));
        } else if let Some(at) = crate::wake::joined_at(store, seat, Some(session)) {
            // A seat with no read position and nothing held starts at its own start time: the room stood
            // where it was at the session's native join, read back by its rows' stamps.
            match crate::wake::baseline(store, room, false, Some(at as i64)) {
                Ok(base) => (start, keep) = (Some(Value::Object(base)), None),
                Err(e) => { unread.push(format!("room {room}: {e}")); return RoomPlan::Empty; }
            }
        } else {
            return RoomPlan::Empty;
        }
    }
    RoomPlan::Scan { start, keep }
}

/// `_holds`: does this row hold the stop? Not acked by this seat in a `READ_STATES`, needs an act, and it is the owner's,
/// or ack would accept it from this seat: it asks someone and none of them is another seat (`pending::foreign`, ack's test).
fn holds(law: &needs_act::Law<'_>, row: &Row, names: &[String], done: &BTreeMap<String, String>,
         keys: &BTreeMap<String, String>) -> bool {
    if row.get("from").and_then(Value::as_str) == Some(pending::ASK_CLOSE) {
        return false;
    }
    let rid = row.get("id").map(crate::render::py_str).unwrap_or_default();
    if done.get(&rid).is_some_and(|s| READ_STATES.contains(&s.as_str())) {
        return false;
    }
    let mut bare = row.clone();
    bare.insert("addressees".into(), Value::Array(Vec::new()));
    if !law.needs_act(&bare, names) {
        return false;
    }
    if law.owner_message(row) {
        return true;
    }
    let recips = pending::recipients(row, keys, false);
    !recips.is_empty() && !pending::foreign(&recips, names)
}

/// Whether no ack of this seat could clear the row (`AckGate::check` in `ackop.rs`): either it directly asks someone and none of them is one of `names` (`pending::foreign`, returning the addressee label), or it is unaddressed in a non-DM room (`recips.is_empty()` outside `DM_PREFIX`, returning `""`, where `AckGate::check` answers `AckAccess::Unaddressed`).
fn unackable_addressees(room: &str, row: &Row, names: &[String], keys: &BTreeMap<String, String>) -> Option<String> {
    let recips = pending::recipients(row, keys, false);
    if pending::foreign(&recips, names) {
        return Some(
            recips
                .iter()
                .map(|(_, shown)| crate::names::seat_label(shown))
                .collect::<Vec<_>>()
                .join("/"),
        );
    }
    if recips.is_empty() && !room.starts_with(DM_PREFIX) {
        return Some(String::new());
    }
    None
}

/// `_pending(seat, session, primary)`: [(room, row)] of the rows that hold this Stop, in `_order`. A room that will not
/// read holds nothing; a conversation with no chat session holds nothing.
pub fn pending(store: &ChatStore, seat: &str, session: Option<&str>, primary: &str) -> Pending {
    let Some(session) = session.filter(|s| !s.is_empty()) else {
        return Pending::default();
    };
    let settings = store.settings().snapshot();
    let law = needs_act::Law::of(&settings);
    let now = crate::readop::now_epoch();
    let (roster, failed) = crate::roster::roster_checked_shared(store);
    let sc = delivery::seat_scope_from_roster(&roster, seat, now);
    let mut names = deliverable::seat_names(seat, &sc);
    for alias in crate::roster::seat_all_aliases_with_roster(store, &roster, failed, seat, now) {
        if !alias.is_empty() && !names.iter().any(|n| n.eq_ignore_ascii_case(&alias)) {
            names.push(alias);
        }
    }
    if names.iter().all(|n| n.trim().is_empty()) {
        return Pending::default();
    }
    let canon_names: BTreeSet<String> = names.iter().filter_map(|n| canonical(n)).collect();
    let mut unread = Vec::new();
    let mut rooms: BTreeSet<String> = match crate::readop::rooms(store, false) {
        Ok(rooms) => rooms.into_iter().collect(),
        Err(e) => {
            unread.push(format!("the room list: {e}"));
            BTreeSet::new()
        }
    };
    let lane = dm_room(seat);
    match std::fs::symlink_metadata(store.room_path(&lane)) {
        Ok(_) => { rooms.insert(lane); }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => unread.push(format!("room {lane}: {e}")),
    }
    rooms.extend(crate::viewer::people_lanes(store, seat));
    if failed {
        unread.push("the roster".to_string());
    }
    let mut keys: BTreeMap<String, String> = roster.keys().filter_map(|k| canonical(k).map(|c| (c, k.clone()))).collect();
    for k in roster.keys() {
        for old in crate::roster::alias_names(k, &roster, now) {
            if let Some(c) = canonical(&old) {
                keys.entry(c).or_insert(old);
            }
        }
    }
    for n in &names {
        if let Some(c) = canonical(n) {
            keys.entry(c).or_insert_with(|| n.clone());
        }
    }
    let settings_root = fleetd_infra::fs::effective_settings_root(store.settings_root());
    let settings_key = StopSettingsKey::of(store, &settings);
    let roster_stamp = statkey::settled_opt(&store.chat_dir.join(".roster.json"));
    let mut out = Vec::new();
    let mut advance = Vec::new();
    // The owed record `fleet chat pending` reads for this seat, consulted once per Stop and only when a room's unread
    // tail is too long to count: `Err` is its fault, which holds every such room as unread, as before.
    let mut owed_record: Option<Result<(i64, Vec<crate::inbox::OwedRow>, i64), String>> = None;
    for room in order(&rooms, seat, primary, sc.home.as_deref()) {
        let RoomPlan::Scan { start, keep } = plan_room(store, &room, seat, session, &mut unread) else {
            continue;
        };
        let stamp = room_seen_stamp(store, &room, seat, session, &settings_key, roster_stamp, &names);
        let key: Option<SeenKey> = stamp.as_ref().map(|_| {
            (store.chat_dir.clone(), settings_root.to_path_buf(), room.clone(), seat.to_string(), session.to_string())
        });
        if let (Some(k), Some(st)) = (key.as_ref(), stamp.as_ref()) {
            if let Ok(mut memo) = seen_memo().lock() {
                if let Some(cached) = memo.get(k, st) {
                    out.extend(cached.into_iter().map(|row| (room.clone(), row)));
                    continue;
                }
            }
        }
        let (rows, read) = boundary::pending_rows_window(store, &settings, &room, seat, session, &sc, start, keep.as_ref());
        let whole = read == boundary::WindowRead::Whole;
        if read == boundary::WindowRead::Failed {
            unread.push(format!("room {room}: unread or truncated"));
        }
        let mut held: Vec<Row> = if rows.is_empty() {
            Vec::new()
        } else {
            let (done, _) = pending::ack_states_for_names(store, &room, &canon_names);
            rows.into_iter().filter(|row| holds(&law, row, &names, &done, &keys)).collect()
        };
        if read == boundary::WindowRead::Truncated {
            // The tail past the window's cap was never counted: ask the record `fleet chat pending` reads whether a
            // row there still waits for this seat. Nothing waits: the stop passes and the position moves past it
            // ([`advance`]). Something waits: it holds with the row's id. The record unreadable: held once, as today.
            let record = owed_record.get_or_insert_with(|| {
                crate::pending::Pending { store, settings: &settings }.comms_owed_rows(seat)
            });
            match record {
                Err(_) => unread.push(format!("room {room}: unread or truncated")),
                Ok((_, owed, _)) => {
                    let waiting: Vec<&crate::inbox::OwedRow> = owed.iter().filter(|o| o.room == room).collect();
                    if waiting.is_empty() {
                        advance.push(room.clone());
                    } else {
                        let counted: BTreeSet<String> = held.iter().filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_string)).collect();
                        held.extend(waiting.into_iter().filter(|o| !counted.contains(&o.id)).map(owed_row));
                    }
                }
            }
        }
        // Only a whole read is remembered: a room that would not read is read again at the next Stop.
        if let (true, Some(k), Some(st)) = (whole, key, stamp) {
            let post_key = StopSettingsKey::of(store, &store.settings().snapshot());
            if room_seen_stamp(store, &room, seat, session, &post_key, roster_stamp, &names).as_ref() == Some(&st) {
                if let Ok(mut memo) = seen_memo().lock() {
                    memo.insert(k, st, held.clone());
                }
            }
        }
        out.extend(held.into_iter().map(|row| (room.clone(), row)));
    }
    // What a wait brought into the session is shown, as a row this hold printed whole is (1-1: two rows held a turn's end
    // five minutes after the session's inbox had brought them and one was answered). The owner's own row still holds: some
    // waits only name it, and his words are never passed over on a wait's say.
    let handed = delivery::handed_ids(store, seat);
    out.retain(|(_, row)| needs_act::owner_message(row, &settings) || !row.get("id").and_then(Value::as_str).is_some_and(|id| handed.contains(id)));
    let mut foreign = BTreeMap::new();
    for (room, row) in &out {
        let rid = row.get("id").map(crate::render::py_str).unwrap_or_default();
        if let Some(label) = unackable_addressees(room, row, &names, &keys) {
            foreign.insert(rid, label);
        }
    }
    Pending { rows: out, unread, advance, foreign }
}

/// The hold-line row an owed-index row stands as: the id `fleet chat ack` ends it by, the sender and stamp the comms
/// read named, and its whole text when the index carried it. The record already judged the row owed and addressed;
/// the window's own `holds` cannot re-judge a row it never read (the record does not carry its `dm`/`rfrom` fields),
/// so the row joins the hold as the record wrote it — a row the record counts is never passed over.
fn owed_row(owe: &crate::inbox::OwedRow) -> Row {
    let mut m = Row::new();
    m.insert("id".into(), json!(owe.id));
    m.insert("from".into(), json!(owe.from));
    if let Some(at) = owe.at.filter(|at| *at >= 0) {
        m.insert("ts".into(), json!(crate::store::format_unix_ts(at as u64)));
    }
    if let Some(text) = &owe.text {
        m.insert("text".into(), json!(text));
    }
    m
}

/// The cursor image [`advance`] commits for a proven-empty tail: [`crate::wake::baseline`]'s end-of-room position
/// when it stands past `current`, else [`tail_end`]'s — baseline's tail window is `scan_cap_bytes`, so a room whose
/// last row is larger than the cap leaves it no complete row to stand on and it answers the room's start instead.
fn end_position(store: &ChatStore, room: &str, current: u64) -> crate::error::Result<Map<String, Value>> {
    let base = crate::wake::baseline(store, room, false, None)?;
    if base.get("off").and_then(Value::as_u64).unwrap_or(0) > current {
        return Ok(base);
    }
    tail_end(store, room)
}

/// The cursor image at the offset just past the room file's last newline — the end of its last complete row —
/// anchored on that row's id when the line reads. The backward scan is bounded; a file whose last newline lies
/// further back does not read here and keeps its position for the next Stop.
fn tail_end(store: &ChatStore, room: &str) -> crate::error::Result<Map<String, Value>> {
    use std::io::{Read, Seek, SeekFrom};
    const STEP: u64 = 1 << 20;
    const SCAN: u64 = 16 << 20;
    let path = store.room_path(room);
    let Some((mut fh, meta)) = fleetd_infra::fs::open_regular(&path)? else {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "room log is not a regular file").into());
    };
    let (dev, ino, ct) = (meta.dev(), meta.ino(), meta.ctime() * 1_000_000_000 + meta.ctime_nsec());
    let size = meta.size();
    let mut width = STEP.min(size.max(1));
    let (nl, buf, start) = loop {
        let start = size.saturating_sub(width);
        fh.seek(SeekFrom::Start(start))?;
        let mut buf = vec![0u8; (size - start) as usize];
        fh.read_exact(&mut buf)?;
        if let Some(p) = buf.iter().rposition(|b| *b == b'\n') {
            break (start + p as u64, buf, start);
        }
        if start == 0 || width >= SCAN.min(size) {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "room log holds no complete row in its tail").into());
        }
        width = (width * 2).min(SCAN).min(size);
    };
    let end = nl + 1;
    // The row ending at `nl`: the bytes after the newline before it. Its id anchors the cursor when the line began
    // inside the read and parses; a longer line leaves the position unanchored, as `wake::baseline`'s does.
    let rid = buf[..(nl - start) as usize].iter().rposition(|b| *b == b'\n')
        .map(|p| &buf[p + 1..(nl - start) as usize])
        .or_else(|| (start == 0).then(|| &buf[..(nl - start) as usize]))
        .and_then(|line| serde_json::from_slice::<Value>(line).ok())
        .and_then(|row| row.get("id").and_then(Value::as_str).map(str::to_string));
    let rid = rid.as_deref();
    Ok(cursor::state(dev, ino, end, rid, Some(ct), false, end, cursor::Anchor::Key(rid.unwrap_or(""))))
}

/// Spend the unread tail [`pending`] proved empty: move this seat's read position in each of `rooms` to the newest row
/// the room shows, so the next Stop does not count that tail again. Only the delivery cursor moves — the wake cursor
/// still rings on what the room writes next. A room whose cursors will not write keeps its position and is consulted
/// again at the next Stop.
pub fn advance(store: &ChatStore, seat: &str, session: Option<&str>, rooms: &[String]) {
    let Some(session) = session.filter(|s| !s.is_empty()) else { return };
    for room in rooms {
        let current = cursor::checked(store, room, seat, Some(session), false).0
            .and_then(|c| c.get("off").and_then(Value::as_u64)).unwrap_or(0);
        let Ok(end) = end_position(store, room, current) else { continue };
        let Ok(_held) = cursor::moving(store, room, seat, Some(session)) else { continue };
        let _ = cursor::commit(store, room, seat, Some(session), Some(end), None);
    }
}

#[cfg(test)]
mod failopen_hardening_tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let suffix = fleetd_infra::crypto::hex_encode(
                &fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0x44; 6]),
            );
            let dir = std::env::temp_dir().join(format!("fleet-failopen-stopread-{tag}-{suffix}"));
            fs::create_dir_all(dir.join("chat")).unwrap();
            fs::create_dir_all(dir.join("global")).unwrap();
            Self(dir)
        }

        fn store(&self) -> ChatStore {
            let store = ChatStore::new(self.0.join("chat"), self.0.join("global"));
            store.ensure_dirs().unwrap();
            store
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn plan_room_fails_closed_on_dangling_live_symlink_and_directory() {
        let scratch = Scratch::new("plan-room");
        let store = scratch.store();
        let real = scratch.0.join("real.jsonl");
        fs::write(&real, b"{\"id\":\"r1\",\"from\":\"bob\",\"text\":\"hi\"}\n").unwrap();
        symlink(scratch.0.join("missing.jsonl"), store.room_path("dangling")).unwrap();
        symlink(&real, store.room_path("live-sym")).unwrap();
        fs::create_dir_all(store.room_path("dir-room")).unwrap();

        for name in ["dangling", "live-sym", "dir-room"] {
            let mut unread = Vec::new();
            let plan = plan_room(&store, name, "alice", "sess-1", &mut unread);
            assert!(
                matches!(plan, RoomPlan::Empty),
                "non-regular room {name} must not produce a scan plan"
            );
            assert!(
                !unread.is_empty(),
                "non-regular room {name} must record an unread fault instead of failing open"
            );
        }

        let mut absent_unread = Vec::new();
        let absent_plan = plan_room(&store, "missing", "alice", "sess-1", &mut absent_unread);
        assert!(matches!(absent_plan, RoomPlan::Empty));
        assert!(absent_unread.is_empty(), "truly absent room must stay clean: {absent_unread:?}");
    }

    #[test]
    fn pending_fails_closed_on_dangling_dm_lane_symlink() {
        let scratch = Scratch::new("pending-dm");
        let store = scratch.store();
        fs::write(scratch.0.join("global").join("settings.json"), "{}").unwrap();
        fs::write(scratch.0.join("chat").join(".roster.json"), r#"{"alice": {}}"#).unwrap();
        let lane = dm_room("alice");
        symlink(scratch.0.join("missing-dm.jsonl"), store.room_path(&lane)).unwrap();

        let got = pending(&store, "alice", Some("sess-1"), "main");
        assert!(
            got.unread.iter().any(|u| u.contains(&lane)),
            "pending must report dangling DM lane symlink {lane} in unread, got {got:?}"
        );
    }
}

#[cfg(test)]
mod incremental_parity_tests {
    use super::*;
    use crate::cursor::Anchor;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;
    use std::time::Duration;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let suffix = fleetd_infra::crypto::hex_encode(
                &fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0x55; 6]),
            );
            let dir = std::env::temp_dir().join(format!("fleet-stopread-inc-{tag}-{suffix}"));
            fs::create_dir_all(dir.join("chat")).unwrap();
            fs::create_dir_all(dir.join("global")).unwrap();
            Self(dir)
        }

        fn store(&self) -> ChatStore {
            let store = ChatStore::new(self.0.join("chat"), self.0.join("global"));
            store.ensure_dirs().unwrap();
            store
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn rchar() -> u64 {
        let io = fs::read_to_string("/proc/thread-self/io").expect("/proc/thread-self/io");
        io.lines()
            .find_map(|l| l.strip_prefix("rchar:"))
            .and_then(|v| v.trim().parse().ok())
            .expect("rchar line")
    }

    fn write_eof_cursor(store: &ChatStore, room: &str, seat: &str, session: &str) {
        let path = store.room_path(room);
        let st = fs::metadata(&path).unwrap();
        let state = cursor::state(st.dev(), st.ino(), st.size(), None, None, false, 0, Anchor::Start);
        let cp = cursor::cursor_path(store, room, seat, Some(session), false);
        if let Some(p) = cp.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(&cp, serde_json::to_vec(&state).unwrap()).unwrap();
    }

    fn append_line(path: &std::path::Path, row: &Value) {
        let mut fh = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
        writeln!(fh, "{row}").unwrap();
    }

    fn append_noise(path: &std::path::Path, room: &str, count: usize, pad_len: usize, base_id: u64) {
        let mut fh = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
        let pad = "n".repeat(pad_len);
        for i in 0..count {
            let row = json!({
                "id": format!("{:012x}", base_id + i as u64),
                "ts": "2026-12-18T10:00:00Z",
                "from": "bob",
                "text": format!("@charlie chatter-{room}-{i} {pad}"),
            });
            writeln!(fh, "{row}").unwrap();
        }
    }

    fn cold_pending(store: &ChatStore, rooms: &[&str], seat: &str, session: &str, primary: &str) -> Pending {
        clear_seen_memo_for_rooms(store, rooms, seat, session);
        pending(store, seat, Some(session), primary)
    }

    #[test]
    fn unchanged_room_settled_and_racy_matches_cold_scan() {
        let scratch = Scratch::new("unchanged");
        let store = scratch.store();
        fs::write(scratch.0.join("global").join("settings.json"), "{}").unwrap();
        fs::write(
            scratch.0.join("chat").join(".roster.json"),
            r#"{"alice":{"home_room":"alpha"},"bob":{},"charlie":{}}"#,
        )
        .unwrap();

        let alpha = store.room_path("alpha");
        append_noise(&alpha, "alpha", 1, 32, 0x1000);
        write_eof_cursor(&store, "alpha", "alice", "sess-a");
        append_noise(&alpha, "alpha", 120, 1_500, 0x2000);
        append_line(
            &alpha,
            &json!({
                "id": "aa0000000001",
                "ts": "2026-12-18T10:01:00Z",
                "from": "bob",
                "text": "@alice [ACT] hold on unchanged room",
            }),
        );

        // Inside statkey::RACY_NS: warm repeat must match cold scan.
        let first_racy = pending(&store, "alice", Some("sess-a"), "alpha");
        let second_racy = pending(&store, "alice", Some("sess-a"), "alpha");
        let cold_racy = cold_pending(&store, &["alpha"], "alice", "sess-a", "alpha");
        assert_eq!(first_racy, cold_racy);
        assert_eq!(second_racy, cold_racy);

        // Past statkey::RACY_NS: the settled memo must also match cold scan.
        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));
        let settled_warm = pending(&store, "alice", Some("sess-a"), "alpha");
        let settled_repeat = pending(&store, "alice", Some("sess-a"), "alpha");
        let settled_cold = cold_pending(&store, &["alpha"], "alice", "sess-a", "alpha");
        assert_eq!(settled_warm, settled_cold);
        assert_eq!(settled_repeat, settled_cold);
    }

    #[test]
    fn appended_rows_match_cold_scan() {
        let scratch = Scratch::new("append-delta");
        let store = scratch.store();
        fs::write(scratch.0.join("global").join("settings.json"), "{}").unwrap();
        fs::write(
            scratch.0.join("chat").join(".roster.json"),
            r#"{"alice":{"home_room":"work"},"bob":{},"charlie":{}}"#,
        )
        .unwrap();

        let room_path = store.room_path("work");
        append_noise(&room_path, "work", 1, 32, 0x3000);
        write_eof_cursor(&store, "work", "alice", "sess-inc");
        append_noise(&room_path, "work", 200, 1_500, 0x4000);

        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));
        let warm = pending(&store, "alice", Some("sess-inc"), "work");
        assert!(warm.rows.is_empty());

        // Append one holding row.
        append_line(
            &room_path,
            &json!({
                "id": "bb0000000001",
                "ts": "2026-12-18T10:05:00Z",
                "from": "bob",
                "text": "@alice [ACT] incremental delta row 1",
            }),
        );
        let after_one = pending(&store, "alice", Some("sess-inc"), "work");
        let cold_one = cold_pending(&store, &["work"], "alice", "sess-inc", "work");
        assert_eq!(after_one, cold_one);
        assert_eq!(after_one.rows.len(), 1);
        assert_eq!(after_one.rows[0].1.get("id").and_then(Value::as_str), Some("bb0000000001"));

        // Append a second row (still inside RACY_NS).
        append_line(
            &room_path,
            &json!({
                "id": "bb0000000002",
                "ts": "2026-12-18T10:06:00Z",
                "from": "bob",
                "text": "@alice [ACT] incremental delta row 2",
            }),
        );
        let after_two = pending(&store, "alice", Some("sess-inc"), "work");
        let cold_two = cold_pending(&store, &["work"], "alice", "sess-inc", "work");
        assert_eq!(after_two, cold_two);
        assert_eq!(after_two.rows.len(), 2);
    }

    #[test]
    fn truncated_rewritten_and_rotated_rooms_reload_full_and_match_cold_scan() {
        let scratch = Scratch::new("truncate-rewrite-rotate");
        let store = scratch.store();
        fs::write(scratch.0.join("global").join("settings.json"), "{}").unwrap();
        fs::write(
            scratch.0.join("chat").join(".roster.json"),
            r#"{"alice":{"home_room":"rot"},"bob":{},"charlie":{}}"#,
        )
        .unwrap();

        let room_path = store.room_path("rot");
        let seed_line = serde_json::to_string(&json!({
            "id": "cc0000000000",
            "ts": "2026-12-18T10:00:00Z",
            "from": "bob",
            "text": "@charlie seed",
        }))
        .unwrap();
        fs::write(&room_path, format!("{seed_line}\n")).unwrap();
        write_eof_cursor(&store, "rot", "alice", "sess-rot");
        let row_a = serde_json::to_string(&json!({
            "id": "cc0000000001",
            "ts": "2026-12-18T10:01:00Z",
            "from": "bob",
            "text": "@alice [ACT] first-version-payload-xxxx",
        }))
        .unwrap();
        let row_b = serde_json::to_string(&json!({
            "id": "cc0000000002",
            "ts": "2026-12-18T10:02:00Z",
            "from": "bob",
            "text": "@alice [ACT] extra-row-before-truncation",
        }))
        .unwrap();
        append_line(&room_path, &serde_json::from_str::<Value>(&row_a).unwrap());
        append_line(&room_path, &serde_json::from_str::<Value>(&row_b).unwrap());

        // Populate warm cache.
        let initial = pending(&store, "alice", Some("sess-rot"), "rot");
        assert_eq!(initial.rows.len(), 2);

        // 1. Same-inode truncation (shorter file): must invalidate tail cache and reload cleanly.
        fs::write(&room_path, format!("{seed_line}\n{row_a}\n")).unwrap();
        let after_trunc = pending(&store, "alice", Some("sess-rot"), "rot");
        let cold_trunc = cold_pending(&store, &["rot"], "alice", "sess-rot", "rot");
        assert_eq!(after_trunc, cold_trunc);
        assert_eq!(after_trunc.rows.len(), 1);
        assert_eq!(after_trunc.rows[0].1.get("id").and_then(Value::as_str), Some("cc0000000001"));

        // 2. Same-inode, same-size rewrite with different content: probe/timestamp must invalidate.
        let row_a_same_len = serde_json::to_string(&json!({
            "id": "cc0000000009",
            "ts": "2026-12-18T10:01:00Z",
            "from": "bob",
            "text": "@alice [ACT] other-version-payload-yyyy",
        }))
        .unwrap();
        assert_eq!(row_a.len(), row_a_same_len.len());
        fs::write(&room_path, format!("{seed_line}\n{row_a_same_len}\n")).unwrap();
        let after_rewrite = pending(&store, "alice", Some("sess-rot"), "rot");
        let cold_rewrite = cold_pending(&store, &["rot"], "alice", "sess-rot", "rot");
        assert_eq!(after_rewrite, cold_rewrite);
        assert_eq!(after_rewrite.rows.len(), 1);
        assert_eq!(after_rewrite.rows[0].1.get("id").and_then(Value::as_str), Some("cc0000000009"));

        // 3. Atomic rotation (new inode via rename): must invalidate and reload cleanly.
        let tmp = scratch.0.join("rot.new");
        let rotated_row = json!({
            "id": "cc00000000aa",
            "ts": "2026-12-18T10:09:00Z",
            "from": "bob",
            "text": "@alice [ACT] after atomic rotation",
        });
        fs::write(&tmp, format!("{rotated_row}\n")).unwrap();
        fs::rename(&tmp, &room_path).unwrap();
        let after_rotate = pending(&store, "alice", Some("sess-rot"), "rot");
        let cold_rotate = cold_pending(&store, &["rot"], "alice", "sess-rot", "rot");
        assert_eq!(after_rotate, cold_rotate);
        assert_eq!(after_rotate.rows.len(), 1);
        assert_eq!(after_rotate.rows[0].1.get("id").and_then(Value::as_str), Some("cc00000000aa"));
    }

    #[test]
    fn acked_and_unacked_acts_parity_with_zero_ack_acts_clones() {
        let scratch = Scratch::new("ack-parity");
        let store = scratch.store();
        fs::write(scratch.0.join("global").join("settings.json"), "{}").unwrap();
        fs::write(
            scratch.0.join("chat").join(".roster.json"),
            r#"{"alice":{"home_room":"acks"},"bob":{}}"#,
        )
        .unwrap();

        let room_path = store.room_path("acks");
        append_noise(&room_path, "acks", 1, 16, 0x5000);
        write_eof_cursor(&store, "acks", "alice", "sess-ack");
        append_line(
            &room_path,
            &json!({"id": "dd0000000005", "ts": "2026-12-18T10:00:00Z", "from": pending::ASK_CLOSE, "text": "@alice [ACT] ask-close state-change notice"}),
        );
        for (id, body) in [
            ("dd0000000001", "@alice [ACT] row cleared by ledger done"),
            ("dd0000000002", "@alice [ACT] row cleared by ledger blocked"),
            ("dd0000000003", "@alice [ACT] row stays pending"),
            ("dd0000000004", "@alice [ACT] row cleared by inline ack"),
        ] {
            append_line(
                &room_path,
                &json!({"id": id, "ts": "2026-12-18T10:00:00Z", "from": "bob", "text": body}),
            );
        }
        let ack_path = store.ack_path("acks");
        if let Some(p) = ack_path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        append_line(
            &ack_path,
            &json!({"row": "dd0000000001", "seat": "alice", "state": "done", "ts": "2026-12-18T10:02:00Z"}),
        );
        append_line(
            &ack_path,
            &json!({"row": "dd0000000002", "seat": "alice", "state": "blocked", "ts": "2026-12-18T10:02:01Z"}),
        );

        append_line(
            &ack_path,
            &json!({"row": "dd0000000004", "seat": "alice", "state": "done", "ts": "2026-12-18T10:02:02Z"}),
        );

        let warm = pending(&store, "alice", Some("sess-ack"), "acks");
        let cold = cold_pending(&store, &["acks"], "alice", "sess-ack", "acks");
        assert_eq!(warm, cold);
        let ids: Vec<&str> = warm
            .rows
            .iter()
            .filter_map(|(_, r)| r.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(ids, vec!["dd0000000003"]);
    }

    #[test]
    fn seen_memo_survives_unrelated_settings_write_and_invalidates_on_relevant() {
        let scratch = Scratch::new("settings-key-memo");
        let store = scratch.store();
        let settings_path = scratch.0.join("global").join("settings.json");
        fs::write(&settings_path, serde_json::to_vec(&json!({"beacons.undrained_s": 600})).unwrap()).unwrap();
        fs::write(scratch.0.join("chat").join(".roster.json"), serde_json::to_vec(&json!({"alice": {"home_room": "main"}, "carol": {}})).unwrap()).unwrap();

        let room_path = store.room_path("main");
        append_noise(&room_path, "main", 1, 16, 0x8000);
        write_eof_cursor(&store, "main", "alice", "sess-sk");
        append_noise(&room_path, "main", 200, 1_500, 0x9000);
        append_line(
            &room_path,
            &json!({"id": "ff0000000001", "ts": "2026-12-18T10:15:00Z", "from": "carol", "origin": "approved-window", "text": "please answer this"}),
        );
        let room_size = fs::metadata(&room_path).unwrap().size();
        assert!(room_size > 200_000, "fixture room must be > 200 KB, got {room_size}");

        let _s1 = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));
        let warm = pending(&store, "alice", Some("sess-sk"), "main");
        assert!(warm.rows.is_empty(), "carol is not owner yet: {warm:?}");

        // Unrelated setting write (both racy and settled) must hit seen_memo without re-reading the room log.
        fs::write(&settings_path, serde_json::to_vec(&json!({"beacons.undrained_s": 999})).unwrap()).unwrap();
        let b0 = rchar();
        let racy = pending(&store, "alice", Some("sess-sk"), "main");
        let d_racy = rchar() - b0;
        assert!(racy.rows.is_empty());
        assert!(d_racy < 32_768, "unrelated settings write (racy) must hit seen_memo, read {d_racy} B");

        let _s2 = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));
        let b1 = rchar();
        let settled = pending(&store, "alice", Some("sess-sk"), "main");
        let d_settled = rchar() - b1;
        assert!(settled.rows.is_empty());
        assert!(d_settled < 32_768, "unrelated settings write (settled) must hit seen_memo, read {d_settled} B");

        // Relevant setting change (chat.owner_names adds carol) must invalidate seen_memo immediately.
        fs::write(&settings_path, serde_json::to_vec(&json!({"beacons.undrained_s": 999, "chat.owner_names": ["carol"]})).unwrap()).unwrap();
        let after = pending(&store, "alice", Some("sess-sk"), "main");
        let ids: Vec<&str> = after.rows.iter().filter_map(|(_, r)| r.get("id").and_then(Value::as_str)).collect();
        assert_eq!(ids, vec!["ff0000000001"], "relevant chat.owner_names change must invalidate seen_memo");
    }
}
