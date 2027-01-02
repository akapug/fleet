
use crate::cursor;
use crate::error::Result;
use crate::meld::standing::{self, StandingRow, CARRY_SUFFIX};
use crate::render::Row;
use crate::settings::Settings;
use crate::statkey::Lru;
use crate::store::{atomic_write, slug, ChatStore, LOCK_FAMILY, ROWHOME_FAMILY};
use fleetd_infra::fs::LockGuard;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Retained-row-ID file byte budget before trimming to the newest half.
pub(crate) const ROW_HOME_KEEP_BYTES: u64 = 1_048_576;

/// `_remapped(row, old, cut, new, mapping)`: the row on the new file. `off`/`base` move back by the cut; `ct` is the old
/// generation's and is dropped; `at` (the [dev, ino, off] witness) moves only when it named the old file at the row's own
/// offset; `held`/`done` occurrence tokens naming the old file are respelled for the new one, or dropped when they name a
/// start the cut removed.
pub fn remapped(
    row: &Map<String, Value>,
    old: (u64, u64),
    cut: u64,
    new: (u64, u64),
    mapping: &BTreeMap<u64, String>,
) -> Map<String, Value> {
    let mut out = row.clone();
    out.insert("dev".into(), Value::from(new.0));
    out.insert("ino".into(), Value::from(new.1));
    out.remove("ct");
    let off = row.get("off").and_then(Value::as_u64).unwrap_or(0);
    out.insert("off".into(), Value::from(off.saturating_sub(cut)));
    let base = row.get("base").and_then(Value::as_u64).unwrap_or(0);
    out.insert("base".into(), Value::from(base.saturating_sub(cut)));
    if let Some(Value::Array(at)) = row.get("at") {
        let named = at.len() == 3
            && at[0].as_u64() == Some(old.0)
            && at[1].as_u64() == Some(old.1)
            && at[2].as_u64() == Some(off);
        if named {
            out.insert("at".into(), json!([new.0, new.1, off.saturating_sub(cut)]));
        }
    }
    for field in ["held", "done"] {
        let tokens: Vec<String> = row
            .get(field)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let mut moved: BTreeSet<String> = BTreeSet::new();
        for token in tokens {
            if let Some(parts) = cursor::occurrence_parts(&token) {
                if (parts.0, parts.1) == old {
                    if let Some(to) = mapping.get(&parts.2) {
                        moved.insert(to.clone());
                    }
                }
            }
        }
        cursor::set_tokens(&mut out, field, moved);
    }
    out
}

/// `remap_cursors(room, old, cut, new, retained_starts, install)`: every cursor of `room` whose `[dev, ino]` is `old` onto `new`,
/// and `install` (the file replace), in one cursor transaction. `retained_starts` are the byte offsets of the rows the cut kept;
/// each occurrence of the old file at a retained start maps to its new offset (`start - cut`). -> (whether the transaction landed,
/// how many cursors it moved).
pub fn remap_cursors(
    store: &ChatStore,
    room: &str,
    old: (u64, u64),
    cut: u64,
    new: (u64, u64),
    retained_starts: &[u64],
    install: &dyn Fn() -> std::io::Result<()>,
) -> Result<(bool, usize)> {
    let key = slug(room);
    let items = cursor::entries(store, &key)?;
    remap_cursors_items(store, old, cut, new, retained_starts, &items, install)
}

fn remap_cursors_items(
    store: &ChatStore,
    old: (u64, u64),
    cut: u64,
    new: (u64, u64),
    retained_starts: &[u64],
    items: &[cursor::CursorName],
    install: &dyn Fn() -> std::io::Result<()>,
) -> Result<(bool, usize)> {
    let mut mapping: BTreeMap<u64, String> = BTreeMap::new();
    for start in retained_starts {
        mapping.insert(
            *start,
            cursor::occurrence(new.0, new.1, start.saturating_sub(cut)),
        );
    }
    let mut updates: BTreeMap<PathBuf, Value> = BTreeMap::new();
    for name in items {
        let bytes = match fleetd_infra::fs::read_regular(&name.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let row = serde_json::from_slice::<Value>(&bytes)?;
        let Some(row) = row.as_object() else {
            return Err(crate::error::ChatError::UnknownStorage(format!(
                "cursor {} is not a JSON object",
                name.path.display()
            )));
        };
        let same = row.get("dev").and_then(Value::as_u64) == Some(old.0)
            && row.get("ino").and_then(Value::as_u64) == Some(old.1);
        if same {
            updates.insert(
                name.path.clone(),
                Value::Object(remapped(row, old, cut, new, &mapping)),
            );
        }
    }
    let moved = updates.len();
    Ok((cursor::commit_with_finish(store, updates, install), moved))
}

/// Remap every cursor of `room` whose `[dev, ino]` is `old` onto `new` using a per-line
/// [`Offsets`] map, and run `install` inside one cursor transaction (`cursor::commit_with_finish`).
/// Caller must already hold `cursor::lock_room(store, room)`.
pub(crate) fn remap_cursors_with_offsets(
    store: &ChatStore,
    room: &str,
    old: (u64, u64),
    new: (u64, u64),
    map: &Offsets,
    install: &dyn Fn() -> std::io::Result<()>,
) -> Result<(bool, usize)> {
    let key = slug(room);
    let items = cursor::entries(store, &key)?;
    let mut updates: BTreeMap<PathBuf, Value> = BTreeMap::new();
    for name in &items {
        let bytes = match fleetd_infra::fs::read_regular(&name.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let row = serde_json::from_slice::<Value>(&bytes)?;
        let Some(row) = row.as_object() else {
            return Err(crate::error::ChatError::UnknownStorage(format!(
                "cursor {} is not a JSON object",
                name.path.display()
            )));
        };
        let same = row.get("dev").and_then(Value::as_u64) == Some(old.0)
            && row.get("ino").and_then(Value::as_u64) == Some(old.1);
        if same {
            updates.insert(
                name.path.clone(),
                Value::Object(remap_cursor(row, old, new, map)),
            );
        }
    }
    let moved = updates.len();
    Ok((cursor::commit_with_finish(store, updates, install), moved))
}

struct RoomEstateGuard {
    _txn: cursor::Closure,
    _guards: Vec<LockGuard>,
}

fn take_cursor_lock(store: &ChatStore, name: &str, cutoff: Option<Instant>) -> Result<LockGuard> {
    let path = store.state_path(LOCK_FAMILY, name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let settings = store.settings();
    let shared = Instant::now() + fleetd_infra::time::safe_duration_secs(settings.number("chat.shared_lock_wait_s").max(0.0));
    let poll = crate::settings::LOCK_POLL;
    let deadline = cutoff.map_or(shared, |at| at.min(shared));
    cursor::check_cutoff(cutoff)?;
    let guard = LockGuard::exclusive_until(&path, deadline, poll)?;
    cursor::check_cutoff(cutoff)?;
    Ok(guard)
}

fn lock_room_estate_until(
    store: &ChatStore,
    room: &str,
    extra_paths: &[PathBuf],
    cutoff: Option<Instant>,
) -> Result<(RoomEstateGuard, Vec<cursor::CursorName>)> {
    let key = slug(room);
    let mut guards = Vec::new();
    guards.push(take_cursor_lock(store, ".cursor-topology.lock", cutoff)?);
    guards.push(take_cursor_lock(store, &format!(".cursor-room.{key}.lock"), cutoff)?);
    let items = cursor::entries(store, &key)?;
    let mut seats: BTreeSet<String> = items.iter().map(|i| i.seat_key.clone()).collect();
    for p in extra_paths {
        if let Some(n) = cursor::parse_cursor_path(p) {
            seats.insert(n.seat_key);
        }
    }
    for seat in &seats {
        guards.push(take_cursor_lock(store, &format!(".cursor-estate.{seat}.lock"), cutoff)?);
    }
    let txn = cursor::lock_room_until(store, &key, cutoff)?;
    Ok((RoomEstateGuard { _txn: txn, _guards: guards }, items))
}

fn remap_cursors_bounded(
    store: &ChatStore,
    room: &str,
    files: ((u64, u64), (u64, u64)),
    cut: u64,
    retained_starts: &[u64],
    deadline: Instant,
    install: &dyn Fn() -> std::io::Result<()>,
) -> Result<(bool, usize)> {
    let (_guard, items) = lock_room_estate_until(store, room, &[], Some(deadline))?;
    remap_cursors_items(store, files.0, cut, files.1, retained_starts, &items, install)
}


pub(crate) const REBORN_KEEP: usize = 256;

pub(crate) fn reborn_path(store: &ChatStore, room: &str) -> PathBuf {
    store.state_path(ROWHOME_FAMILY, &format!("{}.reborn", slug(room)))
}

pub(crate) fn boot_id() -> String {
    fleetd_infra::proc::host_boot_id().unwrap_or_default()
}

/// `rowhome.reborn`: append one cut step to `state/rowhome/<room>.reborn`, trimming past `2 * REBORN_KEEP`.
pub(crate) fn record_reborn(store: &ChatStore, room: &str, old: (u64, u64), new: (u64, u64), cut: u64) -> std::io::Result<()> {
    let path = reborn_path(store, room);
    if let Some(parent) = path.parent() { fs::create_dir_all(parent)?; }
    let mut line = serde_json::to_vec(&json!({"old": [old.0, old.1], "new": [new.0, new.1], "cut": cut}))
        .map_err(std::io::Error::other)?;
    line.push(b'\n');
    let mut append_opts = fs::OpenOptions::new();
    append_opts.create(true).append(true);
    let mut fh = fleetd_infra::fs::open_no_follow(&path, &mut append_opts, false)?;
    if !fh.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "reborn path must be a regular file",
        ));
    }
    fh.write_all(&line)?;
    let data = fleetd_infra::fs::read_regular(&path)?;
    let lines: Vec<&[u8]> = data.split_inclusive(|&b| b == b'\n').collect();
    if lines.len() > 2 * REBORN_KEEP {
        let mut out = serde_json::to_vec(&json!({"trimmed": boot_id()})).map_err(std::io::Error::other)?;
        out.push(b'\n');
        for l in &lines[lines.len().saturating_sub(REBORN_KEEP)..] {
            let trimmed = serde_json::from_slice::<Value>(l).ok().and_then(|v| v.as_object().map(|m| m.contains_key("trimmed"))).unwrap_or(false);
            if !trimmed { out.extend_from_slice(l); }
        }
        atomic_write(&path, &out).map_err(std::io::Error::other)?;
    }
    Ok(())
}

