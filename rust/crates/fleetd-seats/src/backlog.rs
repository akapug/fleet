//! Not the unanswered-ask ledger: a read can consume a row without answering it. The delivery and wake cursors decide
//! what can still wake a seat. One resident census keeps, per (seat, session), each room's memo (generation, position,
//! candidates); a read parses only appended bytes, bounded per room and per pass, and rotates the room first offered bytes
//! so a hot room cannot starve a later one. The memo is never an authority: a scope, session or file change discards it,
//! and unreadable evidence never proves an empty room. Nothing here writes a cursor or a persisted memo.

use crate::pytext::truthy;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, Weak};

use serde_json::{json, Map, Value};

pub const CENSUS_ROOM_BYTES: i64 = 2_097_152;
pub const CENSUS_PASS_BYTES: i64 = 4_194_304;
pub const CENSUS_SESSIONS_KEPT: usize = 512;

/// Tag passed to [`Rooms::setting`] for the per-room byte cap (tests may override).
pub const ROOM_BYTES: &str = "census_room_bytes";
/// Tag passed to [`Rooms::setting`] for the per-pass byte cap (tests may override).
pub const PASS_BYTES: &str = "census_pass_bytes";
/// Tag passed to [`Rooms::setting`] for the retained session-cache cap (tests may override).
pub const SESSIONS_KEPT: &str = "census_sessions_kept";

/// A parsed chat row.
pub type Row = Map<String, Value>;

/// One room file's generation and size, as `os.stat` reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoomStat {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub ctime_ns: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pair {
    pub cur: Option<Value>,
    pub wake: Option<Value>,
    pub epoch: Value,
}

/// One bounded window over a room from a position: the file it read, where it started, each complete line as
/// `(row or None when malformed, start, end)`, and whether the cap cut it.
#[derive(Debug, Clone)]
pub struct Window {
    pub dev: u64,
    pub ino: u64,
    pub base: u64,
    pub entries: Vec<(Option<Row>, u64, u64)>,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct Choice {
    pub rooms: Vec<String>,
    pub basis: String,
    pub unfolded: usize,
    pub complete: bool,
}

/// The chat duty's reads the census stands on. An `Err` is UNKNOWN, carried as the room's bounded reason.
pub trait Rooms {
    type Scope;
    /// The scope's fingerprint: a memo or a judgment made under another scope is discarded.
    fn fingerprint(&self, scope: &Self::Scope) -> String;
    /// An integer setting (`beacons.census_*`).
    fn setting(&self, key: &str) -> i64;
    fn rooms(&self, seat: &str, scope: &Self::Scope) -> Result<Choice, String>;
    /// The room file's stat; `Ok(None)` when it is gone.
    fn stat(&self, room: &str) -> Result<Option<RoomStat>, String>;
    /// Both cursor images and the journal epoch; `Err` for a fault, a prepared journal or a move during the read.
    fn pair(&self, room: &str, seat: &str, session: &str) -> Result<Pair, String>;
    fn window(&self, room: &str, at: &RoomStat, pos: u64, cap: u64) -> Option<Window>;
    fn deliverable(&self, row: &Row, seat: &str, room: &str, scope: &Self::Scope) -> bool;
    fn acks(&self, row: &Row, seat: &str, session: &str) -> Vec<String>;
    fn recorded(&self, room: &str, seat: &str, session: &str) -> Result<(BTreeSet<String>, Value), String>;
    /// The ack state's stamp alone, for the race recheck.
    fn ack_stamp(&self, room: &str) -> Result<Value, String>;
    #[allow(clippy::too_many_arguments)]
    fn reaching(&self, at: &RoomStat, wake: Option<&Value>, seat: &str, room: &str, scope: &Self::Scope, fresh: bool, spans: &[(u64, u64)]) -> Vec<bool>;
    fn cursor_row(&self, cur: &Value) -> (bool, Option<String>);
    fn row_key(&self, row: &Row) -> String;
    fn give_way(&self) {}
}

#[derive(Debug, Clone, PartialEq)]
pub struct Owed {
    pub id: Value,
    pub ts: Value,
    pub from: Value,
    /// The row's text, so the census can ask the one classifier (`needs_act`) whether it asks an act.
    pub text: Option<String>,
    /// The row's origin and foreign mark, so the census can distinguish owner direct orders (`owner_message`).
    pub origin: Option<String>,
    pub foreign: bool,
    pub dm: bool,
    pub meld: bool,
    /// Room routes are durable on this very row, in the addressees' `routed_from` caps.
    pub routed: Vec<String>,
    /// DM intent only. Chat checks the target's copy independently of this memo.
    pub routed_to: Option<String>,
}

impl Owed {
    fn of(row: &Row) -> Self {
        let get = |k: &str| row.get(k).cloned().unwrap_or(Value::Null);
        let routed_to = row.get("routed_to").and_then(Value::as_str).filter(|t| !t.trim().is_empty()).map(str::to_owned);
        let caps = row.get("addressees").and_then(Value::as_array).into_iter().flatten()
            .filter_map(|c| c.get("routed_from").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_owned));
        Owed { id: get("id"), ts: get("ts"), from: get("from"), text: row.get("text").and_then(Value::as_str).map(str::to_owned),
               origin: row.get("origin").and_then(Value::as_str).map(str::to_owned),
               foreign: row.get("foreign").is_some_and(|v| !v.is_null()),
               dm: row.get("dm").is_some_and(truthy), meld: py_str(row.get("text")).contains("[MELD "),
               routed: caps.collect(), routed_to }
    }

