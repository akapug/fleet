//! The chat side of duty 2's beacon consumption census: [`fleetd_seats::backlog::Rooms`] over this duty's store.

use std::collections::{BTreeSet, HashMap};
use std::os::unix::fs::FileExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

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

#[cfg(test)]
thread_local! {
    pub(crate) static PASS_WINDOW_DISK_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Cap on bytes held in `ChatRooms`' persistent bounded LRU room-window cache (registered in `Beacons::heap_census`).
const ROOM_WINDOW_CACHE_MAX_BYTES: usize = 96 << 20;
/// Cap on distinct room entries held in `ChatRooms`' persistent bounded LRU room-window cache.
const ROOM_WINDOW_CACHE_MAX_ROOMS: usize = 256;
/// Like delivery::probe_tail_matches, sample the head and span base as well as
/// the tail. Room writers append or replace; probes do not prove arbitrary interior edits.
const TAIL_VERIFY_BYTES: u64 = 4096;
type Entry = (Option<Row>, u64, u64);

/// Retain only the fields `fleetd-seats::backlog`, `deliverable`, `needs_act`, `delivery::acks_of`,
/// and `delivery::row_key` read, stripping `ksig`, `rtext`, and other unreferenced metadata (~45%
/// heap reduction) while leaving id-less rows intact for `row_key`'s canonical-JSON fallback.
fn slim_backlog_row(row: &mut Row) {
    if row.get("id").and_then(Value::as_str).is_none_or(str::is_empty) {
        return;
    }
    row.retain(|k, _| {
        matches!(
            k.as_str(),
            "id" | "ts"
                | "from"
                | "text"
                | "dm"
                | "routed_to"
                | "ack"
                | "acks"
                | "ackstate"
                | "session"
                | "restored"
                | "ambient"
                | "rapid"
                | "react"
                | "un"
                | "tfrom"
                | "rfrom"
                | "meld_marker"
                | "addressees"
                | "origin"
                | "foreign"
                | "redacted"
                | crate::tags::FIELD
        )
    });
    if let Some(Value::Array(addrs)) = row.get_mut("addressees") {
        for item in addrs {
            if let Some(obj) = item.as_object_mut() {
                obj.retain(|k, _| {
                    matches!(k.as_str(), "routed_from" | "error" | "membership" | "canonical" | "raw")
                });
            }
        }
    }
}

struct CachedSpan {
    stat: RoomStat,
    base: u64,
    end: u64,
    probe: [u8; 32],
    entries: Vec<Entry>,
    row_heap: usize,
}

fn row_heap(entries: &[Entry]) -> usize {
    entries.iter().filter_map(|e| e.0.as_ref())
        .map(|row| fleetd_infra::heap::json_object_bytes_unsampled(row) as usize)
        .fold(0, usize::saturating_add)
}

impl CachedSpan {
    fn bytes(&self) -> usize {
        self.row_heap.saturating_add(self.entries.capacity().saturating_mul(std::mem::size_of::<Entry>()))
    }

    fn resume_at(&self) -> u64 {
        self.entries.last().map_or(self.base, |e| e.2)
    }
}

struct RoomWindowEntry {
    tick: u64,
    dev: u64,
    ino: u64,
    spans: Vec<CachedSpan>,
}

#[derive(Default)]
struct RoomWindowCache {
    tick: u64,
    rooms: HashMap<PathBuf, RoomWindowEntry>,
    total_bytes: usize,
}

enum WindowPlan {
    Hit(Window),
    Extend { index: usize, prior: RoomStat, base: u64, end: u64, probe: [u8; 32], resume: u64 },
    Miss,
}

fn read_probe(path: &Path, at: &RoomStat, base: u64, end: u64) -> Option<[u8; 32]> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    // fail-open-allow: a failed probe means no cache hit, never an empty window.
    let file = fleetd_infra::fs::open_no_follow(path, &mut opts, true).ok()?;
    let m = file.metadata().ok()?;
    if !m.is_file() || m.dev() != at.dev || m.ino() != at.ino || m.len() != at.size
        || m.ctime() * 1_000_000_000 + m.ctime_nsec() != at.ctime_ns || end > at.size {
        return None;
    }
    let mut head = [0; 64];
    let mut first = [0; 64];
    let mut tail = [0; TAIL_VERIFY_BYTES as usize];
    let start = end.saturating_sub(TAIL_VERIFY_BYTES);
    if start > 0 { file.read_exact_at(&mut head, 0).ok()?; }
    if base > 0 && base < start { file.read_exact_at(&mut first, base).ok()?; }
    file.read_exact_at(&mut tail[..(end - start) as usize], start).ok()?;
    Some(fleetd_infra::crypto::sha256(&[&head, &first, &tail]))
}