type RebornSteps = HashMap<(u64, u64), ((u64, u64), u64)>;

fn reborn_steps(store: &ChatStore, room: &str) -> (RebornSteps, Option<String>) {
    let path = reborn_path(store, room);
    let data = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (HashMap::new(), None),
        Err(_) => return (HashMap::new(), Some(String::new())),
    };
    let (mut steps, mut trimmed) = (HashMap::new(), None);
    for raw in data.split(|&b| b == b'\n') {
        let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(raw) else { continue };
        if let Some(t) = map.get("trimmed") {
            trimmed = Some(t.as_str().unwrap_or("").to_string());
            continue;
        }
        let pair = |k: &str| map.get(k)?.as_array().filter(|a| a.len() == 2).and_then(|a| Some((a[0].as_u64()?, a[1].as_u64()?)));
        if let (Some(old), Some(new), Some(cut)) = (pair("old"), pair("new"), map.get("cut").and_then(Value::as_u64)) {
            steps.insert(old, (new, cut));
        }
    }
    (steps, trimmed)
}

pub(crate) fn carried_forward(store: &ChatStore, room: &str, dev: u64, ino: u64, off: u64, current: (u64, u64)) -> (bool, Option<u64>) {
    let (steps, trimmed) = reborn_steps(store, room);
    let mut at = (dev, ino);
    if !steps.contains_key(&at) {
        if let Some(t) = trimmed {
            let boot = boot_id();
            if t.is_empty() || boot.is_empty() || t == boot { return (true, None); }
        }
        return (false, None);
    }
    let (mut seen, mut cur_off) = (BTreeSet::new(), off);
    while at != current {
        if !seen.insert(at) { return (true, None); }
        let Some(&(next_at, cut)) = steps.get(&at) else { return (true, None) };
        at = next_at;
        cur_off = cur_off.saturating_sub(cut);
    }
    (true, Some(cur_off))
}

/// Total bytes cut along a complete, untrimmed, cycle-free `.reborn` chain from `(dev, ino)` to
/// `current`, or `None` when no proven chain connects them (fail-closed).
pub(crate) fn carried_forward_cut(
    store: &ChatStore,
    room: &str,
    dev: u64,
    ino: u64,
    current: (u64, u64),
) -> Option<u64> {
    let (steps, _trimmed) = reborn_steps(store, room);
    let mut at = (dev, ino);
    if at == current || !steps.contains_key(&at) {
        return None;
    }
    let mut seen = BTreeSet::new();
    let mut total_cut = 0u64;
    while at != current {
        if !seen.insert(at) {
            return None;
        }
        let &(next_at, cut) = steps.get(&at)?;
        total_cut = total_cut.checked_add(cut)?;
        at = next_at;
    }
    Some(total_cut)
}

pub(crate) fn cursor_write_allowed(store: &ChatStore, room: &str, seat: &str, session: Option<&str>, beacon: bool, next: &Value) -> bool {
    let (Some(old), None) = cursor::checked(store, room, seat, session, beacon) else { return true };
    can_advance(store, room, &old, next)
}

/// The same guard when the caller has already read both images under the room lock.
pub(crate) fn can_advance(store: &ChatStore, room: &str, old: &Value, next: &Value) -> bool {
    let (old_pos, new_pos) = (cursor::position(old), cursor::position(next));
    if let Some(st) = fs::symlink_metadata(store.room_path(room)).ok().filter(|st| st.file_type().is_file()) {
        let live = (Some(st.dev()), Some(st.ino()));
        // A park gives way to a place that was read, and to the reset that ends it: held to its offset, it stood for ever.
        if cursor::behind(old_pos, new_pos) && (!cursor::parked(old) || cursor::parked(next)) && (old_pos.0, old_pos.1) == live
            && st.size() >= old_pos.2.unwrap_or(0) && !cursor::replaced_in_place(&st, old)
        {
            return false;
        }
        if (old_pos.0, old_pos.1) == live && new_pos.0.is_some() && new_pos.1.is_some() && (new_pos.0, new_pos.1) != live {
            return false;
        }
    }
    true
}


/// Where a byte offset of the old file lands in the rewritten one (redactrow._offset_mappers).
pub(crate) struct Offsets {
    pub(crate) old_starts: Vec<u64>,
    pub(crate) old_ends: Vec<u64>,
    pub(crate) new_starts: Vec<u64>,
    pub(crate) new_ends: Vec<u64>,
    pub(crate) old_size: u64,
    pub(crate) new_size: u64,
}

impl Offsets {
    pub(crate) fn boundary(&self, off: u64) -> Option<u64> {
        if off == 0 {
            return Some(0);
        }
        if off == self.old_size {
            return Some(self.new_size);
        }
        let s = self
            .old_starts
            .binary_search(&off)
            .ok()
            .map(|i| self.new_starts[i]);
        s.or_else(|| {
            self.old_ends
                .binary_search(&off)
                .ok()
                .map(|i| self.new_ends[i])
        })
    }

    pub(crate) fn start(&self, off: u64) -> u64 {
        // A row's start maps to that row's new start before any boundary rule: the first row of a file the restore moved
        // down starts at byte 0 of the old file and at the restored rows' end in the new one (boundary(0) answers 0).
        if let Ok(i) = self.old_starts.binary_search(&off) {
            return self.new_starts[i];
        }
        if let Some(b) = self.boundary(off) {
            return b;
        }
        if off >= self.old_size || self.old_starts.is_empty() {
            return self.new_size;
        }
        let idx = self
            .old_starts
            .partition_point(|s| *s <= off)
            .saturating_sub(1);
        self.new_starts[idx]
    }

    pub(crate) fn end(&self, off: u64) -> u64 {
        if let Some(b) = self.boundary(off) {
            return b;
        }
        if off >= self.old_size || self.old_ends.is_empty() {
            return self.new_size;
        }
        let idx = self.old_ends.partition_point(|e| *e < off);
        self.new_ends[idx.min(self.new_ends.len() - 1)]
    }
}

/// redactrow._remap_cursor.
pub(crate) fn remap_cursor(row: &Row, old: (u64, u64), new: (u64, u64), map: &Offsets) -> Row {
    let mut out = row.clone();
    out.insert("dev".into(), json!(new.0));
    out.insert("ino".into(), json!(new.1));
    out.remove("ct");
    let old_off = row.get("off").and_then(Value::as_u64).unwrap_or(0);
    let off = map.end(old_off);
    out.insert("off".into(), json!(off));
    if row.contains_key("base") {
        out.insert(
            "base".into(),
            json!(map.end(row.get("base").and_then(Value::as_u64).unwrap_or(0))),
        );
    }
    if row.get("at") == Some(&json!([old.0, old.1, old_off])) {
        out.insert("at".into(), json!([new.0, new.1, off]));
    }
    for field in ["held", "done"] {
        let mut tokens: Vec<String> = row
            .get(field)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|t| cursor::occurrence_parts(&crate::render::py_str(t)))
            .filter(|(d, i, _)| (*d, *i) == old)
            .map(|(_, _, s)| cursor::occurrence(new.0, new.1, map.start(s)))
            .collect();
        tokens.sort();
        tokens.dedup();
        if tokens.is_empty() {
            out.remove(field);
        } else {
            out.insert(field.into(), json!(tokens));
        }
    }
    out
}

// --------------------------------------------------------------------------- re-anchoring by row key across a
// journal restore. The restore writes a room under a new inode, and after a reboot the file the cursors name is
// gone with the tmpfs, so no offset map exists. Each cursor names the row it stands after; the end of that row in
// the file the room now is, is where it stands again. One whose row did not come back stands at the room's start:
// the earliest place that skips no unread row, as delivery.rs resets a cursor that reaches EOF without its anchor
// (duplicate replay is accepted, loss is forbidden). One room's cursors move in one transaction beside the room's
// install (as `remap_cursors` moves them beside a rotation's), so no reader sees a cursor naming a dead inode.
// ---------------------------------------------------------------------------