    /// Whether the room row itself proves delivery for `seat`.
    pub fn routed_for(&self, seat: &str) -> bool {
        self.routed.iter().any(|s| s.trim().eq_ignore_ascii_case(seat.trim()))
    }
}

#[derive(Debug)]
pub struct Cand {
    pub row: Owed,
    pub at: u64,
    pub end: u64,
}

#[derive(Debug, Clone)]
pub struct Judged {
    id: (u64, u64),
    ct: i64,
    spans: Vec<[u64; 2]>,
    owed: BTreeSet<u64>,
}

impl Judged {
    fn new(id: (u64, u64), ct: i64) -> Self {
        Judged { id, ct, spans: Vec::new(), owed: BTreeSet::new() }
    }

    fn through(&self) -> u64 {
        self.spans.iter().map(|s| s[1]).max().unwrap_or(0)
    }

    fn holds(&self, st: &RoomStat) -> bool {
        current(self.id, self.through(), self.ct, st)
    }

    /// `Some(verdict)` when the row at [at, end) was judged.
    fn get(&self, at: u64, end: u64) -> Option<bool> {
        self.spans.iter().find(|s| s[0] <= at && end <= s[1]).map(|_| self.owed.contains(&at))
    }

    /// Forget every span and verdict below `floor`, the lowest offset any memo reading this room will ask about again.
    pub fn trim(&mut self, floor: u64) {
        if self.spans.iter().any(|s| s[0] < floor) {
            self.spans = self.spans.iter().filter(|s| s[1] > floor).map(|s| [s[0].max(floor), s[1]]).collect();
            self.owed.retain(|&at| at >= floor);
        }
    }

    fn put(&mut self, at: u64, end: u64, reaches: bool) {
        if reaches {
            self.owed.insert(at);
        }
        for i in 0..self.spans.len() {
            if self.spans[i][1] == at {
                self.spans[i][1] = end;
                if let Some(j) = (0..self.spans.len()).find(|&j| j != i && self.spans[j][0] == end) {
                    self.spans[i][1] = self.spans[j][1];
                    self.spans.remove(j);
                }
                return;
            }
            if self.spans[i][0] == end {
                self.spans[i][0] = at;
                return;
            }
        }
        self.spans.push([at, end]);
    }
}

/// One room's memo for one (seat, session).
#[derive(Debug, Clone)]
struct Memo {
    id: (u64, u64),
    through: u64,
    ct: i64,
    cands: Vec<Arc<Cand>>,
    key: Option<String>,
    found: Option<u64>,
    fault: Option<String>,
}