fn boundary_index(span: &CachedSpan, pos: u64) -> Option<usize> {
    if pos < span.base || pos > span.end {
        return None;
    }
    if pos == span.base {
        return Some(0);
    }
    let idx = span.entries.partition_point(|e| e.1 < pos);
    if span.entries.get(idx).is_some_and(|e| e.1 == pos) {
        return Some(idx);
    }
    if idx > 0 && span.entries[idx - 1].2 == pos {
        return Some(idx);
    }
    None
}

fn slice_span(span: &CachedSpan, at: &RoomStat, pos: u64, want_end: u64) -> Option<Window> {
    let idx = boundary_index(span, pos)?;
    let end_idx = idx + span.entries[idx..].partition_point(|e| e.2 <= want_end);
    Some(Window {
        dev: at.dev,
        ino: at.ino,
        base: pos,
        entries: span.entries[idx..end_idx].to_vec(),
        truncated: want_end < at.size,
    })
}

fn span_still_valid(span: &CachedSpan, at: &RoomStat) -> bool {
    span.stat.dev == at.dev
        && span.stat.ino == at.ino
        && (span.stat.size < at.size || (span.stat.size == at.size && span.stat.ctime_ns == at.ctime_ns))
}

impl RoomWindowCache {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn remove_room(&mut self, path: &Path) {
        if let Some(old) = self.rooms.remove(path) {
            let removed: usize = old.spans.iter().map(CachedSpan::bytes).sum();
            self.total_bytes = self.total_bytes.saturating_sub(removed);
        }
    }

    fn prune_invalid(&mut self, path: &Path, at: &RoomStat) {
        let mut drop_room = false;
        if let Some(entry) = self.rooms.get_mut(path) {
            if entry.dev != at.dev || entry.ino != at.ino {
                drop_room = true;
            } else {
                let mut removed = 0usize;
                entry.spans.retain(|s| {
                    if span_still_valid(s, at) {
                        true
                    } else {
                        removed = removed.saturating_add(s.bytes());
                        false
                    }
                });
                self.total_bytes = self.total_bytes.saturating_sub(removed);
                drop_room = entry.spans.is_empty();
            }
        }
        if drop_room {
            self.remove_room(path);
        }
    }

    fn plan(&mut self, path: &Path, at: &RoomStat, pos: u64, want_end: u64) -> WindowPlan {
        self.prune_invalid(path, at);
        let tick = self.next_tick();
        let Some(entry) = self.rooms.get_mut(path) else {
            return WindowPlan::Miss;
        };
        entry.tick = tick;
        // Pass 1: exact stat hit with zero I/O.
        for span in &entry.spans {
            if span.stat == *at && span.base <= pos && want_end <= span.end {
                if let Some(win) = slice_span(span, at, pos, want_end) {
                    return WindowPlan::Hit(win);
                }
            }
        }
        // Pass 2: room grew past span.end, span still covers [pos, want_end] — verify probe with 0 data reads.
        for (index, span) in entry.spans.iter().enumerate() {
            if span.stat.size < at.size && span.base <= pos && want_end <= span.end && boundary_index(span, pos).is_some() {
                return WindowPlan::Extend {
                    index, prior: span.stat, base: span.base, end: span.end, probe: span.probe, resume: span.resume_at(),
                };
            }
        }
        // Pass 3: smallest incremental prefix/suffix/append delta without stealing a disjoint sibling span.
        let mut best: Option<(u64, usize)> = None;
        for (index, span) in entry.spans.iter().enumerate() {
            let exact = span.stat == *at;
            let prefix = exact && pos < span.base && want_end >= span.base && want_end <= span.end;
            let suffix = boundary_index(span, pos).is_some()
                && (pos < span.end || span.base == span.end)
                && (span.stat.size < at.size || want_end > span.end);
            if prefix || suffix {
                let delta = if prefix { span.base - pos } else { want_end.saturating_sub(span.resume_at()) };
                if best.is_none_or(|(d, _)| delta < d) {
                    best = Some((delta, index));
                }
            }
        }
        if let Some((_, index)) = best {
            let span = &entry.spans[index];
            return WindowPlan::Extend {
                index, prior: span.stat, base: span.base, end: span.end, probe: span.probe, resume: span.resume_at(),
            };
        }
        WindowPlan::Miss
    }