/// How one room's cursors were put on the room file a restore wrote.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Reanchored {
    /// Stood after a row this file holds: now after that row here.
    pub anchored: usize,
    /// Stood at the room's start (`row: null`, or no anchor at offset 0): at the start here.
    pub start: usize,
    /// Named the live file the restore rewrote: moved down by the restored rows put above it.
    pub shifted: usize,
    /// Stood after a row this file does not hold (journaled without its id, older than the restore window, or never
    /// journaled): at the room's start, so every row the room holds is delivered again rather than one skipped.
    pub rewound: usize,
    /// A WAKE cursor (`.beacon-`) whose row did not come back: where this boot's restore marker lets a position start
    /// (`wake::Mark::start`), so the rows said before the positions were last kept ring no one again. Its read cursor
    /// is rewound, so a read still delivers them.
    pub wake_at_marker: usize,
    /// Would not read or parse as a cursor row: left where it was and counted, never taken for absent.
    pub unreadable: usize,
}

impl Reanchored {
    pub fn add(&mut self, other: Reanchored) {
        self.anchored += other.anchored;
        self.start += other.start;
        self.shifted += other.shifted;
        self.rewound += other.rewound;
        self.wake_at_marker += other.wake_at_marker;
        self.unreadable += other.unreadable;
    }
}

impl Offsets {
    /// The live rows of `old` kept byte for byte `by` bytes further down (the restore puts the journal's rows above them).
    pub(crate) fn shifted(old: &[u8], by: u64) -> Self {
        let mut old_starts = Vec::new();
        let mut old_ends = Vec::new();
        let mut start = 0usize;
        while start < old.len() {
            let end = old[start..].iter().position(|&b| b == b'\n').map_or(old.len(), |i| start + i + 1);
            old_starts.push(start as u64);
            old_ends.push(end as u64);
            start = end;
        }
        let pad = u64::from(!old.is_empty() && !old.ends_with(b"\n"));
        let new_starts = old_starts.iter().map(|s| s + by).collect();
        let mut new_ends: Vec<u64> = old_ends.iter().map(|e| e + by).collect();
        if let Some(last) = new_ends.last_mut() {
            *last += pad;
        }
        Offsets { old_starts, old_ends, new_starts, new_ends, old_size: old.len() as u64, new_size: by + old.len() as u64 + pad }
    }
}

/// The live file a restore rewrote and where its rows went.
pub(crate) struct Shift {
    pub(crate) old: (u64, u64),
    pub(crate) map: Offsets,
}

enum Target {
    Shift,
    /// The offset and the row key it stands after (`None`: the room's start).
    At(u64, Option<String>),
}

/// One room's cursor moves, worked out against the bytes the room will hold, before they are written.
pub(crate) struct Plan {
    moves: Vec<(PathBuf, Map<String, Value>, Target)>,
    pub(crate) counts: Reanchored,
    /// The cursor files that would not read or parse (`counts.unreadable`), for the restore's report.
    pub(crate) unreadable: Vec<PathBuf>,
}

impl Plan {
    pub(crate) fn is_empty(&self) -> bool {
        self.moves.is_empty()
    }

    /// The cursor images on the file `new` (`[dev, ino]`), for one `cursor::commit_with_finish`.
    pub(crate) fn images(&self, new: (u64, u64), shift: Option<&Shift>) -> BTreeMap<PathBuf, Value> {
        let mut out = BTreeMap::new();
        for (path, row, target) in &self.moves {
            let image = match (target, shift) {
                (Target::Shift, Some(s)) => remap_cursor(row, s.old, new, &s.map),
                (Target::Shift, None) => continue,
                (Target::At(off, key), _) => {
                    let mut img = row.clone();
                    img.insert("dev".into(), json!(new.0));
                    img.insert("ino".into(), json!(new.1));
                    img.insert("off".into(), json!(off));
                    let at = |key: &str| row.get(key).and_then(Value::as_u64).unwrap_or(0);
                    img.insert("base".into(), json!(off.saturating_sub(at("off").saturating_sub(at("base")))));
                    img.remove("ct");
                    let key = key.as_ref().map_or(Value::Null, |k| json!(k));
                    img.insert("rid".into(), key.clone());
                    img.insert("v".into(), json!(cursor::CURSOR_VERSION));
                    img.insert("row".into(), key);
                    img.insert("at".into(), json!([new.0, new.1, off]));
                    // held/done name occurrences of the file that is gone: nothing maps them.
                    cursor::set_tokens(&mut img, "held", BTreeSet::new());
                    cursor::set_tokens(&mut img, "done", BTreeSet::new());
                    img
                }
            };
            out.insert(path.clone(), Value::Object(image));
        }
        out
    }
}

/// A room's row as a cursor is placed by it.
pub(crate) struct Said {
    ts: String,
    start: u64,
    pub(crate) end: u64,
    pub(crate) key: String,
}

pub(crate) fn said_rows(body: &[u8]) -> Vec<Said> {
    let mut said = Vec::new();
    let mut start = 0usize;
    while start < body.len() {
        let Some(nl) = body[start..].iter().position(|&b| b == b'\n') else { break };
        let end = start + nl + 1;
        if let Ok(Value::Object(row)) = serde_json::from_slice::<Value>(&body[start..end - 1]) {
            let ts = row.get("ts").and_then(Value::as_str).unwrap_or("").to_owned();
            said.push(Said { ts, start: start as u64, end: end as u64, key: crate::delivery::row_key(&row) });
        }
        start = end;
    }
    said
}

/// Where a cursor stands that has read what was said before `since` and nothing from then on: before the first row
/// stamped then or later, or at `end`.
fn before_first_since(said: &[Said], since: &str, end: u64) -> Target {
    let upto = said.partition_point(|r| r.start < end);
    let at = said[..upto].iter().position(|r| r.ts.as_str() >= since).unwrap_or(upto);
    match at.checked_sub(1) {
        Some(before) => Target::At(said.get(at).map_or(end, |r| r.start.min(end)), Some(said[before].key.clone())),
        None => Target::At(0, None),
    }
}

pub(crate) fn place_since(store: &ChatStore, room: &str, seat: &str, since: &str) -> Result<()> {
    let path = store.room_path(room);
    let body = fleetd_infra::fs::read_regular(&path)?;
    let st = fs::metadata(&path)?;
    let said = said_rows(&body);
    let marker = crate::wake::marker_id(&crate::store::slug(room));
    let end = said.iter().find(|r| r.key == marker).map_or(body.len() as u64, |r| r.end);
    let Target::At(off, key) = before_first_since(&said, since, end) else { return Ok(()) };
    let anchor = key.as_deref().map_or(cursor::Anchor::Start, cursor::Anchor::Key);
    let _held = cursor::minting(store, room, seat, None)?;
    let row = cursor::state(st.dev(), st.ino(), off, key.as_deref(), Some(st.ctime() * 1_000_000_000 + st.ctime_nsec()), false, off, anchor);
    cursor::commit(store, room, seat, None, Some(row.clone()), Some(row))?;
    Ok(())
}

/// The stamp of the oldest row still told after a restart: `store.reach_max_age_s` before `now` ("" with no limit).
pub(crate) fn reach_since(store: &ChatStore, now: u64) -> String {
    let reach = store.reach_max_age_s.max(0) as u64;
    if reach == 0 { String::new() } else { crate::store::format_unix_ts(now.saturating_sub(reach)) }
}

/// Every cursor in the cursor directory by room slug, from one listing.
pub(crate) fn cursors_by_room(store: &ChatStore) -> Result<HashMap<String, Vec<cursor::CursorName>>> {
    let mut out: HashMap<String, Vec<cursor::CursorName>> = HashMap::new();
    let rd = match fs::read_dir(cursor::cursor_dir(store)) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e.into()),
    };
    for name in rd.flatten().filter_map(|e| cursor::parse_cursor_path(&e.path())) {
        out.entry(name.room.clone()).or_default().push(name);
    }
    Ok(out)
}

