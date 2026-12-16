//! The chat side of duty 2's beacon consumption census: [`fleetd_seats::backlog::Rooms`] over this duty's store.
//!
//! gen3 `fleetd/seats/backlog.py` (64d98515f670) reads its rooms, cursors, acks and scope straight from `fleetd.chatread`
//! (`cursor`, `delivery`, `deliverable`, `paths`, `read`, `transport`, `wake`). In gen5 the census engine is duty 2's
//! (`fleetd-seats`), and fleetd-chat depends on it, never the reverse, so each of those reads is answered here, over the
//! one chat store this duty serves. Each method names the gen3 read it stands for. Nothing here writes.
//!
//! WHICH ROOMS (gen3 `Backlog._rooms`). A row is owed to a seat only if it names it, sits in its standing room, or is a
//! broadcast, so [`ChatRooms::rooms`] asks this duty's owed index (crate::owedindex, the one `chat.pending` folds) which
//! rooms hold a row filed under one of the seat's keys (gen3 `owedindex.seat_keys`), and reads those, its standing rooms
//! and the pinned few (its lane, its primary room, its home, main). The cost follows the rows written for the seat, never
//! the rooms on the box: 12-07, the no-index branch gen5 had read every recent room for every seat and session, about 74
//! rooms a seat on the hub, so each 300 s beacon pass spent its whole `beacons.census_pass_bytes` per seat-session (270 MB
//! read, 5 to 7 s on the bones clock, on a copied home) and still read every seat "bounded", UNKNOWN. Gen5's index folds
//! the store whole before it answers, so nothing it names is unfolded. `beacons.census_rooms_from_index` 0 is the
//! rollback to the no-index branch.

use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use fleetd_seats::backlog::{Choice, Pair, RoomStat, Rooms, Row, Window};
use serde_json::{json, Value};

use crate::cursor;
use crate::deliverable::{self, Scope};
use crate::delivery::{self, SessionKey};
use crate::settings::Settings;
use crate::store::{dm_room, slug, ChatStore, DM_PREFIX};

/// The census basis of a room choice read from the owed index: on it, a room not chosen holds no row filed for the seat
/// ([`crate::attendance::drain_proven`] reads that as nothing owed there). The every-room walk is recency-bounded, so it is not.
pub const INDEX_BASIS: &str = "the owed index's rooms";

/// The chat store as the census's [`Rooms`].
pub struct ChatRooms {
    store: ChatStore,
    settings: Settings,
    /// Pass-scoped caught-up owed index snapshot held only for the duration of one `census_parted` loop
    /// (`PassRoomsGuard` clears it on drop -> zero resident memory between passes).
    pass_rooms: std::sync::Mutex<Option<std::sync::Arc<crate::owedindex::RoomsSnapshot>>>,
}

/// RAII guard that binds a single caught-up [`crate::owedindex::RoomsSnapshot`] across one multi-seat census pass
/// and clears it immediately when the pass ends.
pub(crate) struct PassRoomsGuard<'a> {
    rooms: &'a ChatRooms,
}

impl Drop for PassRoomsGuard<'_> {
    fn drop(&mut self) {
        *self.rooms.pass_rooms.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl ChatRooms {
    pub fn new(store: ChatStore, settings: Settings) -> Self {
        ChatRooms { store, settings, pass_rooms: std::sync::Mutex::new(None) }
    }

    /// Catch up the owed index ONCE for the duration of a multi-seat census pass (when `beacons.census_rooms_from_index`
    /// is enabled); dropped automatically at the end of the pass.
    pub(crate) fn begin_pass(&self) -> Option<PassRoomsGuard<'_>> {
        if self.settings.int("beacons.census_rooms_from_index") == 0 {
            return None;
        }
        let snap = std::sync::Arc::new(crate::owedindex::rooms_snapshot(&self.store));
        *self.pass_rooms.lock().unwrap_or_else(|e| e.into_inner()) = Some(snap);
        Some(PassRoomsGuard { rooms: self })
    }
}