    fn evict_for(&mut self, add_bytes: usize, keep: &Path) {
        while self.total_bytes.saturating_add(add_bytes) > ROOM_WINDOW_CACHE_MAX_BYTES
            || self.rooms.len() > ROOM_WINDOW_CACHE_MAX_ROOMS
        {
            let victim_key = self
                .rooms
                .iter()
                .filter(|(k, _)| k.as_path() != keep)
                .min_by_key(|(_, e)| e.tick)
                .map(|(k, _)| k.clone())
                .or_else(|| self.rooms.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()));
            let Some(victim_key) = victim_key else { break };
            self.remove_room(&victim_key);
        }
    }

    fn insert_span(&mut self, path: PathBuf, span: CachedSpan) {
        let at = span.stat;
        let bytes = span.bytes();
        if bytes > ROOM_WINDOW_CACHE_MAX_BYTES {
            return;
        }
        self.prune_invalid(&path, &at);
        self.evict_for(bytes, &path);
        if self.total_bytes.saturating_add(bytes) > ROOM_WINDOW_CACHE_MAX_BYTES {
            return;
        }
        let tick = self.next_tick();
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        let entry = self
            .rooms
            .entry(path.clone())
            .or_insert_with(|| RoomWindowEntry { tick, dev: at.dev, ino: at.ino, spans: Vec::new() });
        entry.tick = tick;
        entry.spans.push(span);
        if self.rooms.len() > ROOM_WINDOW_CACHE_MAX_ROOMS {
            self.evict_for(0, &path);
        }
    }
}

/// The chat store as the census's [`Rooms`].
pub struct ChatRooms {
    store: ChatStore,
    settings: Settings,
    /// Pass-scoped caught-up owed index snapshot held only for the duration of one `census_parted` loop
    /// (`PassRoomsGuard` clears it on drop -> zero resident memory between passes).
    pass_rooms: std::sync::Mutex<Option<std::sync::Arc<crate::owedindex::RoomsSnapshot>>>,
    /// Persistent bounded LRU room-window cache with 4 KiB tail SHA-256 verification and incremental
    /// append extension across beacon passes (registered in `Beacons::heap_census`).
    room_windows: std::sync::Mutex<RoomWindowCache>,
}