/// Plan the moves of a room's cursors (`names`) onto a file holding `body`. A cursor already on `here` stands; one on
/// `shift.old` moves by the shift; one with no position (`dev`/`ino` null) is left to the reader that mints it; any other
/// is re-anchored by its row key (`cursor_row`, else `rid`, as readop.rs reads it) at that row's end in `body`, and when
/// `body` holds no such row a read cursor stands at the start (`Reanchored::rewound`), never past a row it may not have read,
/// and a wake cursor after this boot's restore marker (`Reanchored::wake_at_marker`): the restored rows are delivered on
/// read, never rung again.
pub(crate) fn reanchor_plan(names: Vec<cursor::CursorName>, body: &[u8], here: Option<(u64, u64)>, shift: Option<&Shift>, reached: &str, closed: Option<&str>) -> Result<Plan> {
    let said = said_rows(body);
    let ends: HashMap<&str, u64> = said.iter().map(|r| (r.key.as_str(), r.end)).collect();
    let mut plan = Plan { moves: Vec::new(), counts: Reanchored::default(), unreadable: Vec::new() };
    // This boot's restore marker closes the rows the restore put back: a wake cursor whose row is gone stands after it.
    let marker = names.first().map(|n| crate::wake::marker_id(&n.room));
    let marker_end = marker.as_ref().and_then(|m| ends.get(m.as_str()).copied());
    let wake_at = said.iter().find(|r| marker.as_ref() == Some(&r.key)).map(|m| {
        let row = serde_json::from_slice::<Value>(&body[m.start as usize..m.end as usize]).unwrap_or_default();
        match row.get("start_after").and_then(Value::as_str) {
            Some(after) => ends.get(after).map_or((0, None), |end| (*end, Some(after.to_owned()))),
            None => (m.end, marker.clone()),
        }
    });
    for name in names {
        let bytes = match fleetd_infra::fs::read_regular(&name.path) {
            Ok(b) => b,
            // Gone since the listing (a reader retired it): a proven absence, nothing to move.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                plan.counts.unreadable += 1;
                plan.unreadable.push(name.path);
                continue;
            }
        };
        let Ok(Value::Object(row)) = serde_json::from_slice::<Value>(&bytes) else {
            plan.counts.unreadable += 1;
            plan.unreadable.push(name.path);
            continue;
        };
        let (Some(dev), Some(ino)) = (row.get("dev").and_then(Value::as_u64), row.get("ino").and_then(Value::as_u64)) else { continue };
        if Some((dev, ino)) == here {
            continue;
        }
        let (known, key) = cursor::cursor_row(&Value::Object(row.clone()));
        let key = if known { key.map(Some) } else { row.get("rid").and_then(Value::as_str).filter(|r| !r.is_empty()).map(|r| Some(r.to_string())) };
        let restored = |s: &Shift| {
            let live = s.map.new_starts.first().copied().unwrap_or(s.map.new_size);
            key.iter().flatten().any(|k| marker.as_ref() != Some(k) && ends.get(k.as_str()).is_some_and(|end| *end <= live))
        };
        if shift.is_some_and(|s| s.old == (dev, ino) && !restored(s)) {
            plan.counts.shifted += 1;
            plan.moves.push((name.path, row, Target::Shift));
            continue;
        }
        // A restore marker's id is the room's, every boot (wake::marker_id): the marker this cursor stood after closed the
        // previous boot's restore, and the rows posted after it then now sit ABOVE this boot's marker, so its key names a
        // different place here. That marker stood after the row `closed` (the flush mark keeps it), and so does the
        // cursor; when the row did not come back, those before it did not either. A wake cursor stands where this boot's
        // marker lets a position start.
        let stood_on_marker = key.as_ref().is_some_and(|k| k.as_deref() == Some(crate::wake::marker_id(&name.room).as_str()));
        let key = key.filter(|_| !stood_on_marker);
        let off = row.get("off").and_then(Value::as_u64).unwrap_or(0);
        if let (true, Some(end), Some((wake_off, wake_key))) = (stood_on_marker, marker_end, &wake_at) {
            let target = if name.beacon {
                Target::At(*wake_off, wake_key.clone())
            } else if let Some(row) = closed {
                ends.get(row).map_or(Target::At(0, None), |end| Target::At(*end, Some(row.to_owned())))
            } else {
                let ct = row.get("ct").and_then(Value::as_i64).map(|ct| crate::store::format_unix_ts((ct / 1_000_000_000).max(0) as u64));
                before_first_since(&said, ct.as_deref().unwrap_or(reached), end)
            };
            plan.counts.anchored += 1;
            plan.moves.push((name.path, row, target));
            continue;
        }
        let target = match key {
            Some(None) => Some(Target::At(0, None)),
            None if off == 0 => Some(Target::At(0, None)),
            Some(Some(k)) => ends.get(k.as_str()).copied().map(|end| Target::At(end, Some(k))),
            None => None,
        };
        match target {
            Some(t) => {
                if matches!(t, Target::At(0, None)) {
                    plan.counts.start += 1;
                } else {
                    plan.counts.anchored += 1;
                }
                plan.moves.push((name.path, row, t));
            }
            // Waking is not reading: the wake cursor stands where the marker lets it, the read cursor at the start.
            None => {
                let (off, key) = match wake_at.clone().filter(|_| name.beacon) {
                    Some(at) => { plan.counts.wake_at_marker += 1; at }
                    None => { plan.counts.rewound += 1; (0, None) }
                };
                plan.moves.push((name.path, row, Target::At(off, key)));
            }
        }
    }
    Ok(plan)
}

/// parts/receipts.py: a delivery receipt follows its row's occurrence through a rewrite.
pub(crate) struct Receipts<'a> {
    pub(crate) root: PathBuf,
    pub(crate) room: &'a str,
}

impl Receipts<'_> {
    pub(crate) fn hash(parts: &[&str]) -> String {
        fleetd_infra::crypto::sha256_hex(parts.join("\0").as_bytes())
    }
    pub(crate) fn row_dir(&self, id: &str) -> PathBuf {
        self.root.join(Self::hash(&[&slug(self.room), id]))
    }
    pub(crate) fn occ_dir(&self, id: &str, occ: &str) -> PathBuf {
        self.row_dir(id).join(Self::hash(&[occ]))
    }
    pub(crate) fn markers(&self, id: &str, occ: &str) -> std::io::Result<Vec<Row>> {
        let mut names: Vec<PathBuf> = match fs::read_dir(self.occ_dir(id, occ)) {
            Ok(rd) => rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "json"))
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        names.sort();
        let mut out = Vec::new();
        for p in names {
            let mut fh = fleetd_infra::fs::open_no_follow(
                &p,
                fs::OpenOptions::new().read(true),
                true,
            )?;
            let meta = fh.metadata()?;
            if !meta.is_file() || meta.nlink() != 1 {
                return Err(std::io::Error::other("unsafe receipt marker"));
            }
            let mut bytes = Vec::new();
            fh.read_to_end(&mut bytes)?;
            let rec: Value = serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
            let ok = rec.get("row").and_then(Value::as_str) == Some(id)
                && rec.get("room").and_then(Value::as_str) == Some(slug(self.room).as_str());
            match rec {
                Value::Object(m) if ok => out.push(m),
                _ => return Err(std::io::Error::other("receipt marker identity mismatch")),
            }
        }
        Ok(out)
    }
    pub(crate) fn store(&self, rec: &Row, id: &str) -> std::io::Result<()> {
        let occ = rec
            .get("occurrence")
            .and_then(Value::as_str)
            .unwrap_or("legacy");
        let dir = self.occ_dir(id, occ);
        fs::create_dir_all(&dir)?;
        let key = |k: &str| {
            rec.get(k)
                .map(crate::render::py_str)
                .unwrap_or_else(|| "None".into())
        };
        let name = format!("{}.json", Self::hash(&[&key("recipient"), &key("effect")]));
        let mut rec = rec.clone();
        rec.insert("room".into(), json!(slug(self.room)));
        let mut bytes = serde_json::to_vec(&rec).map_err(std::io::Error::other)?;
        bytes.push(b'\n');
        match fleetd_infra::fs::open_no_follow(
            &dir.join(name),
            fs::OpenOptions::new().write(true).create_new(true),
            false,
        ) {
            Ok(mut fh) => {
                fh.write_all(&bytes)?;
                fh.sync_all()
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e),
        }
    }
    pub(crate) fn prune(&self, id: &str, occ: &str) -> bool {
        match fs::remove_dir_all(self.occ_dir(id, occ)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
        let _ = fs::remove_dir(self.row_dir(id));
        true
    }
    pub(crate) fn present(&self) -> bool {
        match fs::read_dir(&self.root) {
            Ok(mut rd) => rd.next().is_some(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => true,
        }
    }
    pub(crate) fn stage(&self, retained: &[(String, String, String)]) -> bool {
        let mut staged = Vec::new();
        for (id, old, new) in retained {
            let moved = self.markers(id, old).and_then(|markers| {
                if !self.prune(id, new) {
                    return Err(std::io::Error::other(
                        "stale receipt occurrence is not removable",
                    ));
                }
                staged.push((id.clone(), old.clone(), new.clone()));
                for mut rec in markers {
                    rec.insert("occurrence".into(), json!(new));
                    self.store(&rec, id)?;
                }
                Ok(())
            });
            if moved.is_err() {
                self.rollback(&staged);
                return false;
            }
        }
        true
    }
    pub(crate) fn rollback(&self, retained: &[(String, String, String)]) {
        for (id, _, new) in retained {
            self.prune(id, new);
        }
    }
    pub(crate) fn finish(&self, retained: &[(String, String, String)]) {
        for (id, old, _) in retained {
            self.prune(id, old);
        }
    }
}


const STATE_GUARD_REL: &str = ".proxywatch-state.lock";
pub(crate) const RECEIPTS_DIR: &str = ".delivery-receipts";
const NEVER_DARK: [&str; 3] = ["HEALTHY", "DOWN", "TURN-STARVED"];
const TRIED_MAX: usize = 4096;
const QUEUE_MAX: usize = 4096;

type RoomKey = (PathBuf, String);

#[derive(Default)]
struct RotateState {
    queue: VecDeque<(RoomKey, ChatStore, String)>,
    queued: HashSet<RoomKey>,
    tried: Lru<RoomKey, u64>,
    worker_running: bool,
}

static ROTATE_STATE: OnceLock<Mutex<RotateState>> = OnceLock::new();
static ROTATE_SETTLED: OnceLock<Condvar> = OnceLock::new();

fn rotate_state() -> &'static Mutex<RotateState> {
    ROTATE_STATE.get_or_init(Default::default)
}