/// gen3 `Backlog._stamp`: `(dev, ino, size, mtime_ns)` of a state file, `None` when absent, an error for a dangling link.
fn stamp(path: &Path) -> Result<Value, String> {
    match std::fs::metadata(path) {
        Ok(st) => Ok(json!([st.dev(), st.ino(), st.size(), st.mtime() * 1_000_000_000 + st.mtime_nsec()])),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::symlink_metadata(path).is_ok() {
                Err("dangling state file".to_owned())
            } else {
                Ok(Value::Null)
            }
        }
        Err(e) => Err(e.to_string()),
    }
}

impl Rooms for ChatRooms {
    type Scope = Scope;

    /// gen3 `json.dumps(sc, sort_keys=True)`: every field the scope carries.
    fn fingerprint(&self, scope: &Scope) -> String {
        json!({"aliases": scope.aliases, "home": scope.home, "mute": scope.mute, "project_only": scope.project_only,
               "tracked": scope.tracked})
        .to_string()
    }

    fn setting(&self, key: &str) -> i64 {
        self.settings.int(key)
    }

    /// gen3 `Backlog._rooms`: the rooms the owed index files a row for the seat in, its standing rooms and its pins, through
    /// `wake.scan_rooms(primary, seat, sc, hint)`; with `beacons.census_rooms_from_index` 0, every room (no owed index).
    fn rooms(&self, seat: &str, scope: &Scope) -> Result<Choice, String> {
        let primary = scope.home.clone().unwrap_or_else(|| "main".to_owned());
        let home = scope.home.as_deref().filter(|h| !h.is_empty());
        let lane = dm_room(seat);
        let scan = |hint: Option<&[String]>| {
            let mut rooms = crate::wake::scan_rooms(&self.store, &primary, seat, home, hint);
            // Wake pins the lane independently of the listing. Do not read through a linked dm/ or admit
            // a foreign lane via a primary name or a plain dm-*.jsonl shadow.
            rooms.retain(|r| !slug(r).starts_with(DM_PREFIX) || (r == &lane
                && std::fs::symlink_metadata(self.store.chat_dir.join("dm")).is_ok_and(|m| m.is_dir())));
            rooms
        };
        if self.settings.int("beacons.census_rooms_from_index") == 0 {
            let rooms = scan(None);
            return Ok(Choice { rooms, basis: "every room (no owed index)".to_owned(), unfolded: 0, complete: true });
        }
        // gen3 `owedindex.seat_keys`: its names, a broadcast, its DM lane and an owner row in its home room.
        let names = deliverable::seat_names(seat, scope);
        let mut keys: BTreeSet<String> = ["*".to_owned(), format!("room:{lane}")].into();
        keys.extend(names.iter().filter_map(|n| crate::names::canonical(n)));
        if let Some(home) = home {
            keys.insert(format!("owner:{home}"));
        }
        let pass_snap = self.pass_rooms.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let found = match pass_snap {
            Some(snap) => snap.rooms_for(&keys),
            None => crate::owedindex::rooms_for(&self.store, &keys),
        };
        // Only real index candidates must survive wake's filter. The additional pins (especially a seat's
        // never-created DM lane) are optional, and two spellings of a slug are one room.
        let mut required = found.named;
        required.extend(crate::boundary::standing_rooms(&found.plain, &names));
        let mut hint = vec![lane.clone(), primary.clone(), "main".to_owned()];
        hint.extend(required.iter().cloned());
        let rooms = scan(Some(&hint));
        for room in &rooms { required.remove(&slug(room)); }
        let complete = found.complete && required.is_empty();
        Ok(Choice { rooms, basis: INDEX_BASIS.to_owned(), unfolded: 0, complete })
    }