/// RAII guard that binds the pass-scoped owed-index snapshot across one multi-seat census pass
/// and clears it immediately when the pass ends (persistent `room_windows` stays warm across passes).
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
        ChatRooms {
            store,
            settings,
            pass_rooms: std::sync::Mutex::new(None),
            room_windows: std::sync::Mutex::new(RoomWindowCache::default()),
        }
    }

    /// Heap census reading for `ChatRooms`' persistent bounded LRU room-window cache.
    pub(crate) fn heap_census(&self) -> fleetd_infra::heap::Reading {
        fleetd_infra::heap::Reading::new(
            "chat.beacons.backlog.windows",
            "backlog_rooms.rs:ChatRooms::room_windows",
            "ROOM_WINDOW_CACHE_MAX_ROOMS / ROOM_WINDOW_CACHE_MAX_BYTES",
        )
        .bound(ROOM_WINDOW_CACHE_MAX_ROOMS)
        .bound_bytes(ROOM_WINDOW_CACHE_MAX_BYTES as u64)
        .read(&self.room_windows, |r, cache| {
            r.entries(cache.rooms.len()).bytes(cache.total_bytes as u64)
        })
    }

    /// Bind pass-scoped owed-index snapshot for the duration of one multi-seat census pass; dropped automatically at pass end.
    pub(crate) fn begin_pass(&self) -> Option<PassRoomsGuard<'_>> {
        if self.settings.int("beacons.census_rooms_from_index") != 0 {
            let snap = std::sync::Arc::new(crate::owedindex::rooms_snapshot(&self.store));
            *self.pass_rooms.lock().unwrap_or_else(|e| e.into_inner()) = Some(snap);
        }
        Some(PassRoomsGuard { rooms: self })
    }

    fn read_window_raw(&self, room: &str, at: &RoomStat, pos: u64, cap: u64) -> Option<delivery::Window> {
        #[cfg(test)]
        PASS_WINDOW_DISK_READS.with(|c| c.set(c.get() + 1));
        let cur = Value::Object(cursor::state(at.dev, at.ino, pos, None, None, false, 0, cursor::Anchor::Start));
        let mut win = delivery::window_holding(&self.store, room, &cur, Some(cap as usize), false).ok()??;
        for (row, _, _) in &mut win.entries {
            if let Some(r) = row.as_mut() {
                slim_backlog_row(r);
            }
        }
        Some(win)
    }
}