fn rotate_settled() -> &'static Condvar {
    ROTATE_SETTLED.get_or_init(Condvar::new)
}

/// Compact parent metadata stored in `state/rowhome/<room>.refs` for rows cut by rotation,
/// bounded by `chat.row_home_keep_bytes` so replies by exact ID, prefix ID, or timestamp still
/// resolve after rotation without touching live-hit lookup paths.
#[derive(Debug, Clone)]
pub(crate) struct RowRef {
    pub(crate) id: Option<String>,
    pub(crate) ts: String,
    pub(crate) from: String,
}

fn valid_rowhome_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && !id.chars().any(char::is_whitespace)
}

fn append_bounded_rowhome(_store: &ChatStore, path: &Path, payload: &[u8]) -> std::io::Result<()> {
    if payload.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let size = {
        let mut opts = OpenOptions::new();
        opts.create(true).append(true).mode(0o600);
        let mut fh = fleetd_infra::fs::open_no_follow(path, &mut opts, false)?;
        if !fh.metadata()?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "rowhome path must be a regular file",
            ));
        }
        fh.write_all(payload)?;
        fh.metadata()?.len()
    };
    let keep = ROW_HOME_KEEP_BYTES;
    if keep > 0 && size > keep {
        let data = fleetd_infra::fs::read_regular(path)?;
        let start = data.len().saturating_sub((keep / 2) as usize);
        let cut = data[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(0, |p| start + p + 1);
        atomic_write(path, &data[cut..]).map_err(std::io::Error::other)?;
    }
    Ok(())
}

pub(crate) fn remember_rowhome(store: &ChatStore, room: &str, ids: &[String]) -> std::io::Result<()> {
    let mut payload = String::new();
    for id in ids.iter().map(String::as_str).filter(|id| valid_rowhome_id(id)) {
        payload.push_str(id);
        payload.push('\n');
    }
    let path = store.state_path(ROWHOME_FAMILY, &format!("{}.ids", slug(room)));
    append_bounded_rowhome(store, &path, payload.as_bytes())
}

/// Record dropped non-reaction parent refs (`id`, `ts`, `from`) under `state/rowhome/<slug>.refs`,
/// bounded by `chat.row_home_keep_bytes`, so replies by exact ID, prefix ID, or timestamp still
/// resolve after a room rotates.
pub(crate) fn remember_rowhome_refs(store: &ChatStore, room: &str, refs: &[RowRef]) -> std::io::Result<()> {
    let mut payload = Vec::new();
    for entry in refs {
        let id = entry.id.as_deref().filter(|s| valid_rowhome_id(s));
        let ts = entry.ts.trim();
        if id.is_none() && ts.is_empty() {
            continue;
        }
        let mut obj = Map::new();
        if let Some(id) = id {
            obj.insert("id".into(), Value::String(id.to_string()));
        }
        if !ts.is_empty() {
            obj.insert("ts".into(), Value::String(ts.to_string()));
        }
        let from = entry.from.trim();
        if !from.is_empty() {
            obj.insert("from".into(), Value::String(from.to_string()));
        }
        if let Ok(line) = serde_json::to_vec(&Value::Object(obj)) {
            payload.extend_from_slice(&line);
            payload.push(b'\n');
        }
    }
    let path = store.state_path(ROWHOME_FAMILY, &format!("{}.refs", slug(room)));
    append_bounded_rowhome(store, &path, &payload)
}

fn synthetic_rotated_row(id: Option<String>, ts: String, from: String) -> crate::types::ChatRow {
    let mut row = crate::types::ChatRow::new(ts, from, "");
    row.id = id;
    row.text = None;
    row
}

/// Fallback reply-target lookup for a row that rotation already cut out of `room`.
/// Only called after live-room lookup misses (zero extra reads on live hits).
/// Resolves exact ID, unique ID prefix (>= 4 chars), or exact timestamp; returns `None` if the
/// room file no longer exists or if a prefix is ambiguous.
pub(crate) fn find_rotated_reply_target(
    store: &ChatStore,
    room: &str,
    reference: &str,
) -> Option<crate::types::ChatRow> {
    let wanted = reference.trim();
    if wanted.is_empty() || !store.room_path(room).exists() {
        return None;
    }
    let room_slug = slug(room);
    let prefix = wanted.len() >= 4;
    let refs_path = store.state_path(ROWHOME_FAMILY, &format!("{room_slug}.refs"));
    if let Ok(data) = fleetd_infra::fs::read_regular(&refs_path) {
        let mut exact_hit: Option<crate::types::ChatRow> = None;
        let mut prefix_hits: BTreeMap<String, crate::types::ChatRow> = BTreeMap::new();
        for raw in data.split(|&b| b == b'\n') {
            if raw.is_empty() {
                continue;
            }
            let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(raw) else {
                continue;
            };
            let id = obj
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let ts = obj
                .get("ts")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let from = obj
                .get("from")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let is_exact = id.as_deref() == Some(wanted) || (!ts.is_empty() && ts == wanted);
            if is_exact {
                exact_hit = Some(synthetic_rotated_row(id, ts, from));
                continue;
            }
            if let Some(rid) = id.filter(|rid| prefix && rid.starts_with(wanted)) {
                prefix_hits.insert(rid.clone(), synthetic_rotated_row(Some(rid), ts, from));
            }
        }
        if exact_hit.is_some() {
            return exact_hit;
        }
        if prefix_hits.len() == 1 {
            return prefix_hits.into_values().next();
        }
        if prefix_hits.len() > 1 {
            return None;
        }
    }
    // Legacy fallback: rooms rotated with only `state/rowhome/<slug>.ids`.
    let ids_path = store.state_path(ROWHOME_FAMILY, &format!("{room_slug}.ids"));
    let Ok(data) = fleetd_infra::fs::read_regular(&ids_path) else {
        return None;
    };
    let text = String::from_utf8_lossy(&data);
    if !text.contains(wanted) {
        return None;
    }
    let mut id_prefixes: BTreeSet<String> = BTreeSet::new();
    for line in text.split('\n') {
        if line == wanted {
            return Some(synthetic_rotated_row(
                Some(line.to_string()),
                String::new(),
                String::new(),
            ));
        }
        if prefix && line.starts_with(wanted) {
            id_prefixes.insert(line.to_string());
        }
    }
    if id_prefixes.len() == 1 {
        return id_prefixes
            .into_iter()
            .next()
            .map(|rid| synthetic_rotated_row(Some(rid), String::new(), String::new()));
    }
    None
}

/// `rowhome.rooms_of(ref)`: `{id_or_ts -> {room_slug}}` for cut rows remembered in
/// `state/rowhome/*.ids` (and `*.refs` for timestamp lookups when `.ids` has no hit).
pub(crate) fn rowhome_rooms_of(store: &ChatStore, reference: &str) -> BTreeMap<String, BTreeSet<String>> {
    let wanted = reference.trim();
    if wanted.is_empty() {
        return BTreeMap::new();
    }
    let dir = store.state_family_dir(ROWHOME_FAMILY);
    let Ok(rd) = fs::read_dir(&dir) else {
        return BTreeMap::new();
    };
    let mut id_names: Vec<String> = Vec::new();
    let mut ref_names: Vec<String> = Vec::new();
    for entry in rd.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.ends_with(".ids") {
            id_names.push(name);
        } else if name.ends_with(".refs") {
            ref_names.push(name);
        }
    }
    id_names.sort();
    ref_names.sort();
    let prefix = wanted.len() >= 4;
    let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for name in id_names {
        let room_slug = &name[..name.len() - 4];
        let Ok(data) = fleetd_infra::fs::read_regular(&dir.join(&name)) else {
            continue;
        };
        let text = String::from_utf8_lossy(&data);
        if !text.contains(wanted) {
            continue;
        }
        for line in text.split('\n') {
            if line == wanted || (prefix && line.starts_with(wanted)) {
                found
                    .entry(line.to_string())
                    .or_default()
                    .insert(room_slug.to_string());
            }
        }
    }
    if !found.is_empty() {
        return found;
    }
    for name in ref_names {
        let room_slug = &name[..name.len() - 5];
        let Ok(data) = fleetd_infra::fs::read_regular(&dir.join(&name)) else {
            continue;
        };
        let text = String::from_utf8_lossy(&data);
        if !text.contains(wanted) {
            continue;
        }
        for raw in data.split(|&b| b == b'\n') {
            let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(raw) else {
                continue;
            };
            let id = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty());
            let ts = obj.get("ts").and_then(Value::as_str).filter(|s| !s.is_empty());
            let id_match = id.is_some_and(|s| s == wanted || (prefix && s.starts_with(wanted)));
            let ts_match = ts == Some(wanted);
            if id_match || ts_match {
                let key = id.or(ts).unwrap_or(wanted);
                found
                    .entry(key.to_string())
                    .or_default()
                    .insert(room_slug.to_string());
            }
        }
    }
    found
}

/// Maximum age (seconds) a dark family may pin size-cap rotation before giving way to the disk journal.
const DARK_HOLD_MAX_S: f64 = 86_400.0;
/// Rooms larger than `HOLD_BACKSTOP_MULT * room_size_cap_bytes` stop honoring paused-seat holds so
/// `/dev/shm` cannot grow without bound (active beacon holds and journal-proven `mark.n` still hold).
const HOLD_BACKSTOP_MULT: u64 = 4;

