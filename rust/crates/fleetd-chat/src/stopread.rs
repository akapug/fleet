//! gen3 `fleetd/hooks/stopclean.py`'s inbox reads, as duty 9 serves them to the Stop guard: the rows that hold this Stop
//! (`_pending`, `_room_rows`, `_order`, `_holds`) and the told latch (`_told`, `latch_path`). Read-only: nothing here
//! moves a cursor or writes a latch. The Stop-reads ledger (duty 6) records what one Stop read from here, once its
//! answer has left.
//!
//! FLOORS (each reads no less than gen3's guard would, and holds no row gen3's would not):
//!  - No owed index runs in gen5 (`owedindex.rooms_for`): every listed room and the seat's DM lane is a candidate, and a
//!    room whose session cursor stands at its end is passed without a read. The index's mark only narrowed the window: a
//!    DM lane with no cursor reads from its start, not from the first row filed for the seat.
//!  - Settled per-room `_SEEN` memo: once a room log, its delivery/wake cursors, ack ledger, settings, and roster are
//!    all settled past `statkey::RACY_NS`, repeat Stops reuse its holding rows until any input stat changes.

use crate::boundary;
use crate::cursor;
use crate::delivery;
use crate::deliverable;
use crate::names::canonical;
use crate::needs_act;
use crate::pending;
use crate::render::{ack_ids, Row};
use crate::statkey::{self, Stamp};
use crate::store::{dm_room, seat_key, slug, ChatStore, DM_PREFIX};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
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
    /// What this read could not read (a rooms listing, a room, a cursor, the roster), each named. gen3's `_pending` let
    /// such a room hold nothing; the Stop guard reads a non-empty list as UNREAD, never as an empty inbox (12-07).
    pub unread: Vec<String>,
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
    // A latch over the bound is an Err (no tail read), so a read that answers is whole. Until 12-07 this read the
    // `cut` flag as "whole" and so never answered: every Stop-read row logged `told` null.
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

/// `_owed_start`: where a session with no cursor in a room stands, from the rows its wake cursors hold for the hook. ->
/// (a cursor at the first held row, the held rows' offsets), or None when nothing is held.
fn owed_start(wakes: &[Option<Value>], dev: u64, ino: u64) -> Option<(Value, BTreeSet<u64>)> {
    let starts: BTreeSet<u64> = wakes
        .iter()
        .flatten()
        .filter_map(|w| w.get("held").and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(cursor::occurrence_parts)
        .filter(|(d, i, _)| (*d, *i) == (dev, ino))
        .map(|(_, _, off)| off)
        .collect();
    let first = *starts.first()?;
    Some((json!({"dev": dev, "ino": ino, "off": first}), starts))
}

/// Bounded stat-validated per-room memo (`stopclean._SEEN`).
const SEEN_MEMO_MAX: usize = 2048;

type SeenKey = (PathBuf, PathBuf, String, String, String);

#[derive(Clone, PartialEq, Eq)]
struct SeenStamp {
    room: Option<Stamp>,
    deliv_cur: Option<Stamp>,
    wake_cur: Option<Stamp>,
    seat_deliv_cur: Option<Stamp>,
    seat_wake_cur: Option<Stamp>,
    ack: Option<Stamp>,
    settings: Option<Stamp>,
    roster: Option<Stamp>,
    names: Vec<String>,
}

struct SeenEntry {
    tick: u64,
    stamp: SeenStamp,
    rows: Vec<Row>,
}

#[derive(Default)]
struct SeenMemo {
    tick: u64,
    entries: HashMap<SeenKey, SeenEntry>,
}

impl SeenMemo {
    fn get(&mut self, key: &SeenKey, stamp: &SeenStamp) -> Option<Vec<Row>> {
        let entry = self.entries.get_mut(key)?;
        if &entry.stamp != stamp {
            return None;
        }
        self.tick = self.tick.wrapping_add(1);
        entry.tick = self.tick;
        Some(entry.rows.clone())
    }

    fn insert(&mut self, key: SeenKey, stamp: SeenStamp, rows: Vec<Row>) {
        if !self.entries.contains_key(&key) && self.entries.len() >= SEEN_MEMO_MAX {
            if let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.entries.insert(key, SeenEntry { tick: self.tick, stamp, rows });
    }
}

fn seen_memo() -> &'static Mutex<SeenMemo> {
    static MEMO: OnceLock<Mutex<SeenMemo>> = OnceLock::new();
    MEMO.get_or_init(Default::default)
}

#[allow(clippy::too_many_arguments)]
fn room_seen_stamp(
    store: &ChatStore,
    room: &str,
    seat: &str,
    session: &str,
    settings_stamp: Option<Option<Stamp>>,
    roster_stamp: Option<Option<Stamp>>,
    names: &[String],
) -> Option<SeenStamp> {
    let settings = settings_stamp?;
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
        settings,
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
        let Some((s, k)) = owed_start(&[w1, w2], st.dev(), st.ino()) else { return RoomPlan::Empty };
        (start, keep) = (Some(s), Some(k));
    }
    RoomPlan::Scan { start, keep }
}