fn matches_room_stat(got: &delivery::Window, at: &RoomStat, expected_base: u64) -> bool {
    got.dev == Some(at.dev)
        && got.ino == Some(at.ino)
        && got.file_size == Some(at.size)
        && got.ct == Some(at.ctime_ns)
        && got.base == expected_base
        && !got.replaced
}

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

    fn fingerprint(&self, scope: &Scope) -> String {
        let s = self.settings.snapshot();
        json!({
            "aliases": scope.aliases,
            "home": scope.home,
            "mute": scope.mute,
            "project_only": scope.project_only,
            "tracked": scope.tracked,
            "pair_room_addressed": s.flag("chat.pair_room_addressed"),
            "broadcast_lead_only": s.flag("wake.broadcast_lead_only"),
            "broadcast_any_room": s.flag("wake.broadcast_any_room"),
            "broadcast_act_crosses_projects": s.flag("wake.broadcast_act_crosses_projects"),
            "owner_names": crate::needs_act::owner_names(&s),
            "lean": s.flag("chat.lean"),
            "urgent_words": s.words("needs_act.urgent_words"),
            "urgent_over_fyi_words": s.words("needs_act.urgent_over_fyi_words"),
            "dm_ask_words": s.words("chat.dm_ask_words"),
        })
        .to_string()
    }

    fn setting(&self, key: &str) -> i64 {
        self.settings.int(key)
    }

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

    fn pair(&self, room: &str, seat: &str, session: &str) -> Result<Pair, String> {
        let epoch = cursor::journal_epoch(&self.store, room)?;
        let (mut cur, fault) = cursor::checked(&self.store, room, seat, Some(session), false);
        let (mut wake, wake_fault) = cursor::checked(&self.store, room, seat, Some(session), true);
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

    fn window(&self, room: &str, at: &RoomStat, pos: u64, cap: u64) -> Option<Window> {
        let want_end = at.size.min(pos.saturating_add(cap));
        let path = self.store.room_path(room);
        if pos < at.size && cap > 0 {
            let plan = {
                let mut cache = self.room_windows.lock().unwrap_or_else(|e| e.into_inner());
                cache.plan(&path, at, pos, want_end)
            };
            match plan {
                WindowPlan::Hit(win) => return Some(win),
                WindowPlan::Extend { index, prior, base, end, probe, resume } => {
                    // Take only this planned span. Preserve sibling spans across appends so other seats'
                    // cached windows in the same room survive without cold re-reads.
                    let taken = {
                        let mut cache = self.room_windows.lock().unwrap_or_else(|e| e.into_inner());
                        let span = cache.rooms.get_mut(&path).and_then(|room| {
                            let s = room.spans.get(index)?;
                            if (s.stat, s.base, s.end, s.probe, s.resume_at()) != (prior, base, end, probe, resume) {
                                return None;
                            }
                            Some(room.spans.swap_remove(index))
                        });
                        if let Some(s) = &span {
                            cache.total_bytes = cache.total_bytes.saturating_sub(s.bytes());
                            if cache.rooms.get(&path).is_some_and(|r| r.spans.is_empty()) {
                                cache.remove_room(&path);
                            }
                        }
                        span
                    };
                    if let Some(mut span) = taken {
                        if prior != *at && read_probe(&path, at, base, end) != Some(probe) {
                            // Overwrite/rewrite detected: fail-closed and evict all sibling spans for this room
                            // plus delivery's raw tail cache.
                            self.room_windows.lock().unwrap_or_else(|e| e.into_inner()).remove_room(&path);
                            delivery::evict_room_tail(&path);
                        } else {
                            let prefix = pos < base;
                            let delta = if prefix { Some((pos, base - pos)) }
                                else if want_end > end { Some((resume, want_end - resume)) }
                                else { None };
                            let complete = match delta {
                                None => true,
                                Some((start, len)) => self.read_window_raw(room, at, start, len)
                                    .filter(|got| matches_room_stat(got, at, start))
                                    .filter(|got| !prefix || got.entries.last().map(|e| e.2) == Some(base))
                                    .is_some_and(|mut got| {
                                        span.row_heap = span.row_heap.saturating_add(row_heap(&got.entries));
                                        if prefix {
                                            got.entries.append(&mut span.entries);
                                            span.entries = got.entries;
                                            span.base = pos;
                                        } else {
                                            span.entries.extend(got.entries);
                                            span.end = want_end;
                                        }
                                        true
                                    }),
                            };
                            if complete {
                                if let Some(win) = slice_span(&span, at, pos, want_end) {
                                    let next_probe = if delta.is_some() {
                                        read_probe(&path, at, span.base, span.end)
                                    } else {
                                        Some(span.probe)
                                    };
                                    if let Some(next) = next_probe {
                                        span.probe = next;
                                        span.stat = *at;
                                        self.room_windows.lock().unwrap_or_else(|e| e.into_inner()).insert_span(path, span);
                                    }
                                    return Some(win);
                                }
                            }
                        }
                    }
                }
                WindowPlan::Miss => {}
            }
            let got = self.read_window_raw(room, at, pos, cap)?;
            if matches_room_stat(&got, at, pos) {
                if let Some(probe) = read_probe(&path, at, pos, want_end) {
                    let entries = got.entries.clone();
                    let span = CachedSpan { stat: *at, base: pos, end: want_end, probe, row_heap: row_heap(&entries), entries };
                    self.room_windows
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert_span(path, span);
                }
            }
            return Some(Window { dev: got.dev?, ino: got.ino?, base: got.base, entries: got.entries, truncated: got.truncated });
        }
        let got = self.read_window_raw(room, at, pos, cap)?;
        Some(Window { dev: got.dev?, ino: got.ino?, base: got.base, entries: got.entries, truncated: got.truncated })
    }

    fn deliverable(&self, row: &Row, seat: &str, room: &str, scope: &Scope) -> bool {
        deliverable::deliverable(&self.settings, row, seat, room, scope, false, true)
    }

    fn acks(&self, row: &Row, seat: &str, session: &str) -> Vec<String> {
        delivery::acks_of(row, seat, &SessionKey::Of(Some(session.to_owned())))
    }

    fn recorded(&self, room: &str, seat: &str, session: &str) -> Result<(BTreeSet<String>, Value), String> {
        let path = self.store.ack_path(room);
        let before = stamp(&path)?;
        if before.is_null() {
            return Ok((BTreeSet::new(), before));
        }
        // Compact MAP_TAILS-backed session index (no full Vec<Row> retention in chat.pending.ack_tails).
        let (ids, fault) = crate::pending::ack_recorded_for_session(&self.store, room, seat, session);
        if let Some(fault) = fault {
            return Err(fault);
        }
        if stamp(&path)? != before {
            return Err("ack state moved during census".to_owned());
        }
        Ok((ids, before))
    }

    fn ack_stamp(&self, room: &str) -> Result<Value, String> {
        stamp(&self.store.ack_path(room))
    }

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
    fn wave7_growth_checks_the_head_even_when_the_tail_matches() {
        let (dir, rooms) = temp("grow-rewrite");
        let path = rooms.store.room_path("main");
        let body = json!({"id":"old"}).to_string() + "\n" + &"{\"id\":\"pad\"}\n".repeat(600);
        std::fs::write(&path, &body).unwrap();
        let first = rooms.stat("main").unwrap().unwrap();
        rooms.window("main", &first, 0, first.size).unwrap();
        std::fs::write(&path, body.replacen("old", "new", 1) + "{\"id\":\"last\"}\n").unwrap();
        let after = rooms.stat("main").unwrap().unwrap();
        assert_eq!(first.ino, after.ino);
        let win = rooms.window("main", &after, 0, after.size).unwrap();
        assert_eq!(win.entries[0].0.as_ref().unwrap()["id"], "new");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wave7_room_heap_counts_parsed_rows_across_extensions() {
        let (dir, rooms) = temp("heap");
        let path = rooms.store.room_path("main");
        let line = "{\"id\":\"small\",\"nested\":[{\"a\":1}]}\n";
        let n = line.len() as u64;
        std::fs::write(&path, line.repeat(100)).unwrap();
        for (start, end) in [(10, 30), (0, 30), (0, 100), (0, 120)] {
            if end == 120 { std::fs::write(&path, line.repeat(120)).unwrap(); }
            let at = rooms.stat("main").unwrap().unwrap();
            let win = rooms.window("main", &at, start * n, (end - start) * n).unwrap();
            assert_eq!(win.entries.len() as u64, end - start);
            let floor = std::mem::size_of_val(win.entries.as_slice()) as u64 + win.entries.iter()
                .map(|e| fleetd_infra::heap::json_object_bytes_unsampled(e.0.as_ref().unwrap())).sum::<u64>();
            let bytes = rooms.heap_census().bytes.expect("local room cache is unlocked");
            assert!(bytes >= floor && bytes <= ROOM_WINDOW_CACHE_MAX_BYTES as u64, "{bytes} charged, {floor} retained");
        }
        std::fs::remove_dir_all(dir).unwrap();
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

    /// A settled journal is one per-room fact: three seats' pairs read it from disk once. A journal that changes is
    /// read again, and a prepared one still refuses the pair.
    #[test]
    fn the_census_reads_a_rooms_settled_journal_once_not_per_seat() {
        let (dir, rooms) = temp("journal");
        let journal = cursor::cursor_dir(&rooms.store).join(".cursor-txn-room.main.json");
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        std::fs::write(&journal, b"{\"tx\":\"t1\",\"state\":\"prepared\"}\n{\"tx\":\"t1\",\"state\":\"committed\"}\n").unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3)); // past statkey's racy window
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

    #[test]
    fn slim_cached_spans_hold_multiple_signed_rooms_without_lru_thrashing_and_preserve_parity() {
        let (dir, rooms) = temp("slim-thrash");
        let ksig = json!({
            "v": 1,
            "alg": "ed25519",
            "pk": "a".repeat(64),
            "sig": "b".repeat(128),
            "key_id": "key-0123456789abcdef",
            "shown_answers": ["000011112222", "333344445555"]
        });
        let rtext = "quoted parent body ".repeat(16);
        let pad_text = "status update payload ".repeat(8);
        // 4 signed rooms x ~1.4 MiB on disk (~24 MiB unslimmed heap total > old 16 MiB cap -> thrashes on pass 2).
        let names = ["room-0", "room-1", "room-2", "room-3"];
        for (ri, rname) in names.iter().enumerate() {
            let mut body = String::new();
            for i in 0..1400 {
                let row = json!({
                    "id": format!("r{ri}-{i:04}"),
                    "ts": "2026-12-24T00:00:00Z",
                    "from": "seat-b",
                    "text": format!("@seat-a [MELD 1] {pad_text} #{i}"),
                    "ksig": &ksig,
                    "rtext": &rtext,
                    "rts": "2026-12-23T23:59:00Z",
                    "reply_to": "parent-0000",
                    "owner_words": ["ignored-meta"],
                    "addressees": [{
                        "raw": "seat-a",
                        "canonical": "seat-a",
                        "membership": "JOINED",
                        "routed_from": "seat-a",
                        "program": "claude",
                        "seat_id": "sid-unused-0123456789"
                    }]
                });
                body.push_str(&row.to_string());
                body.push('\n');
            }
            // Include an id-less row to prove row_key canonical-hash fallback keeps full row intact.
            body.push_str(&json!({"from": "seat-b", "text": "no id row", "extra": 42}).to_string());
            body.push('\n');
            std::fs::write(rooms.store.room_path(rname), body).unwrap();
        }
        let stats: Vec<RoomStat> = names.iter().map(|r| rooms.stat(r).unwrap().unwrap()).collect();

        PASS_WINDOW_DISK_READS.with(|c| c.set(0));
        // Pass 1: cold read all 4 rooms.
        for (rname, st) in names.iter().zip(&stats) {
            let win = rooms.window(rname, st, 0, st.size).unwrap();
            assert_eq!(win.entries.len(), 1401);
            // Parity checks on slimmed row + id-less row.
            let first = win.entries[0].0.as_ref().unwrap();
            let scope = Scope { home: Some((*rname).into()), ..Scope::default() };
            assert!(rooms.deliverable(first, "seat-a", rname, &scope));
            assert_eq!(rooms.row_key(first), format!("r{}-0000", &rname[5..]));
            let idless = win.entries[1400].0.as_ref().unwrap();
            assert!(rooms.row_key(idless).starts_with('@'));
            assert_eq!(idless.get("extra"), Some(&json!(42)));
        }
        let after_cold = PASS_WINDOW_DISK_READS.with(std::cell::Cell::get);
        assert_eq!(after_cold, 4, "cold pass should read each room once");

        // Pass 2: all 4 rooms must stay cached (0 additional disk reads, no LRU thrashing).
        for (rname, st) in names.iter().zip(&stats) {
            let win = rooms.window(rname, st, 0, st.size).unwrap();
            assert_eq!(win.entries.len(), 1401);
        }
        let after_warm = PASS_WINDOW_DISK_READS.with(std::cell::Cell::get);
        assert_eq!(
            after_warm - after_cold,
            0,
            "warm pass over 4 signed rooms thrashed LRU and re-read {} times",
            after_warm - after_cold
        );
        let census = rooms.heap_census();
        assert_eq!(census.entries, 4, "all 4 signed rooms must remain resident: {census:?}");

        // Large active rooms totaling >48 MiB slimmed heap must also stay resident without LRU thrash.
        let big_pad = "a".repeat(15 * 1024);
        let big = [("primary-a", 2100usize), ("primary-b", 1100usize)];
        for (rname, rows) in big {
            let mut body = String::with_capacity(rows * (15 * 1024 + 128));
            for i in 0..rows {
                body.push_str(&json!({"id": format!("{rname}-{i:04}"), "ts": "2026-12-24T00:00:00Z", "from": "seat-b", "text": format!("@seat-a {big_pad} #{i}")}).to_string());
                body.push('\n');
            }
            std::fs::write(rooms.store.room_path(rname), body).unwrap();
        }
        let bstats: Vec<RoomStat> = big.iter().map(|(r, _)| rooms.stat(r).unwrap().unwrap()).collect();
        PASS_WINDOW_DISK_READS.with(|c| c.set(0));
        for pass in 0..2 {
            for ((rname, rows), st) in big.iter().zip(&bstats) {
                assert_eq!(rooms.window(rname, st, 0, st.size).unwrap().entries.len(), *rows);
            }
            assert_eq!(PASS_WINDOW_DISK_READS.with(std::cell::Cell::get), 2, "pass {pass} must not thrash >48 MiB rooms");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// danger: stuck: extending one seat's span after a small room append wipes sibling seats' cached spans in RoomWindowCache, forcing 2 MiB cold re-reads per seat on fleetd-beacon-pass
    #[test]
    fn multi_seat_room_windows_survive_append_without_cold_reread_and_fail_closed_on_rewrite() {
        use std::io::Write;
        let (dir, rooms) = temp("multi-seat-append");
        let path = rooms.store.room_path("shared");
        // > 3.3 MiB room with cap = 1.1 MiB (> delivery.rs 1 MiB TAIL_CACHE_MAX_ENTRY_BYTES, matching live 2 MiB room cap).
        let pad = "p".repeat(11 * 1024);
        let mut body = String::with_capacity(320 * 11_500);
        let mut offsets = Vec::new();
        for i in 0..310usize {
            offsets.push(body.len() as u64);
            body.push_str(&json!({"id": format!("m{i:04}"), "ts": "2026-12-25T00:00:00Z", "from": "seat-x", "text": format!("@all msg {i} {pad}")}).to_string());
            body.push('\n');
        }
        std::fs::write(&path, &body).unwrap();
        let st1 = rooms.stat("shared").unwrap().unwrap();
        let cap = 1100 * 1024u64;
        let p0 = offsets[0];
        let p1 = offsets[100];
        let p2 = offsets[200];

        // Cold pass: 3 seats at distinct cursor offsets cache 3 spans for the same room.
        let w0 = rooms.window("shared", &st1, p0, cap).unwrap();
        let w1 = rooms.window("shared", &st1, p1, cap).unwrap();
        let w2 = rooms.window("shared", &st1, p2, cap).unwrap();
        assert!(!w0.entries.is_empty() && !w1.entries.is_empty() && !w2.entries.is_empty());

        // Append one 200 B message (typical live traffic between beacon passes).
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, "{}", json!({"id": "m0310", "ts": "2026-12-25T00:01:00Z", "from": "seat-x", "text": "@all appended"})).unwrap();
        drop(f);
        let st2 = rooms.stat("shared").unwrap().unwrap();

        PASS_WINDOW_DISK_READS.with(|c| c.set(0));
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let a0 = rooms.window("shared", &st2, p0, cap).unwrap();
        let a1 = rooms.window("shared", &st2, p1, cap).unwrap();
        let a2 = rooms.window("shared", &st2, p2, cap).unwrap();
        let used = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        let raw_reads = PASS_WINDOW_DISK_READS.with(std::cell::Cell::get);

        let fresh = ChatRooms::new(rooms.store.clone(), rooms.settings.clone());
        assert_eq!(a0.entries, fresh.window("shared", &st2, p0, cap).unwrap().entries);
        assert_eq!(a1.entries, fresh.window("shared", &st2, p1, cap).unwrap().entries);
        assert_eq!(a2.entries, fresh.window("shared", &st2, p2, cap).unwrap().entries);
        assert!(raw_reads <= 1, "only tail span p2 should read appended delta, got {raw_reads} raw window reads");
        assert!(used < 64 * 1024, "3 warm seat windows after 200 B append read {used} B (expected < 64 KiB, not cold 1.1 MiB re-reads)");

        // Fail-closed overwrite check: rewriting interior bytes at head + growing must invalidate and read updated rows.
        let mut mutated = std::fs::read_to_string(&path).unwrap();
        mutated = mutated.replacen("msg 0 ", "mod 0 ", 1);
        mutated.push_str(&json!({"id": "m0311", "ts": "2026-12-25T00:02:00Z", "from": "seat-x", "text": "@all after-rewrite"}).to_string());
        mutated.push('\n');
        std::fs::write(&path, mutated).unwrap();
        let st3 = rooms.stat("shared").unwrap().unwrap();
        let after_rw = rooms.window("shared", &st3, p0, cap).unwrap();
        assert!(after_rw.entries[0].0.as_ref().unwrap()["text"].as_str().unwrap().contains("mod 0 "));
        let _ = std::fs::remove_dir_all(dir);
    }
}