fn rested_seats(store: &ChatStore, _settings: &Settings, now: f64) -> BTreeSet<String> {
    let dir = fleetd_seats::lifecycle::rest_dir(store.settings_root());
    let Ok(rd) = fs::read_dir(&dir) else {
        return BTreeSet::new();
    };
    let mut out = BTreeSet::new();
    for entry in rd.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        // Only a bounded rest (`until: Some(...)`) holds live room rotation: an open-ended /
        // permanently rested seat (`until: None`) has no return time and would pin the room at
        // offset 0 forever while all flushed rows are already safe in the disk journal.
        let (resting, until) = crate::look::rest_of(store, stem, now);
        if resting && until.is_some() {
            out.insert(stem.to_lowercase());
        }
    }
    out
}

fn frozen_seats(store: &ChatStore, _settings: &Settings) -> BTreeSet<String> {
    let dir = store.fleet_global().join(".state").join(fleetd_seats::facts::FREEZE_RECORD_DIR);
    let Ok(rd) = fs::read_dir(&dir) else {
        return BTreeSet::new();
    };
    let mut out = BTreeSet::new();
    for entry in rd.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if let Some(stem) = name.strip_suffix(".json") {
            out.insert(stem.to_lowercase());
        }
    }
    out
}

fn dark_families(store: &ChatStore, now: f64) -> BTreeSet<String> {
    let raw_pw = store.fleet_global().join(".state").join("proxywatch.json");
    let Ok(pw_path) = fleetd_infra::fs::shared_target(&raw_pw) else {
        return BTreeSet::new();
    };
    let Ok(bytes) = fleetd_infra::fs::read_regular(&pw_path) else {
        return BTreeSet::new();
    };
    let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(&bytes) else {
        return BTreeSet::new();
    };
    let Some(Value::Object(upstream)) = doc.get("upstream") else {
        return BTreeSet::new();
    };
    let mut out = BTreeSet::new();
    for (family, record) in upstream {
        let Some(rec) = record.as_object() else {
            continue;
        };
        let state = rec.get("state").and_then(Value::as_str);
        if state.is_some_and(|s| NEVER_DARK.contains(&s)) {
            continue;
        }
        let is_dark = match rec.get("dark") {
            Some(Value::Bool(b)) => *b,
            None | Some(Value::Null) => state != Some("UNKNOWN"),
            _ => false,
        };
        let stale = rec
            .get("since")
            .and_then(Value::as_str)
            .and_then(fleetd_infra::time::parse_ts_epoch)
            .is_some_and(|since| now - since > DARK_HOLD_MAX_S);
        if is_dark && !stale {
            out.insert(family.to_lowercase());
        }
    }
    out
}

fn seat_in_family(seat_lower: &str, row: &Map<String, Value>, dark: &BTreeSet<String>) -> bool {
    if row.get("runtime_verified") == Some(&Value::Bool(true)) {
        if let Some(fam) = row
            .get("runtime")
            .and_then(Value::as_object)
            .and_then(|r| r.get("family"))
            .and_then(Value::as_str)
        {
            if dark.contains(&fam.to_lowercase()) {
                return true;
            }
        }
    }
    dark.iter().any(|fam| {
        seat_lower == fam
            || seat_lower
                .strip_prefix(fam.as_str())
                .is_some_and(|rest| rest.starts_with('-'))
            || seat_lower
                .strip_suffix(fam.as_str())
                .is_some_and(|rest| rest.ends_with('-'))
    })
}

/// `pause.paused(rows, now)`: seats on the roster a size-cap rotation must hold rows for.
fn paused_seats(store: &ChatStore, settings: &Settings, rows: &Map<String, Value>, now: f64) -> Vec<String> {
    let mut named = rested_seats(store, settings, now);
    named.extend(frozen_seats(store, settings));
    let dark = dark_families(store, now);
    let mut out = Vec::new();
    for (seat, val) in rows {
        let Some(row) = val.as_object() else {
            continue;
        };
        let low = seat.to_lowercase();
        if named.contains(&low) || seat_in_family(&low, row, &dark) {
            out.push(seat.clone());
        }
    }
    out
}

fn sessions_of(val: &Value) -> Vec<Option<String>> {
    let mut out: Vec<Option<String>> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    if let Some(obj) = val.as_object() {
        if let Some(s) = obj.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            if seen.insert(s.to_string()) {
                out.push(Some(s.to_string()));
            }
        }
        if let Some(arr) = obj.get("sessions").and_then(Value::as_array) {
            for s in arr.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()) {
                if seen.insert(s.to_string()) {
                    out.push(Some(s.to_string()));
                }
            }
        }
    }
    if out.is_empty() {
        out.push(None);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn hold_offset(
    store: &ChatStore,
    settings: &Settings,
    room: &str,
    dev: u64,
    ino: u64,
    rows: &Map<String, Value>,
    cutoff: Option<Instant>,
    include_paused: bool,
) -> Result<Option<u64>> {
    let held_seats = if include_paused {
        paused_seats(store, settings, rows, crate::look::epoch_now())
    } else {
        Vec::new()
    };
    let mut chains: Vec<Vec<PathBuf>> = Vec::new();
    let mut chain_paths: Vec<PathBuf> = Vec::new();
    for seat in &held_seats {
        let Some(rrow) = rows.get(seat) else {
            continue;
        };
        for session in sessions_of(rrow) {
            let mut chain = vec![
                cursor::cursor_path(store, room, seat, session.as_deref(), false),
                cursor::cursor_path(store, room, seat, session.as_deref(), true),
            ];
            if session.is_some() {
                chain.push(cursor::cursor_path(store, room, seat, None, false));
            }
            chain_paths.extend(chain.iter().cloned());
            chains.push(chain);
        }
    }
    let (_guard, items) = lock_room_estate_until(store, room, &chain_paths, cutoff)?;
    let mut earliest: Option<u64> = None;
    for item in items.iter().filter(|i| i.beacon) {
        let Ok(bytes) = fleetd_infra::fs::read_regular(&item.path) else {
            return Ok(Some(0));
        };
        let Ok(Value::Object(cur)) = serde_json::from_slice::<Value>(&bytes) else {
            return Ok(Some(0));
        };
        if cur.get("off").and_then(Value::as_u64).is_none() {
            return Ok(Some(0));
        }
        if let Some(tokens) = cur.get("held").and_then(Value::as_array) {
            for token in tokens.iter().filter_map(Value::as_str) {
                if let Some((d, i, start)) = cursor::occurrence_parts(token) {
                    if (d, i) == (dev, ino) {
                        earliest = Some(earliest.map_or(start, |e| e.min(start)));
                    }
                }
            }
        }
    }
    for chain in &chains {
        let Some(path) = chain.iter().find(|p| fs::symlink_metadata(p).is_ok()) else {
            continue;
        };
        let Ok(bytes) = fleetd_infra::fs::read_regular(path) else {
            return Ok(Some(0));
        };
        let Ok(Value::Object(cur)) = serde_json::from_slice::<Value>(&bytes) else {
            return Ok(Some(0));
        };
        let (Some(cdev), Some(cino), Some(coff)) = (
            cur.get("dev").and_then(Value::as_u64),
            cur.get("ino").and_then(Value::as_u64),
            cur.get("off").and_then(Value::as_u64),
        ) else {
            return Ok(Some(0));
        };
        if (cdev, cino) != (dev, ino) {
            return Ok(Some(0));
        }
        earliest = Some(earliest.map_or(coff, |e| e.min(coff)));
    }
    Ok(earliest)
}

fn cut_point(offsets: &[u64], size: u64, cap: u64, hold: Option<u64>) -> (usize, u64) {
    let mut cut = offsets.len() / 2;
    if cap > 0 && size > cap.saturating_mul(2) && !offsets.is_empty() {
        let target = size.saturating_sub(cap);
        if let Some(pos) = offsets.iter().position(|&off| off >= target) {
            cut = cut.max(pos);
        }
    }
    if let Some(h) = hold {
        if !offsets.is_empty() {
            let cut_off = offsets.get(cut).copied().unwrap_or(size);
            let keep = cut_off.min(h);
            cut = offsets
                .iter()
                .position(|&off| off >= keep)
                .unwrap_or(offsets.len());
        }
    }
    let off = offsets.get(cut).copied().unwrap_or(size);
    (cut, off)
}

fn standing_row_from_chat(row: &crate::types::ChatRow) -> StandingRow {
    StandingRow {
        id: row.id.clone(),
        ts: Some(row.ts.clone()),
        from: row.from.clone(),
        text: row.text.clone().unwrap_or_default(),
        react: row.react.is_some(),
    }
}

const STANDING_CARRIES: usize = 4;

fn standing_resume_index(rows: &[StandingRow], carries: &[Value], head: &str) -> Option<usize> {
    if rows.is_empty() {
        return None;
    }
    for (idx, point) in carries.iter().enumerate().rev() {
        let Value::Object(map) = point else { continue };
        let is_int = |k: &str| map.get(k).is_some_and(|v| v.is_i64() || v.is_u64());
        let is_list = |k: &str| map.get(k).is_some_and(Value::is_array);
        if map.get("head").and_then(Value::as_str) == Some(head)
            && is_int("base")
            && is_list("pair")
            && is_list("members")
            && is_list("guests")
            && map.get("admitted").is_some_and(Value::is_object)
        {
            return Some(idx);
        }
    }
    None
}

fn standing_carry(dropped: &[StandingRow], head: &str, carries: &[Value], now: &std::collections::BTreeMap<String, String>) -> Vec<Value> {
    let dropped_head = dropped
        .first()
        .map(|r| standing::tkey(r.id.as_deref(), r.ts.as_deref(), &r.from, &r.text));
    let got = standing::fold(dropped, Some(carries), dropped_head.as_deref(), now);
    let point = json!({
        "pair": got.pair,
        "members": got.members,
        "guests": got.guests,
        "admitted": got.admitted,
        "head": head,
        "base": got.base + dropped.len() as i64,
    });
    let resume_idx = dropped_head
        .as_deref()
        .and_then(|h| standing_resume_index(dropped, carries, h));
    let older: Vec<Value> = carries
        .iter()
        .enumerate()
        .filter(|(i, c)| {
            c.is_object()
                && Some(*i) != resume_idx
                && c.get("head").and_then(Value::as_str) != Some(head)
        })
        .map(|(_, c)| c.clone())
        .collect();
    let keep: Vec<Value> = resume_idx
        .and_then(|i| carries.get(i))
        .filter(|c| c.get("head").and_then(Value::as_str) != Some(head))
        .cloned()
        .into_iter()
        .collect();
    let room_left = STANDING_CARRIES.saturating_sub(1 + keep.len());
    let mut out = if room_left > 0 && older.len() > room_left {
        older[older.len() - room_left..].to_vec()
    } else if room_left > 0 {
        older
    } else {
        Vec::new()
    };
    out.extend(keep);
    out.push(point);
    out
}

fn carry_standing_rows(store: &ChatStore, room: &str, rows: &[crate::types::ChatRow], cut: usize) -> bool {
    let Some(first_kept) = rows.get(cut) else {
        return false;
    };
    let head_row = standing_row_from_chat(first_kept);
    let head = standing::tkey(
        head_row.id.as_deref(),
        head_row.ts.as_deref(),
        &head_row.from,
        &head_row.text,
    );
    let path = store.chat_dir.join(format!("{}{CARRY_SUFFIX}", slug(room)));
    let carries: Vec<Value> = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Array(arr)) => arr,
            _ => return false,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return false,
    };
    let dropped: Vec<StandingRow> = rows[..cut].iter().map(standing_row_from_chat).collect();
    let next = standing_carry(&dropped, &head, &carries, &crate::roster::renamed_here(store));
    let Ok(bytes) = serde_json::to_vec(&next) else {
        return false;
    };
    atomic_write(&path, &bytes).is_ok()
}