    /// A primary is pinned even without a regular log. Never turn a link (even one to an empty file) into a scan.
    fn stat(&self, room: &str) -> Result<Option<RoomStat>, String> {
        match std::fs::symlink_metadata(self.store.room_path(room)) {
            Ok(st) if !st.is_file() => Err("room log is not a regular file".into()),
            Ok(st) => Ok(Some(RoomStat {
                dev: st.dev(),
                ino: st.ino(),
                size: st.size(),
                ctime_ns: st.ctime() * 1_000_000_000 + st.ctime_nsec(),
            })),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    /// gen3 `Backlog._pair`: both cursor images between two reads of the room journal's epoch; a fault, a prepared journal
    /// or a journal that moved is an error, never a pair.
    fn pair(&self, room: &str, seat: &str, session: &str) -> Result<Pair, String> {
        let epoch = cursor::journal_epoch(&self.store, room)?;
        let (mut cur, fault) = cursor::checked(&self.store, room, seat, Some(session), false);
        let (mut wake, wake_fault) = cursor::checked(&self.store, room, seat, Some(session), true);
        // A SESSION WITH NO POSITION IN A ROOM STANDS AT THE SEAT'S OWN: its first read inherits the seat's cursor as both
        // its delivery and its wake cursor (crate::wake init_held), so a row behind that cursor will never reach it and is
        // not owed. Only a proven-missing pair falls back; a seat with no cursor either still reads from the room's start.
        // 12-12: fleet-rebuild-neon reads with no session and keeps 481 seat cursors and no session one, so the census
        // read each of its rooms from byte 0 under its session and held 1354 rows of 12-03..12-10 it had long read.
        let mut seat_fault = None;
        if fault.is_none() && wake_fault.is_none() && cur.is_none() && wake.is_none() {
            let (seat_cur, f) = cursor::checked(&self.store, room, seat, None, false);
            (cur, wake, seat_fault) = (seat_cur.clone(), seat_cur, f);
        }
        if fault.is_some() || wake_fault.is_some() || seat_fault.is_some() || cursor::journal_epoch(&self.store, room)? != epoch {
            return Err("delivery or wake cursor unreadable or moved".to_owned());
        }
        Ok(Pair { cur, wake, epoch })
    }

    /// gen3 `delivery.window(room, cursor.state(dev, ino, pos, None), cap=want)`.
    fn window(&self, room: &str, at: &RoomStat, pos: u64, cap: u64) -> Option<Window> {
        let cur = Value::Object(cursor::state(at.dev, at.ino, pos, None, None, false, 0, cursor::Anchor::Start));
        let got = delivery::window(&self.store, room, &cur, Some(cap as usize)).ok()??;
        Some(Window { dev: got.dev?, ino: got.ino?, base: got.base, entries: got.entries, truncated: got.truncated })
    }

    /// gen3 `deliverable(row, seat, room, sc, ambient=False, beacon=True)`.
    fn deliverable(&self, row: &Row, seat: &str, room: &str, scope: &Scope) -> bool {
        deliverable::deliverable(&self.settings, row, seat, room, scope, false, true)
    }

    /// gen3 `delivery._acks(row, seat, session)`.
    fn acks(&self, row: &Row, seat: &str, session: &str) -> Vec<String> {
        delivery::acks_of(row, seat, &SessionKey::Of(Some(session.to_owned())))
    }

    /// gen3 `Backlog._recorded`: the ids the room's ack state records for this session, read between two stamps.
    fn recorded(&self, room: &str, seat: &str, session: &str) -> Result<(BTreeSet<String>, Value), String> {
        let path = self.store.ack_path(room);
        let before = stamp(&path)?;
        if before.is_null() {
            return Ok((BTreeSet::new(), before));
        }
        // The shared view, never a copy: the ack state is folded incrementally and served whole at a settled stamp,
        // indexed by `sid8` so a census pass scans only this session's acks instead of the room's whole ack history.
        let (acts, by_session, fault) = crate::pending::ack_acts_by_session(&self.store, room);
        if let Some(fault) = fault {
            return Err(fault);
        }
        if stamp(&path)? != before {
            return Err("ack state moved during census".to_owned());
        }
        let Some(sid8) = cursor::sid8(Some(session)) else {
            return Ok((BTreeSet::new(), before));
        };
        let key = SessionKey::Of(Some(session.to_owned()));
        let ids = by_session
            .get(&sid8)
            .into_iter()
            .flatten()
            .filter_map(|&idx| acts.get(idx as usize))
            .flat_map(|act| delivery::acks_of(act, seat, &key))
            .collect();
        Ok((ids, before))
    }

    fn ack_stamp(&self, room: &str) -> Result<Value, String> {
        stamp(&self.store.ack_path(room))
    }

    /// gen3 `delivery.reaching(dev, ino, wake_cur, seat, room, sc, set(), ambient=False, beacon=True, fresh=..., size=...,
    /// admitted=True)`: every candidate was admitted under this scope, so only the cursors are asked again.
    fn reaching(&self, at: &RoomStat, wake: Option<&Value>, seat: &str, room: &str, scope: &Scope, fresh: bool, spans: &[(u64, u64)]) -> Vec<bool> {
        let none = json!({});
        let reach = delivery::Reaching::new(at.dev, at.ino, wake.unwrap_or(&none), seat, room, &self.settings, scope, BTreeSet::new(),
                                            false, true, fresh, Some(at.size), true);
        let admitted = Row::new();
        spans.iter().map(|(start, end)| reach.reaches(Some(&admitted), *start, *end)).collect()
    }

    fn cursor_row(&self, cur: &Value) -> (bool, Option<String>) {
        cursor::cursor_row(cur)
    }

    fn row_key(&self, row: &Row) -> String {
        delivery::row_key(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> (std::path::PathBuf, ChatRooms) {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-chat-backlog-rooms-{tag}-{}",
            fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap())
        ));
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        std::fs::write(store.room_path("main"), b"{\"id\":\"a\"}\n{\"id\":\"b\"}\n").unwrap();
        (dir.clone(), ChatRooms::new(store, Settings::new(&dir)))
    }

    #[test]
    fn a_room_lost_between_the_snapshot_and_wake_is_not_a_complete_omission() {
        let (dir, rooms) = temp("filtered");
        let path = rooms.store.room_path("ping");
        std::fs::write(&path, b"{\"id\":\"p\",\"text\":\"@me question\"}\n").unwrap();
        let choose = || rooms.rooms("me", &Scope::default()).unwrap();
        let pass = rooms.begin_pass().unwrap();
        assert_eq!(choose().rooms, ["main", "ping"]);
        std::fs::remove_file(path).unwrap();
        let filtered = choose();
        assert_eq!(filtered.rooms, ["main"]);
        assert!(!filtered.complete);
        drop(pass);
        assert!(choose().complete, "a fresh listing now proves ping is absent");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn put(rooms: &ChatRooms, session: Option<&str>, beacon: bool, off: u64) {
        let path = cursor::cursor_path(&rooms.store, "main", "seat-a", session, beacon);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, json!({"dev": 1, "ino": 2, "off": off}).to_string()).unwrap();
    }

    fn off(v: &Option<Value>) -> Option<u64> {
        v.as_ref().and_then(|c| c.get("off")).and_then(Value::as_u64)
    }

    /// 12-12: fleet-rebuild-neon reads with no session, so it keeps seat cursors and no session one, and the census read
    /// each of its rooms from byte 0 under its session: 1354 rows it had long read, held as owed.
    #[test]
    fn a_session_with_no_cursor_in_a_room_stands_at_the_seats() {
        let (dir, rooms) = temp("seat");
        let pair = rooms.pair("main", "seat-a", "sess-one").unwrap();
        assert_eq!((off(&pair.cur), off(&pair.wake)), (None, None), "a seat with no cursor still reads from the start");
        put(&rooms, None, false, 11);
        let pair = rooms.pair("main", "seat-a", "sess-one").unwrap();
        assert_eq!((off(&pair.cur), off(&pair.wake)), (Some(11), Some(11)), "a session with no position ignored the seat's");
        put(&rooms, Some("sess-one"), false, 5);
        let pair = rooms.pair("main", "seat-a", "sess-one").unwrap();
        assert_eq!((off(&pair.cur), off(&pair.wake)), (Some(5), None), "a session's own position is its own");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 12-12 live hub: the beacon pass asked each room's cursor journal four times a (seat, session, room) (pair() reads
    /// the epoch twice, and the census pairs a room twice), 3716 opens and 5.6 MB a pass, the largest IO of its census.
    /// A settled journal is one per-room fact: three seats' pairs read it from disk once. A journal that changes is read
    /// again, and a prepared one still refuses the pair.
    #[test]
    fn the_census_reads_a_rooms_settled_journal_once_not_per_seat() {
        let (dir, rooms) = temp("journal");
        let journal = cursor::cursor_dir(&rooms.store).join(".cursor-txn-room.main.json");
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        std::fs::write(&journal, b"{\"tx\":\"t1\",\"state\":\"prepared\"}\n{\"tx\":\"t1\",\"state\":\"committed\"}\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2_100)); // past statkey's racy window
        let reads = || cursor::JOURNAL_READS.with(std::cell::Cell::get);
        let start = reads();
        let mut epochs = Vec::new();
        for seat in ["seat-a", "seat-b", "seat-c"] {
            for _ in 0..2 {
                epochs.push(rooms.pair("main", seat, "sess-one").unwrap().epoch);
            }
        }
        assert!(epochs.iter().all(|e| *e == epochs[0] && !e.is_null()), "every pair stands on the journal's one epoch: {epochs:?}");
        assert_eq!(reads() - start, 1, "the census read the room's settled journal once per seat-session, not once per room");

        // A journal that changes is read again: now prepared, the pair is refused, as before.
        std::fs::write(&journal, b"{\"tx\":\"t2\",\"state\":\"prepared\"}\n").unwrap();
        let err = rooms.pair("main", "seat-a", "sess-one").unwrap_err();
        assert!(err.contains("prepared"), "a prepared journal must still refuse the pair: {err}");
        assert!(reads() - start >= 2, "a journal at a new stamp must be read again");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recorded_uses_session_index_and_filters_withdrawn_and_other_sessions() {
        let (dir, rooms) = temp("recorded-sess");
        let ack_path = rooms.store.ack_path("main");
        std::fs::create_dir_all(ack_path.parent().unwrap()).unwrap();
        let s1 = cursor::sid8(Some("sess-alpha-1111")).unwrap();
        let s2 = cursor::sid8(Some("sess-beta-2222")).unwrap();
        let lines = [
            json!({"row": "r1", "seat": "seat-a", "session": &s1, "state": "DONE", "ts": "2026-12-13T17:00:01Z"}).to_string(),
            json!({"row": "r2", "seat": "seat-a", "session": &s1, "state": "withdrawn", "ts": "2026-12-13T17:00:02Z"}).to_string(),
            json!({"row": "r3", "seat": "seat-a", "session": &s2, "state": "DONE", "ts": "2026-12-13T17:00:03Z"}).to_string(),
            json!({"row": "r4", "seat": "seat-b", "session": &s1, "state": "DONE", "ts": "2026-12-13T17:00:04Z"}).to_string(),
        ];
        std::fs::write(&ack_path, format!("{}\n", lines.join("\n"))).unwrap();
        let (ids, _) = rooms.recorded("main", "seat-a", "sess-alpha-1111").unwrap();
        assert_eq!(ids, BTreeSet::from(["r1".to_owned()]), "only seat-a non-withdrawn acks for s1: {ids:?}");
        let (ids2, _) = rooms.recorded("main", "seat-a", "sess-beta-2222").unwrap();
        assert_eq!(ids2, BTreeSet::from(["r3".to_owned()]), "only seat-a acks for s2: {ids2:?}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