#[derive(Debug, Default)]
struct SessionCache {
    fp: String,
    rooms: HashMap<String, Memo>,
    next: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Evidence {
    pub oldest: Option<(String, String)>,
    pub oldest_at: Option<f64>,
    pub oldest_row: Option<Value>,
    pub newest_row: Option<Value>,
    pub owed_at: Vec<f64>,
    /// The rows `owed_at` dates, in its order: room, id, from, ts.
    pub owed_rows: Vec<Value>,
    pub scanned: Vec<String>,
    pub seen: Vec<(String, String)>,
    pub bounded: BTreeMap<String, (String, String)>,
    pub estate: (String, Option<String>),
    pub basis: Option<String>,
    pub unfolded: (usize, bool),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    pub waited: Option<f64>,
    pub why: Option<String>,
    pub evidence: Evidence,
}

/// What the census holds and has spent: interned candidates alive, per seat and room the judgment's span and verdict
/// counts, the bytes it has read and the `deliverable` calls it has made (the work counts its guards bound).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub bytes_read: u64,
    pub judged: u64,
    pub cands: usize,
    pub spans: BTreeMap<String, usize>,
    pub owed: BTreeMap<String, usize>,
}

struct Lru<K, V> {
    seq: u64,
    map: HashMap<K, (u64, V)>,
    order: BTreeMap<u64, K>,
}

impl<K, V> Default for Lru<K, V> {
    fn default() -> Self {
        Lru { seq: 0, map: HashMap::new(), order: BTreeMap::new() }
    }
}

impl<K: std::hash::Hash + Eq + Clone, V> Lru<K, V> {
    fn take(&mut self, key: &K) -> Option<V> {
        let (seq, value) = self.map.remove(key)?;
        self.order.remove(&seq);
        Some(value)
    }

    fn put(&mut self, key: K, value: V, bound: usize) {
        self.seq = self.seq.saturating_add(1);
        if let Some((old_seq, _)) = self.map.insert(key.clone(), (self.seq, value)) {
            self.order.remove(&old_seq);
        }
        self.order.insert(self.seq, key);
        while self.map.len() > bound {
            let Some((_, oldest)) = self.order.pop_first() else { break };
            self.map.remove(&oldest);
        }
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.map.get(key).map(|(_, v)| v)
    }

    fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.map.get_mut(key).map(|(_, v)| v)
    }
}

#[derive(Default)]
struct Inner {
    seats: Lru<(String, String), SessionCache>,
    judged: Lru<String, (String, HashMap<String, Judged>)>,
    interned: HashMap<(u64, u64, u64), Weak<Cand>>,
    bytes_read: u64,
    judged_n: u64,
}

pub struct Backlog<R: Rooms> {
    rooms: R,
    own_senders: BTreeSet<String>,
    inner: Mutex<Inner>,
}