fn dropped_meta_rows(rows: &[crate::types::ChatRow]) -> (Vec<String>, Vec<RowRef>) {
    let mut ids = Vec::new();
    let mut refs = Vec::new();
    for row in rows {
        let id = row.id.as_deref().filter(|s| !s.is_empty()).map(str::to_string);
        if let Some(ref rid) = id {
            ids.push(rid.clone());
        }
        if row.react.is_none() && (id.is_some() || !row.ts.is_empty()) {
            refs.push(RowRef {
                id,
                ts: row.ts.clone(),
                from: row.from.clone(),
            });
        }
    }
    (ids, refs)
}

type SortedReceipts = (Vec<(String, String, String)>, Vec<(String, String)>, BTreeSet<String>);

fn sorted_out_rows(
    rows: &[crate::types::ChatRow],
    spans: &[(u64, u64, bool)],
    old: (u64, u64),
    cut_offset: u64,
    new: (u64, u64),
) -> SortedReceipts {
    let mut retained = Vec::new();
    let mut dropped = Vec::new();
    let mut kept = BTreeSet::new();
    for (row, &(start, _, _)) in rows.iter().zip(spans.iter()) {
        if start >= cut_offset {
            if let Ok(Value::Object(obj)) = serde_json::to_value(row) {
                kept.insert(crate::delivery::row_key(&obj));
            }
        }
        if let Some(id) = row.id.as_deref().filter(|s| !s.is_empty()) {
            let old_occ = cursor::occurrence(old.0, old.1, start);
            if start < cut_offset {
                dropped.push((id.to_string(), old_occ));
            } else {
                retained.push((
                    id.to_string(),
                    old_occ,
                    cursor::occurrence(new.0, new.1, start.saturating_sub(cut_offset)),
                ));
            }
        }
    }
    (retained, dropped, kept)
}

struct TempGuard(PathBuf);
impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Perform a size-cap cut while caller holds `flush_state_lock` and `room_lock` (strict global
/// lock order: `flush_state_lock` < `room_lock` < `cursor::lock_room`).
/// Never drops rows past the journal-proven flush mark (`mark.n`, verified against `mark.tail`),
/// never drops corrupt/torn bytes inside the flushed prefix, keeps bytes past the cut verbatim,
/// and rebases `.chat-flush.json` + `FLUSH_CLEAN` under the held flush lock.
#[allow(clippy::too_many_arguments)]
fn cut_held(
    store: &ChatStore,
    room: &str,
    path: &Path,
    expected_old: (u64, u64),
    hold: Option<u64>,
    bound: Duration,
    marks: &mut BTreeMap<String, crate::types::FlushMark>,
    mark: &crate::types::FlushMark,
) -> bool {
    let Ok(now_st) = fs::symlink_metadata(path) else {
        return false;
    };
    if !now_st.file_type().is_file() || (now_st.dev(), now_st.ino()) != expected_old {
        return false;
    }
    let old = (now_st.dev(), now_st.ino());
    let Ok(data) = fleetd_infra::fs::read_regular(path) else {
        return false;
    };
    let parsed = crate::rotate_flush::parse_room_spans(&data);
    let rows = &parsed.rows;
    let row_spans = &parsed.row_spans;
    if mark.n == 0 || mark.n > rows.len() {
        return false;
    }
    let mark_end = row_spans[mark.n - 1].1;
    // Refuse to drop corrupt/torn bytes inside the flushed prefix from the size-cap backstop;
    // `window_retention` owns quarantining torn lines whole beside the room.
    if parsed.corrupt_spans.iter().any(|&(start, _)| start < mark_end) {
        return false;
    }
    let Ok(tail_fp) = crate::rotate_flush::row_fingerprint(&rows[mark.n - 1]) else {
        return false;
    };
    if mark.tail.as_deref() != Some(tail_fp.as_str()) {
        return false;
    }

    let row_starts: Vec<u64> = row_spans.iter().map(|&(s, _, _)| s).collect();
    let (want_cut, _) = cut_point(&row_starts, data.len() as u64, store.room_size_cap_bytes, hold);
    // Never cut past the journal-proven prefix `mark.n`, and always keep at least one row.
    let cut = want_cut.min(mark.n);
    if cut == 0 || cut >= rows.len() {
        return false;
    }
    let cut_offset = row_spans[cut - 1].1;
    if cut_offset == 0 {
        return false;
    }
    if standing::is_standing_room(&slug(room)) && !carry_standing_rows(store, room, rows, cut) {
        return false;
    }
    let tmp_dir = path.parent().unwrap_or(&store.chat_dir);
    let tmp = tmp_dir.join(format!(".rotation.{}.next", slug(room)));
    let _ = fs::remove_file(&tmp);
    let _cleanup = TempGuard(tmp.clone());
    let new = {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true).mode(0o600);
        let Ok(mut fh) = fleetd_infra::fs::open_no_follow(&tmp, &mut opts, false) else {
            return false;
        };
        if fh.write_all(&data[cut_offset as usize..]).is_err() {
            return false;
        }
        if fh.sync_all().is_err() {
            return false;
        }
        let Ok(st) = fh.metadata() else {
            return false;
        };
        (st.dev(), st.ino())
    };
    let (cut_ids, cut_refs) = dropped_meta_rows(&rows[..cut]);
    let _ = remember_rowhome(store, room, &cut_ids);
    let _ = remember_rowhome_refs(store, room, &cut_refs);
    let receipts = Receipts {
        root: store.chat_dir.join(RECEIPTS_DIR),
        room,
    };
    let marked = receipts.present();
    let acted = fs::symlink_metadata(store.ack_path(room)).is_ok();
    let (retained, dropped, kept) = if marked || acted {
        sorted_out_rows(rows, row_spans, old, cut_offset, new)
    } else {
        (Vec::new(), Vec::new(), BTreeSet::new())
    };
    if marked && !receipts.stage(&retained) {
        return false;
    }
    let dir = path.parent().map(Path::to_path_buf);
    let install = || -> std::io::Result<()> {
        fs::rename(&tmp, path)?;
        if let Some(d) = dir.as_deref() {
            let _ = fleetd_infra::fs::sync_dir(d);
        }
        let _ = record_reborn(store, room, old, new, cut_offset);
        Ok(())
    };
    let committed = match remap_cursors_bounded(
        store,
        room,
        (old, new),
        cut_offset,
        &row_starts[cut..],
        Instant::now() + bound,
        &install,
    ) {
        Ok((c, _)) => c,
        Err(_) => {
            if marked {
                receipts.rollback(&retained);
            }
            return false;
        }
    };
    let live = fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.file_type().is_file())
        .map(|m| (m.dev(), m.ino()));
    if !committed && live != Some(new) {
        if marked {
            receipts.rollback(&retained);
        }
        return false;
    }
    if marked {
        receipts.finish(&retained);
        for (id, occ) in &dropped {
            receipts.prune(id, occ);
        }
    }
    if acted {
        let gone = dropped.iter().map(|(id, _)| id).filter(|id| !kept.contains(*id)).cloned().collect();
        // A trim that fails keeps every record; the cut stands.
        let _ = crate::pending::trim_acks(store, room, &gone);
    }
    let has_corrupt_tail = parsed.corrupt_spans.iter().any(|&(start, _)| start >= cut_offset);
    let new_mark_n = mark.n.saturating_sub(cut);
    let (mark_tail_span, mark_end_offset) = if new_mark_n > 0 {
        let (tail_start, tail_end, tail_terminated) = row_spans[mark.n - 1];
        let new_start = tail_start - cut_offset;
        let new_end = tail_end - cut_offset;
        (tail_terminated.then_some((new_start, new_end - new_start)), new_end)
    } else {
        (None, 0)
    };
    let _ = crate::rotate_flush::rebase_flush_mark_after_cut(
        store,
        marks,
        crate::rotate_flush::CutMarkRebase {
            resolved: room,
            path,
            new,
            kept: &rows[cut..],
            new_mark_n,
            has_corrupt_tail,
            mark_tail_span,
            mark_end_offset,
        },
    );
    committed
}