/// `_holds`: does this row hold the stop? Not acked by this seat in a `READ_STATES`, needs an act, and it is the owner's,
/// or ack would accept it from this seat: it asks someone and none of them is another seat (`pending::foreign`, ack's test).
fn holds(law: &needs_act::Law<'_>, row: &Row, names: &[String], done: &BTreeMap<String, String>,
         keys: &BTreeMap<String, String>) -> bool {
    let rid = row.get("id").map(crate::render::py_str).unwrap_or_default();
    if done.get(&rid).is_some_and(|s| READ_STATES.contains(&s.as_str())) {
        return false;
    }
    let mut bare = row.clone();
    bare.insert("addressees".into(), Value::Array(Vec::new()));
    if !law.needs_act(&bare, names) {
        return false;
    }
    if law.owner_rail(row) {
        return true;
    }
    // Urgency never widens who a row is for (gen3 stopclean.py 74181c2874, 12-05; gen3 stopguard.rs 647e9d994f, 12-01): this
    // port carried the urgent exemption those deleted, so a pool pass to @ocgo-example-nu-ds41f whose body said "FAILed" held
    // fleet-seats-expert's Stop as "Unread for you" while ack refused it as another seat's (12-12, row 104d850f).
    let recips = pending::recipients(row, keys, false);
    !recips.is_empty() && !pending::foreign(&recips, names)
}

/// `_pending(seat, session, primary)`: [(room, row)] of the rows that hold this Stop, in `_order`. A room that will not
/// read holds nothing; a conversation with no chat session holds nothing.
pub fn pending(store: &ChatStore, seat: &str, session: Option<&str>, primary: &str) -> Pending {
    let Some(session) = session.filter(|s| !s.is_empty()) else {
        return Pending::default();
    };
    let settings = store.settings();
    let law = needs_act::Law::of(&settings);
    let sc = delivery::seat_scope(store, seat);
    let names = deliverable::seat_names(seat, &sc);
    if names.iter().all(|n| n.trim().is_empty()) {
        return Pending::default();
    }
    let canon = canonical(seat).unwrap_or_else(|| seat.to_string());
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
    let (roster, failed) = crate::roster::roster_checked_shared(store);
    if failed {
        unread.push("the roster".to_string());
    }
    let keys: BTreeMap<String, String> = roster.keys().filter_map(|k| canonical(k).map(|c| (c, k.clone()))).collect();
    let settings_root = fleetd_infra::fs::effective_settings_root(store.settings_root());
    let settings_stamp = statkey::settled_opt(&settings_root.join("settings.json"));
    let roster_stamp = statkey::settled_opt(&store.chat_dir.join(".roster.json"));
    let mut out = Vec::new();
    for room in order(&rooms, seat, primary, sc.home.as_deref()) {
        let RoomPlan::Scan { start, keep } = plan_room(store, &room, seat, session, &mut unread) else {
            continue;
        };
        let stamp = room_seen_stamp(store, &room, seat, session, settings_stamp, roster_stamp, &names);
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
        let (rows, whole) = boundary::pending_rows(store, &settings, &room, seat, session, &sc, start, keep.as_ref());
        if !whole {
            unread.push(format!("room {room}: unread or truncated"));
        }
        let held: Vec<Row> = if rows.is_empty() {
            Vec::new()
        } else {
            let (acts, fault) = pending::ack_acts(store, &room);
            let mut done: BTreeMap<String, String> = BTreeMap::new();
            if fault.is_none() {
                for act in acts.iter().chain(rows.iter().filter(|r| crate::render::truthy(r.get("ack")))) {
                    if canonical(act.get("from").and_then(Value::as_str).unwrap_or("")).as_deref() == Some(canon.as_str()) {
                        let state = act.get("ackstate").and_then(Value::as_str).unwrap_or("done").to_string();
                        for id in ack_ids(act) {
                            done.insert(id, state.clone());
                        }
                    }
                }
            }
            rows.into_iter().filter(|row| holds(&law, row, &names, &done, &keys)).collect()
        };
        // Only a whole read is remembered: a room that would not read is read again at the next Stop.
        if let (true, Some(k), Some(st)) = (whole, key, stamp) {
            if room_seen_stamp(store, &room, seat, session, settings_stamp, roster_stamp, &names).as_ref() == Some(&st) {
                if let Ok(mut memo) = seen_memo().lock() {
                    memo.insert(k, st, held.clone());
                }
            }
        }
        out.extend(held.into_iter().map(|row| (room.clone(), row)));
    }
    Pending { rows: out, unread }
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