type Found = (Vec<Arc<Cand>>, &'static str, Option<String>, Option<Memo>);

impl<R: Rooms> Backlog<R> {
    /// `own_senders`: the census's own alarm rows, never part of the backlog they name.
    pub fn new(rooms: R, own_senders: &[&str]) -> Self {
        Backlog { rooms, own_senders: own_senders.iter().map(|s| (*s).to_owned()).collect(), inner: Mutex::new(Inner::default()) }
    }

    /// Borrow the underlying [`Rooms`] adapter (e.g. to scope a pass-level index snapshot across a census loop).
    pub fn rooms(&self) -> &R {
        &self.rooms
    }

    pub fn kept(&self) -> Kept {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut kept = Kept { bytes_read: inner.bytes_read, judged: inner.judged_n, cands: inner.interned.values().filter(|w| w.strong_count() > 0).count(), spans: BTreeMap::new(), owed: BTreeMap::new() };
        for (seat, (_seq, (_fp, rooms))) in &inner.judged.map {
            for (room, j) in rooms {
                kept.spans.insert(format!("{seat}/{room}"), j.spans.len());
                kept.owed.insert(format!("{seat}/{room}"), j.owed.len());
            }
        }
        kept
    }

    /// One census read of `seat` under `session` and each of `also`, the seat's other sessions known to be its own: a
    /// row one of them consumed reached the seat and is no longer owed.
    pub fn read(&self, seat: &str, session: Option<&str>, scope: &R::Scope, now: f64, also: &[&str]) -> Reading {
        let mut ev = Evidence { estate: ("unknown".into(), Some("no census ran".into())), unfolded: (0, true), ..Evidence::default() };
        let Some(session) = session.filter(|s| !s.is_empty()) else {
            return Reading { waited: None, why: Some("session binding UNKNOWN".into()), evidence: ev };
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let choice = match self.rooms.rooms(seat, scope) {
            Ok(choice) => choice,
            Err(_) => return Reading { waited: None, why: Some("room namespace unreadable".into()), evidence: ev },
        };
        ev.basis = Some(choice.basis.clone());
        let mut listed = BTreeSet::new();
        let rooms: Vec<String> = choice.rooms.iter().filter(|r| listed.insert(r.as_str())).cloned().collect();
        let mut hits = self.pass(&mut inner, seat, session, scope, &rooms, &mut ev);
        let mut others: Vec<&str> = Vec::new();
        for other in also.iter().copied().filter(|s| !s.is_empty() && *s != session) {
            if !others.contains(&other) {
                others.push(other);
            }
        }
        for other in &others {
            let mut theirs = Evidence::default();
            let owed: BTreeSet<(String, String)> =
                self.pass(&mut inner, seat, other, scope, &rooms, &mut theirs).into_iter().map(|(room, c)| (room, id_str(&c.row.id))).collect();
            // Only a room the other session read whole can clear a row: a bounded read proves nothing consumed.
            let whole: BTreeSet<&String> = theirs.scanned.iter().collect();
            hits.retain(|(room, c)| !whole.contains(room) || owed.contains(&(room.clone(), id_str(&c.row.id))));
            ev.seen.retain(|key| !whole.contains(&key.0) || owed.contains(key));
        }
        let mut sessions = vec![session];
        sessions.extend(others.iter().copied());
        trim(&mut inner, seat, &sessions);
        inner.interned.retain(|_, w| w.strong_count() > 0);
        drop(inner);
        ev.unfolded = (choice.unfolded, choice.complete);
        let (mut oldest, mut newest, mut why): (Option<f64>, Option<f64>, Option<String>) = (None, None, None);
        for (room, c) in &hits {
            let Some(at) = c.row.ts.as_str().and_then(crate::lifecycle::parse_ts_epoch) else {
                why = Some("addressed row timestamp unreadable".into());
                continue;
            };
            let (id, from, ts) = (id_str(&c.row.id), or_q(&c.row.from), or_q(&c.row.ts));
            ev.owed_at.push(at);
            let mut owed = json!({"room": room, "id": id, "from": from, "ts": ts, "text": c.row.text, "routed": c.row.routed_for(seat)});
            if let Some(origin) = &c.row.origin {
                owed["origin"] = json!(origin);
            }
            if c.row.foreign {
                owed["foreign"] = json!(true);
            }
            if let Some(to) = &c.row.routed_to {
                owed["routed_to"] = json!(to);
            }
            ev.owed_rows.push(owed);
            if oldest.is_none_or(|o| at < o) {
                oldest = Some(at);
                ev.oldest = Some((room.clone(), id.clone()));
                ev.oldest_at = Some(at);
                ev.oldest_row = Some(json!({"room": room, "id": id, "from": from, "ts": ts}));
            }
            if newest.is_none_or(|n| at >= n) {
                newest = Some(at);
                ev.newest_row = Some(json!({"room": room, "id": id, "from": from, "ts": ts, "dm": c.row.dm, "meld": c.row.meld}));
            }
        }
        if !choice.complete || choice.unfolded > 0 {
            let line = if !choice.complete {
                "the owed index could not list every room namespace: backlog in unlisted rooms is UNKNOWN".to_owned()
            } else {
                format!("{} room(s) the owed index has not folded: their backlog is UNKNOWN", choice.unfolded)
            };
            why = why.or_else(|| Some(line.clone()));
            ev.estate = ("unknown".into(), Some(line));
        } else {
            ev.estate = ("complete".into(), None);
        }
        if !ev.bounded.is_empty() {
            why = why.or_else(|| Some("backlog census has unreadable or bounded rooms".into()));
        }
        Reading { waited: oldest.map(|o| (now - o).max(0.0)), why, evidence: ev }
    }

    fn kept_bound(&self) -> usize {
        usize::try_from(self.rooms.setting(SESSIONS_KEPT)).unwrap_or(CENSUS_SESSIONS_KEPT).max(1)
    }

    fn pass(&self, inner: &mut Inner, seat: &str, session: &str, scope: &R::Scope, rooms: &[String], ev: &mut Evidence) -> Vec<(String, Arc<Cand>)> {
        let fp = self.rooms.fingerprint(scope);
        let key = (seat.to_lowercase(), session.to_owned());
        let mut old = inner.seats.take(&key).filter(|h| h.fp == fp).unwrap_or_default();
        let first = old.next.as_ref().and_then(|n| rooms.iter().position(|r| r == n)).unwrap_or(0);
        let (mut budget, mut memo, mut nxt, mut hits) = (self.rooms.setting(PASS_BYTES), HashMap::new(), None, Vec::new());
        let bound = self.kept_bound();
        let seat_key = seat.to_lowercase();
        let verdicts = inner.judged.take(&seat_key).filter(|(f, _)| *f == fp).map(|(_, rooms)| rooms).unwrap_or_default();
        inner.judged.put(seat_key.clone(), (fp.clone(), verdicts), bound);
        for room in rooms[first..].iter().chain(rooms[..first].iter()) {
            self.rooms.give_way();
            let pinched = budget <= 0;
            let prior = old.rooms.remove(room);
            let (found, outcome, detail, entry) = {
                let Inner { judged, interned, bytes_read, judged_n, .. } = &mut *inner;
                let verdicts = judged.get_mut(&seat_key).map(|(_, rooms)| rooms);
                let mut work = Work { interned, bytes_read, judged_n };
                self.room(room, seat, session, scope, prior, &mut budget, verdicts, &mut work)
            };
            match entry {
                Some(entry) => {
                    memo.insert(room.clone(), entry);
                }
                None if outcome == "unreadable" => {
                    // A room or cursor that moved under the read keeps no judgment from it.
                    if let Some((_, verdicts)) = inner.judged.get_mut(&seat_key) {
                        verdicts.remove(room);
                    }
                }
                None => {}
            }
            if outcome == "read" {
                ev.scanned.push(room.clone());
            } else {
                ev.bounded.insert(room.clone(), (outcome.to_owned(), detail.unwrap_or_default()));
            }
            ev.seen.extend(found.iter().map(|c| (room.clone(), id_str(&c.row.id))));
            hits.extend(found.into_iter().map(|c| (room.clone(), c)));
            if nxt.is_none() && pinched && outcome == "truncated" {
                nxt = Some(room.clone());
            }
        }
        inner.seats.put(key, SessionCache { fp, rooms: memo, next: nxt.or(old.next) }, bound);
        hits
    }

    #[allow(clippy::too_many_arguments)]
    fn room(&self, room: &str, seat: &str, session: &str, scope: &R::Scope, prior: Option<Memo>, budget: &mut i64,
            verdicts: Option<&mut HashMap<String, Judged>>, work: &mut Work<'_>) -> Found {
        // A room the pass cannot fund is not read at all; one with a memo is still visited, its candidates are the answer.
        if *budget <= 0 && prior.is_none() {
            return (Vec::new(), "truncated", Some("pass byte budget spent before room".into()), None);
        }
        let st = match self.rooms.stat(room) {
            Ok(Some(st)) => st,
            Ok(None) => return (Vec::new(), "absent", Some("room disappeared during census".into()), None),
            Err(why) => return (Vec::new(), "unreadable", Some(why), None),
        };
        let pair = match self.rooms.pair(room, seat, session) {
            Ok(pair) => pair,
            Err(why) => return (Vec::new(), "unreadable", Some(why), None),
        };
        let (cur, wake) = (pair.cur.as_ref(), pair.wake.as_ref());
        let prior = prior.filter(|m| current(m.id, m.through, m.ct, &st));
        let (start, key) = self.consumed(cur, &st);
        let woke = wake.is_some_and(|w| at_file(w, &st) && off(w) <= st.size && !replaced_in_place(&st, w));
        let mut lower = (if key.is_none() { start } else { 0 }).max(if woke { wake.map(off).unwrap_or(0) } else { 0 });
        if key.is_some() && !woke {
            lower = start;
        }
        let mut m = match prior {
            Some(mut m) if m.key == key => {
                if m.through < lower {
                    m.through = lower;
                    m.ct = st.ctime_ns;
                }
                m
            }
            _ => Memo { id: (st.dev, st.ino), through: lower, ct: st.ctime_ns, cands: Vec::new(), key: key.clone(), found: None, fault: None },
        };
        let mut cut = None;
        let mut read_window = false;
        if m.through < st.size {
            let want = self.rooms.setting(ROOM_BYTES).min(*budget);
            if want <= 0 {
                cut = Some("pass byte budget spent before room");
            } else {
                read_window = true;
                let pos = m.through;
                let mut fresh_seen = None;
                let seen: &mut Judged = match verdicts {
                    Some(rooms) => {
                        let entry = rooms.entry(room.to_owned()).or_insert_with(|| Judged::new((st.dev, st.ino), st.ctime_ns));
                        if !entry.holds(&st) { *entry = Judged::new((st.dev, st.ino), st.ctime_ns); }
                        entry
                    }
                    None => fresh_seen.insert(Judged::new((st.dev, st.ino), st.ctime_ns)),
                };
                let got = self.rooms.window(room, &st, pos, u64::try_from(want).unwrap_or(0));
                let Some(got) = got.filter(|g| (g.dev, g.ino) == m.id && g.base == pos) else {
                    return (Vec::new(), "unreadable", Some("room changed during census".into()), None);
                };
                let spent = u64::try_from(want).unwrap_or(0).min(st.size - pos);
                *budget = budget.saturating_sub(i64::try_from(spent).unwrap_or(i64::MAX));
                *work.bytes_read += spent;
                for (row, at, end) in &got.entries {
                    let (at, end) = (*at, *end);
                    m.through = end;
                    let Some(row) = row else {
                        m.fault = Some("malformed room row".into());
                        if seen.get(at, end).is_none() {
                            seen.put(at, end, false); // judged, so the seat's spans stay whole across it
                        }
                        continue;
                    };
                    if key.is_some() && m.found.is_none() && Some(self.rooms.row_key(row)) == key {
                        self.admits(seen, row, at, end, seat, room, scope, work); // another session may owe it; judged once
                        m.cands.clear();
                        m.found = Some(end);
                        continue;
                    }
                    let acked: BTreeSet<String> = self.rooms.acks(row, seat, session).into_iter().collect();
                    if !acked.is_empty() {
                        m.cands.retain(|c| c.row.id.as_str().is_none_or(|id| !acked.contains(id)));
                    }
                    if self.admits(seen, row, at, end, seat, room, scope, work) {
                        m.cands.push(intern(work, &st, row, at, end));
                    }
                }
                if got.truncated || m.through < st.size {
                    cut = Some("room byte budget or incomplete final row");
                }
                m.ct = st.ctime_ns;
                seen.ct = st.ctime_ns;
            }
        }
        let owed = match self.recheck(room, seat, session, scope, &st, &pair, &m, start, lower, key.is_some(), read_window) {
            Ok(owed) => owed,
            Err(why) => return (Vec::new(), "unreadable", Some(why), None),
        };
        m.cands = owed.clone();
        if let Some(fault) = m.fault.clone() {
            return (owed, "unreadable", Some(fault), Some(m));
        }
        if let Some(cut) = cut {
            return (owed, "truncated", Some(cut.into()), Some(m));
        }
        if key.is_some() && m.found.is_none() && !woke {
            return (owed, "unreadable", Some("delivery replay anchor absent".into()), Some(m));
        }
        (owed, "read", None, Some(m))
    }

    /// The candidates still owed, then the race recheck: a moved ack state, cursor pair or room generation is UNKNOWN and
    /// prunes nothing. When no room window was read (`!read_window`) and the room stat is unchanged (`after == *st`), the
    /// coherent `pair` read at entry already linearizes the snapshot without re-reading cursors a second time.
    #[allow(clippy::too_many_arguments)]
    fn recheck(&self, room: &str, seat: &str, session: &str, scope: &R::Scope, st: &RoomStat, pair: &Pair, m: &Memo, start: u64, lower: u64,
               keyed: bool, read_window: bool) -> Result<Vec<Arc<Cand>>, String> {
        let (owed, ack_stamp) = if m.cands.is_empty() {
            (Vec::new(), Value::Null)
        } else {
            let (recorded, ack_stamp) = self.rooms.recorded(room, seat, session)?;
            // Every candidate was admitted under this scope (the memo is keyed on it), so only the cursors are asked again.
            let fresh = replaced_in_place(st, pair.wake.as_ref().unwrap_or(&Value::Null));
            let floor = if keyed { m.found.unwrap_or(lower) } else { start };
            let spans: Vec<(u64, u64)> = m.cands.iter().map(|c| (c.at, c.end)).collect();
            let reaches = self.rooms.reaching(st, pair.wake.as_ref(), seat, room, scope, fresh, &spans);
            let owed = m.cands.iter().zip(reaches).filter(|(c, reach)| *reach && c.at >= floor && !c.row.id.as_str().is_some_and(|id| recorded.contains(id)))
                .map(|(c, _)| c.clone()).collect();
            (owed, ack_stamp)
        };
        let after = self.rooms.stat(room)?.ok_or_else(|| "room disappeared during census".to_owned())?;
        if !m.cands.is_empty() && self.rooms.ack_stamp(room)? != ack_stamp {
            return Err("ack state moved during census".into());
        }
        if after != *st || (read_window && self.rooms.pair(room, seat, session)? != *pair) {
            return Err("room or cursors moved during census".into());
        }
        Ok(owed)
    }

    #[allow(clippy::too_many_arguments)]
    fn admits(&self, seen: &mut Judged, row: &Row, at: u64, end: u64, seat: &str, room: &str, scope: &R::Scope, work: &mut Work<'_>) -> bool {
        if let Some(verdict) = seen.get(at, end) {
            return verdict;
        }
        *work.judged_n += 1;
        let verdict = !self.own_senders.contains(&py_str(row.get("from"))) && self.rooms.deliverable(row, seat, room, scope);
        seen.put(at, end, verdict);
        verdict
    }

    fn consumed(&self, cur: Option<&Value>, st: &RoomStat) -> (u64, Option<String>) {
        let Some(cur) = cur else { return (0, None) };
        let same = at_file(cur, st) && off(cur) <= st.size;
        let skip = cur.get("skip").and_then(Value::as_str).filter(|s| !s.is_empty());
        if same && skip.is_some() {
            return (off(cur), skip.map(str::to_owned));
        }
        if same && !replaced_in_place(st, cur) {
            return (off(cur), None);
        }
        let (anchored, anchor) = self.rooms.cursor_row(cur);
        (0, if anchored { anchor } else { cur.get("rid").and_then(Value::as_str).map(str::to_owned) })
    }
}

struct Work<'a> {
    interned: &'a mut HashMap<(u64, u64, u64), Weak<Cand>>,
    bytes_read: &'a mut u64,
    judged_n: &'a mut u64,
}

fn intern(work: &mut Work<'_>, st: &RoomStat, row: &Row, at: u64, end: u64) -> Arc<Cand> {
    let (key, slim) = ((st.dev, st.ino, at), Owed::of(row));
    if let Some(cand) = work.interned.get(&key).and_then(Weak::upgrade).filter(|c| c.end == end && c.row == slim) {
        return cand;
    }
    let cand = Arc::new(Cand { row: slim, at, end });
    work.interned.insert(key, Arc::downgrade(&cand));
    cand
}

fn trim(inner: &mut Inner, seat: &str, sessions: &[&str]) {
    let seat_key = seat.to_lowercase();
    let Inner { seats, judged, .. } = inner;
    let memos: Vec<Option<&SessionCache>> = sessions.iter().map(|s| seats.get(&(seat_key.clone(), (*s).to_owned()))).collect();
    let Some((_, rooms)) = judged.get_mut(&seat_key) else { return };
    for (room, judged) in rooms.iter_mut() {
        let entries: Option<Vec<&Memo>> = memos.iter().map(|m| m.and_then(|c| c.rooms.get(room)).filter(|e| e.id == judged.id)).collect();
        if let Some(floor) = entries.and_then(|e| e.iter().map(|m| m.through).min()) {
            judged.trim(floor);
        }
    }
}

fn current(id: (u64, u64), through: u64, ct: i64, st: &RoomStat) -> bool {
    id == (st.dev, st.ino) && through <= st.size && !(through == st.size && ct != st.ctime_ns)
}

fn at_file(cur: &Value, st: &RoomStat) -> bool {
    (cur.get("dev").and_then(Value::as_u64), cur.get("ino").and_then(Value::as_u64)) == (Some(st.dev), Some(st.ino))
}

fn off(cur: &Value) -> u64 {
    cur.get("off").and_then(Value::as_u64).unwrap_or(0)
}

fn replaced_in_place(st: &RoomStat, cur: &Value) -> bool {
    match (cur.get("ct").and_then(Value::as_i64), cur.get("off").and_then(Value::as_u64)) {
        (Some(ct), Some(o)) => at_file(cur, st) && st.size == o && st.ctime_ns != ct,
        _ => false,
    }
}

/// Python's `str(v or "")`.
fn py_str(v: Option<&Value>) -> String {
    match v {
        Some(v) if truthy(v) => v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string()),
        _ => String::new(),
    }
}