fn cut_room(
    store: &ChatStore,
    settings: &Settings,
    room: &str,
    path: &Path,
    cap: u64,
    retry_bytes: u64,
    bound: Duration,
) -> bool {
    let Ok(st) = fs::symlink_metadata(path) else {
        return false;
    };
    if !st.file_type().is_file() || st.len() <= cap {
        return false;
    }
    // Isolated scratch bus over the live journal must never touch live flush marks.
    if crate::rotate_flush::write_refusal(store).is_some() {
        return false;
    }
    let (rows, failed) = crate::roster::roster_checked_shared(store);
    if failed {
        return false;
    }
    let include_paused = st.len() <= cap.saturating_mul(HOLD_BACKSTOP_MULT);
    let hold = match hold_offset(
        store,
        settings,
        room,
        st.dev(),
        st.ino(),
        &rows,
        Some(Instant::now() + bound),
        include_paused,
    ) {
        Ok(h) => h,
        Err(_) => return false,
    };
    if hold.is_some_and(|h| h < retry_bytes) {
        return false;
    }
    // Strict global lock order: `flush_state_lock` < `room_lock` < `cursor::lock_room`.
    // `hold_offset` already dropped its cursor locks before we acquire `flush_state_lock`.
    let Ok(_flush_lock) =
        crate::rotate_flush::flush_state_lock_until(store, Instant::now() + bound)
    else {
        return false;
    };
    let Ok(mut marks) = crate::rotate_flush::load_flush_marks(store) else {
        return false;
    };
    let Some(mark) = marks.get(room).cloned().filter(|m| m.n > 0) else {
        return false;
    };
    let Ok(_room_lock) = store.room_lock_until(room, Instant::now() + bound) else {
        return false;
    };
    cut_held(
        store,
        room,
        path,
        (st.dev(), st.ino()),
        hold,
        bound,
        &mut marks,
        &mark,
    )
}

pub fn after_post(store: &ChatStore, room: &str) -> bool {
    let settings = store.settings();
    let cap = store.room_size_cap_bytes;
    if cap == 0 {
        return false;
    }
    let again = store.rotation_retry_bytes;
    let Ok(resolved) = store.resolve_dm_target(room) else {
        return false;
    };
    let path = store.room_path(&resolved);
    let size = match fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_file() => m.len(),
        _ => return false,
    };
    let key = (store.chat_dir.clone(), slug(&resolved));
    {
        let mut st = rotate_state().lock().unwrap_or_else(|e| e.into_inner());
        if size <= cap
            || st
                .tried
                .get_mut(&key)
                .is_some_and(|prev| size < prev.saturating_add(again))
        {
            return false;
        }
    }
    /// Non-blocking rotation lock wait bound in seconds.
    const ROTATION_LOCK_WAIT_S: f64 = 0.5;
    let bound = fleetd_infra::time::safe_duration_secs(ROTATION_LOCK_WAIT_S);
    let poll = crate::settings::LOCK_POLL;
    let raw_guard = store.fleet_global().join(".state").join(STATE_GUARD_REL);
    let done = match fleetd_infra::fs::shared_target(&raw_guard) {
        Ok(guard_path) => {
            if let Some(parent) = guard_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            match LockGuard::exclusive_until(&guard_path, Instant::now() + bound, poll) {
                Ok(_guard) => cut_room(store, &settings, &resolved, &path, cap, again, bound),
                Err(_) => false,
            }
        }
        Err(_) => false,
    };
    let left = fs::symlink_metadata(&path)
        .ok()
        .filter(|m| m.file_type().is_file())
        .map_or(0, |m| m.len());
    {
        let mut st = rotate_state().lock().unwrap_or_else(|e| e.into_inner());
        if left > cap {
            st.tried.insert(key, left, TRIED_MAX);
        } else {
            st.tried.remove(&key);
        }
    }
    done
}

fn drain_queue() {
    loop {
        let next = {
            let mut st = rotate_state().lock().unwrap_or_else(|e| e.into_inner());
            match st.queue.pop_front() {
                Some((key, store, room)) => {
                    st.queued.remove(&key);
                    Some((store, room))
                }
                None => {
                    st.worker_running = false;
                    rotate_settled().notify_all();
                    None
                }
            }
        };
        let Some((store, room)) = next else {
            return;
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = fleetd_infra::dutyio::fold("chat-rotate", || after_post(&store, &room));
        }));
    }
}

pub fn queue(store: &ChatStore, room: &str) {
    let cap = store.room_size_cap_bytes;
    if cap == 0 {
        return;
    }
    let Ok(resolved) = store.resolve_dm_target(room) else {
        return;
    };
    let path = store.room_path(&resolved);
    let size = match fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_file() => m.len(),
        _ => return,
    };
    if size <= cap {
        return;
    }
    let again = store.rotation_retry_bytes;
    let key = (store.chat_dir.clone(), slug(&resolved));
    let spawn = {
        let mut st = rotate_state().lock().unwrap_or_else(|e| e.into_inner());
        if st
            .tried
            .get_mut(&key)
            .is_some_and(|prev| size < prev.saturating_add(again))
        {
            return;
        }
        if st.queued.contains(&key) || st.queue.len() >= QUEUE_MAX {
            return;
        }
        st.queued.insert(key.clone());
        st.queue.push_back((key.clone(), store.clone(), resolved));
        if st.worker_running {
            false
        } else {
            st.worker_running = true;
            true
        }
    };
    if spawn
        && std::thread::Builder::new()
            .name("chat-rotate".into())
            .spawn(drain_queue)
            .is_err()
    {
        let mut st = rotate_state().lock().unwrap_or_else(|e| e.into_inner());
        st.worker_running = false;
        st.queued.remove(&key);
        st.queue.retain(|(k, _, _)| k != &key);
        rotate_settled().notify_all();
    }
}

pub fn settle() {
    let mut st = rotate_state().lock().unwrap_or_else(|e| e.into_inner());
    while st.worker_running || !st.queue.is_empty() {
        st = rotate_settled()
            .wait(st)
            .unwrap_or_else(|e| e.into_inner());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn a_remap_moves_the_offset_back_by_the_cut_and_keeps_an_unrelated_field() {
        let old = (7, 11);
        let new = (7, 12);
        let mut mapping = BTreeMap::new();
        mapping.insert(100u64, cursor::occurrence(new.0, new.1, 40));
        let got = remapped(
            &row(
                json!({"dev": 7, "ino": 11, "off": 140, "base": 120, "rid": "abcd", "ct": 99, "zz_extra": "kept",
                        "at": [7, 11, 140], "held": ["7:11:100", "7:11:50"]}),
            ),
            old,
            100,
            new,
            &mapping,
        );
        assert_eq!(got.get("off").and_then(Value::as_u64), Some(40));
        assert_eq!(got.get("base").and_then(Value::as_u64), Some(20));
        assert_eq!(got.get("dev").and_then(Value::as_u64), Some(7));
        assert_eq!(got.get("ino").and_then(Value::as_u64), Some(12));
        assert!(
            got.get("ct").is_none(),
            "the old generation's ctime is dropped"
        );
        assert_eq!(got.get("zz_extra").and_then(Value::as_str), Some("kept"));
        assert_eq!(got.get("at").unwrap(), &json!([7, 12, 40]));
        assert_eq!(
            got.get("held").unwrap(),
            &json!(["7:12:40"]),
            "only the retained start's token moves; the cut one goes"
        );
    }

    #[test]
    fn an_anchor_naming_another_offset_of_the_old_file_is_left_alone() {
        let got = remapped(
            &row(json!({"dev": 7, "ino": 11, "off": 140, "base": 0, "at": [7, 11, 999]})),
            (7, 11),
            100,
            (7, 12),
            &BTreeMap::new(),
        );
        assert_eq!(
            got.get("at").unwrap(),
            &json!([7, 11, 999]),
            "an `at` that named another offset proves nothing here"
        );
    }
}