fn id_str(v: &Value) -> String {
    py_str(Some(v))
}

/// Python's `str(v or "?")`.
fn or_q(v: &Value) -> String {
    Some(py_str(Some(v))).filter(|s| !s.is_empty()).unwrap_or_else(|| "?".into())
}

fleetd_infra::heap_size!(Owed; id, ts, from);
fleetd_infra::heap_size!(Cand; row);
fleetd_infra::heap_size!(Judged; spans, owed);
fleetd_infra::heap_size!(Memo; cands, key, fault);
fleetd_infra::heap_size!(SessionCache; fp, rooms, next);

impl<K: fleetd_infra::heap::HeapSize, V: fleetd_infra::heap::HeapSize> fleetd_infra::heap::HeapSize for Lru<K, V> {
    fn heap_bytes(&self) -> usize {
        self.map.heap_bytes() + self.order.heap_bytes()
    }
}

impl<R: Rooms> Backlog<R> {
    /// The consumption census's memory under `owner`: the per-(seat, session) room memos and the per-seat judgements
    /// (each an LRU bounded by its own count), and the interned candidates, pruned of the dead after each read.
    pub fn census(&self, owner: &str) -> Vec<fleetd_infra::heap::Reading> {
        use fleetd_infra::heap::{bytes_of, Reading};
        let inner = match fleetd_infra::heap::peek(&self.inner) {
            Ok(inner) => inner,
            Err(why) => return vec![Reading::new(owner, "backlog.rs:Inner", "LRU").skipped(why)],
        };
        let cands = inner.interned.len();
        vec![
            Reading::new(&format!("{owner}.sessions"), "backlog.rs:Inner::seats", "LRU").of(inner.seats.map.len(), &inner.seats),
            Reading::new(&format!("{owner}.judged"), "backlog.rs:Inner::judged", "LRU").of(inner.judged.map.len(), &inner.judged),
            Reading::new(&format!("{owner}.interned"), "backlog.rs:Inner::interned", "live candidates (dead pruned each read)")
                .entries(cands)
                .bytes(bytes_of(&inner.interned)),
        ]
    }
}
