
use crate::render::Row;
use crate::store::ChatStore;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

/// One read of one room.
#[derive(Debug, Default, Clone)]
pub struct Checked {
    pub rows: Vec<Row>,
    /// The byte offset each row's line starts at.
    pub starts: Vec<u64>,
    /// The byte offset each row's line ends at, newline included.
    pub ends: Vec<u64>,
    pub fault: Option<String>,
    /// The file's identity and size when it was read: (dev, ino, size). None for a room with no file.
    pub identity: Option<(u64, u64, u64)>,
}

impl Checked {
    pub fn total(&self) -> usize {
        self.rows.len()
    }

    /// The indexes of the rows carrying `id` (read.py Whole.matching).
    pub fn matching(&self, id: &str) -> Vec<usize> {
        if id.is_empty() {
            return Vec::new();
        }
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.get("id").and_then(Value::as_str) == Some(id))
            .map(|(i, _)| i)
            .collect()
    }

    /// The indexes of the rows whose id starts with `prefix`, the continuation a read prints
    /// (`ID_SHOWN` characters). Empty for a prefix under 4 characters, the same floor
    /// `locate::resolve` and the span index keep.
    pub fn matching_prefix(&self, prefix: &str) -> Vec<usize> {
        if prefix.chars().count() < 4 {
            return Vec::new();
        }
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.get("id").and_then(Value::as_str).is_some_and(|id| id.starts_with(prefix)))
            .map(|(i, _)| i)
            .collect()
    }

    /// Borrowed rows, for the renderers.
    pub fn refs(&self) -> Vec<&Row> {
        self.rows.iter().collect()
    }
}

/// Where a parse puts the rows it meets: every row with its span (a read, [Checked]), or only how many and the newest (a
/// room list's [Summary]). The fault is named from the rows kept against the lines met, the same rule for both.
trait Onto {
    fn row(&mut self, row: Row, start: u64, end: u64);
    fn count(&self) -> usize;
    fn set_fault(&mut self, fault: Option<String>);
}

impl Onto for Checked {
    fn row(&mut self, row: Row, start: u64, end: u64) {
        self.rows.push(row);
        self.starts.push(start);
        self.ends.push(end);
    }
    fn count(&self) -> usize {
        self.rows.len()
    }
    fn set_fault(&mut self, fault: Option<String>) {
        self.fault = fault;
    }
}

/// What a parse has met so far: the non-empty lines and whether any byte was not UTF-8 (the two facts a fault is named
/// from, as jsonl.py parse names it over the whole file).
#[derive(Debug, Default, Clone, Copy)]
struct Seen {
    raw: usize,
    undecodable: bool,
}

/// Parse `data`, the room's bytes from offset `base`, onto `out`: every line, the last one too when `data` does not end
/// in a newline (its end then has no newline to count). A newline is never inside a UTF-8 sequence, so a file read in
/// newline-cut pieces is undecodable exactly when one piece is.
fn parse_onto(out: &mut impl Onto, seen: &mut Seen, data: &[u8], base: u64) {
    seen.undecodable |= std::str::from_utf8(data).is_err();
    let mut pos = base;
    let pieces: Vec<&[u8]> = data.split(|&b| b == b'\n').collect();
    let last = pieces.len().saturating_sub(1);
    for (n, chunk) in pieces.iter().enumerate() {
        let end = pos + chunk.len() as u64 + u64::from(n < last);
        if !chunk.is_empty() {
            seen.raw += 1;
            let text = String::from_utf8_lossy(chunk);
            if let Ok(Value::Object(row)) = serde_json::from_str::<Value>(&text) {
                out.row(row, pos, end);
            }
        }
        pos = end;
    }
    out.set_fault(if seen.undecodable {
        Some("undecodable".into())
    } else if out.count() != seen.raw {
        Some("torn-rows".into())
    } else {
        None
    });
}

/// Parse a room log's bytes (jsonl.py parse).
pub fn parse(data: &[u8]) -> Checked {
    let mut out = Checked::default();
    parse_onto(&mut out, &mut Seen::default(), data, 0);
    out
}

/// One room's rows as parsed so far: the file they came from, the offset past the last whole line read, what the parse
/// met, the heap bytes of its parsed rows (added as each line is parsed), and the bytes that prove the file below that
/// offset is still the one parsed (`probe`).
struct Held {
    dev: u64,
    ino: u64,
    len: u64,
    seen: Seen,
    probe: Vec<u8>,
    rows: Arc<Checked>,
    row_heap: u64,
}

/// Unsampled heap charge of one held room, without re-walking its rows.
fn held_heap_bytes(h: &Held) -> u64 {
    use fleetd_infra::heap::HeapSize;
    let spans = (h.rows.starts.capacity() + h.rows.ends.capacity()) * std::mem::size_of::<u64>();
    h.row_heap + (h.rows.rows.capacity() * std::mem::size_of::<Row>() + spans + h.probe.capacity() + h.rows.fault.heap_bytes()) as u64
}

/// One room's held parse slot, shared by its readers.
type HeldSlot = Arc<Mutex<Option<Held>>>;

/// The rooms held: each room's slot (locked while one reader brings it up to date), its heap bytes and the tick it was
/// last read at, so the least recent goes first past `chat.rows_hold_bytes`; `total` is the sum of their heap bytes.
#[derive(Default)]
struct Hold {
    rooms: HashMap<PathBuf, (HeldSlot, u64, u64)>,
    total: u64,
    tick: u64,
}

impl Hold {
    /// Drop `path`'s room (only while it is still `slot`, when one is named) and its bytes from the total.
    fn drop_room(&mut self, path: &std::path::Path, slot: Option<&HeldSlot>) {
        if slot.is_none_or(|s| self.rooms.get(path).is_some_and(|e| Arc::ptr_eq(&e.0, s))) {
            if let Some(gone) = self.rooms.remove(path) {
                self.total = self.total.saturating_sub(gone.1);
            }
        }
    }
}

fn hold() -> &'static Mutex<Hold> {
    static HOLD: OnceLock<Mutex<Hold>> = OnceLock::new();
    HOLD.get_or_init(Default::default)
}

const PROBE_BYTES: u64 = 64;

fn probe(file: &std::fs::File, len: u64) -> Option<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mut head = vec![0u8; PROBE_BYTES.min(len) as usize];
    file.read_exact_at(&mut head, 0).ok()?;
    let mut tail = vec![0u8; PROBE_BYTES.min(len) as usize];
    let at = len - tail.len() as u64;
    file.read_exact_at(&mut tail, at).ok()?;
    head.push(0);
    head.extend(tail);
    Some(head)
}

/// Parse `file`'s whole lines in `[at, size)` onto `out` one line at a time (`fleetd_infra::lines`), never the span in one buffer; the bytes past the last newline, a line still being written, are left in `tail` for the caller.
fn stream_onto(file: &std::fs::File, at: u64, size: u64, out: &mut impl Onto, seen: &mut Seen, tail: &mut Vec<u8>) -> Option<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut reader = file;
    reader.seek(SeekFrom::Start(at)).ok()?;
    let want = size.checked_sub(at)?;
    let mut lines = fleetd_infra::lines::Lines::new(reader.take(want), at);
    let mut whole = 0u64;
    while let Some(line) = lines.next_line().ok()? {
        let long = if line.over_long { Some(fleetd_infra::lines::read_span(file, line.at, line.len).ok()?) } else { None };
        let raw = long.as_deref().unwrap_or(line.raw());
        if !line.terminated {
            tail.extend_from_slice(raw);
            continue;
        }
        parse_onto(out, seen, raw, line.at);
        whole += line.len;
    }
    (lines.offset() == size).then_some(whole)
}

/// read.py read_checked over one room name, as the room's file holds it.
pub fn read_checked(store: &ChatStore, room: &str) -> Arc<Checked> {
    read_checked_path(store, &store.room_path(room))
}

/// Strictly read a room without inserting into or evicting `chat.rows.hold`: reuses an already-held exact snapshot if present (0 reads), else streams line-at-a-time unheld.
pub(crate) fn held(store: &ChatStore, room: &str) -> Option<Arc<Checked>> {
    // Take the slot and drop the cache lock BEFORE locking it: `read_checked_in` holds the slot and then locks the
    // cache (below), so a reader that did both under one guard is an ABBA against it and can hang fleetd.
    let path = store.room_path(room);
    let slot = {
        let cache = hold().lock().unwrap_or_else(|e| e.into_inner());
        cache.rooms.get(&path).map(|(slot, _, _)| Arc::clone(slot))
    };
    let slot = slot?;
    let held = slot.lock().unwrap_or_else(|e| e.into_inner());
    held.as_ref().map(|h| Arc::clone(&h.rows))
}

pub(crate) fn read_checked_unheld(store: &ChatStore, room: &str) -> Arc<Checked> {
    use std::os::unix::fs::MetadataExt;
    let unreadable = || Arc::new(Checked { fault: Some("unreadable".into()), ..Default::default() });
    let path = store.room_path(room);
    let (file, meta) = match open_room_read(&path) {
        Ok(Some(pair)) => pair,
        Ok(None) => return Arc::default(),
        Err(_) => return unreadable(),
    };
    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
    let slot = hold().lock().unwrap_or_else(|e| e.into_inner()).rooms.get(&path).map(|e| Arc::clone(&e.0));
    if let Some(slot) = slot {
        let held = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = held.as_ref() {
            if (h.dev, h.ino) == (dev, ino)
                && h.len == size
                && probe(&file, h.len).as_ref() == Some(&h.probe)
            {
                return Arc::clone(&h.rows);
            }
        }
    }
    let mut got = Checked::default();
    let (mut seen, mut tail) = (Seen::default(), Vec::new());
    if stream_onto(&file, 0, size, &mut got, &mut seen, &mut tail).is_none() {
        return unreadable();
    }
    parse_onto(&mut got, &mut seen, &tail, size - tail.len() as u64);
    got.identity = Some((dev, ino, size));
    Arc::new(got)
}

/// Open a room log without following symlinks and require a regular file; `Ok(None)` only on `NotFound`.
fn open_room_read(path: &std::path::Path) -> std::io::Result<Option<(std::fs::File, std::fs::Metadata)>> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let file = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        ));
    }
    Ok(Some((file, meta)))
}

/// Strictly read one pinned room file without following symlinks or re-resolving `.dm-redirect`,
/// keeping the O(what was appended) held parse cache and streaming line-at-a-time memory bound.
pub(crate) fn read_checked_path(store: &ChatStore, path: &std::path::Path) -> Arc<Checked> {
    read_checked_in(hold(), store, path)
}

fn read_checked_in(cache: &Mutex<Hold>, store: &ChatStore, path: &std::path::Path) -> Arc<Checked> {
    use std::os::unix::fs::MetadataExt;
    let unreadable = || Arc::new(Checked { fault: Some("unreadable".into()), ..Default::default() });
    let path = path.to_path_buf();
    let (file, meta) = match open_room_read(&path) {
        Ok(Some(pair)) => pair,
        Ok(None) => return Arc::default(),
        Err(_) => return unreadable(),
    };
    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
    let budget = store.settings().usize("chat.rows_hold_bytes") as u64;
    if budget == 0 || size > budget {
        cache.lock().unwrap_or_else(|e| e.into_inner()).drop_room(&path, None);
        let mut got = Checked::default();
        let (mut seen, mut tail) = (Seen::default(), Vec::new());
        if stream_onto(&file, 0, size, &mut got, &mut seen, &mut tail).is_none() {
            return unreadable();
        }
        parse_onto(&mut got, &mut seen, &tail, size - tail.len() as u64);
        got.identity = Some((dev, ino, size));
        return Arc::new(got);
    }
    let slot = {
        let mut all = cache.lock().unwrap_or_else(|e| e.into_inner());
        all.tick += 1;
        let tick = all.tick;
        let entry = all.rooms.entry(path.clone()).or_insert_with(|| (Arc::default(), 0, tick));
        entry.2 = tick;
        Arc::clone(&entry.0)
    };
    let mut held = slot.lock().unwrap_or_else(|e| e.into_inner());
    let kept = held.take().filter(|h| (h.dev, h.ino) == (dev, ino) && h.len <= size && probe(&file, h.len).as_ref() == Some(&h.probe));
    let mut h = kept.unwrap_or_else(|| Held { dev, ino, len: 0, seen: Seen::default(), probe: Vec::new(), rows: Arc::default(), row_heap: 0 });
    // The appended lines parse onto a delta first, so held rows another reader shares are copied only when a whole line
    // was appended, as before; the closing empty parse sets the fault over every row held.
    let (mut delta, mut seen, mut tail) = (Checked::default(), h.seen, Vec::new());
    let Some(whole) = stream_onto(&file, h.len, size, &mut delta, &mut seen, &mut tail) else {
        // `held` is already empty: remove its old charge, without touching a replacement slot.
        cache.lock().unwrap_or_else(|e| e.into_inner()).drop_room(&path, Some(&slot));
        return unreadable();
    };
    if whole > 0 || h.rows.identity.is_none() {
        // Charge only the appended rows, but walk every nested JSON value in them: the eviction bound and the census
        // read the same unsampled bytes, so neither silently undercounts a room whose rows nest past SAMPLE.
        h.row_heap = h.row_heap.saturating_add(delta.rows.iter().map(fleetd_infra::heap::json_object_bytes_unsampled).sum::<u64>());
        let rows = Arc::make_mut(&mut h.rows);
        if rows.rows.is_empty() {
            delta.rows.shrink_to_fit();
            delta.starts.shrink_to_fit();
            delta.ends.shrink_to_fit();
            rows.rows = delta.rows;
            rows.starts = delta.starts;
            rows.ends = delta.ends;
        } else {
            rows.rows.append(&mut delta.rows);
            rows.starts.append(&mut delta.starts);
            rows.ends.append(&mut delta.ends);
        }
        h.seen = seen;
        h.len += whole;
        parse_onto(rows, &mut h.seen, &[], h.len);
        rows.identity = Some((dev, ino, h.len));
        h.probe = probe(&file, h.len).unwrap_or_default();
    }
    let out = if tail.is_empty() {
        Arc::clone(&h.rows)
    } else {
        let mut got = Checked::clone(&h.rows);
        parse_onto(&mut got, &mut h.seen.clone(), &tail, h.len);
        got.identity = Some((dev, ino, size));
        Arc::new(got)
    };
    // A room whose parsed heap alone is past the bound is not held, and evicts no other room.
    let kept_bytes = held_heap_bytes(&h);
    let fits_cap = kept_bytes <= budget;
    *held = fits_cap.then_some(h);
    // Publish the room and its charge under the same slot lock. Lookup and census drop the cache lock before taking a
    // slot lock, so there is no inverse order; eviction does not take slot locks.
    let mut all = cache.lock().unwrap_or_else(|e| e.into_inner());
    if !fits_cap {
        all.drop_room(&path, Some(&slot));
    } else if let Some(old) = all.rooms.get_mut(&path).filter(|e| Arc::ptr_eq(&e.0, &slot)).map(|e| std::mem::replace(&mut e.1, kept_bytes)) {
        all.total = all.total.saturating_sub(old).saturating_add(kept_bytes);
    }
    drop(held);
    while all.total > budget {
        let Some(oldest) = all.rooms.iter().filter(|(p, _)| **p != path).min_by_key(|(_, e)| e.2).map(|(p, _)| p.clone()) else {
            break;
        };
        all.drop_room(&oldest, None);
    }
    out
}

/// A room's row count, fault and newest row, without its rows: what a room list draws (the console's Chat list and
/// Home tile, `fleet chat rooms`). The same parse as [read_checked], so the count and the fault are its own.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Summary {
    pub total: usize,
    pub last: Option<Row>,
    pub fault: Option<String>,
    /// The file's identity and the size summed: (dev, ino, size). None for a room with no file.
    pub identity: Option<(u64, u64, u64)>,
}

impl Onto for Summary {
    fn row(&mut self, row: Row, _start: u64, _end: u64) {
        self.total += 1;
        self.last = Some(row);
    }
    fn count(&self) -> usize {
        self.total
    }
    fn set_fault(&mut self, fault: Option<String>) {
        self.fault = fault;
    }
}

/// One room's summary as summed so far, and the bytes that prove the file below `len` is still the one summed.
struct HeldSum {
    dev: u64,
    ino: u64,
    len: u64,
    stamp: Option<crate::statkey::Stamp>,
    seen: Seen,
    probe: Vec<u8>,
    sum: Summary,
}

/// One room's summary slot, shared by its readers.
type SumSlot = Arc<Mutex<Option<HeldSum>>>;

/// Each room's summary slot and the tick it was last read at.
#[derive(Default)]
struct SumHold {
    rooms: HashMap<PathBuf, (SumSlot, u64)>,
    tick: u64,
}

fn sum_hold() -> &'static Mutex<SumHold> {
    static HOLD: OnceLock<Mutex<SumHold>> = OnceLock::new();
    HOLD.get_or_init(Default::default)
}

/// [Summary] of one room, O(WHAT WAS APPENDED).
pub fn summary(store: &ChatStore, room: &str) -> Summary {
    use std::os::unix::fs::MetadataExt;
    let unreadable = || Summary { fault: Some("unreadable".into()), ..Default::default() };
    let path = store.room_path(room);
    if let Some(settled_stamp) = crate::statkey::settled(&path) {
        let slot = {
            let mut all = sum_hold().lock().unwrap_or_else(|e| e.into_inner());
            all.tick += 1;
            let tick = all.tick;
            all.rooms.get_mut(&path).map(|e| {
                e.1 = tick;
                Arc::clone(&e.0)
            })
        };
        if let Some(slot) = slot {
            let held = slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(h) = held.as_ref().filter(|h| h.stamp == Some(settled_stamp)) {
                return h.sum.clone();
            }
        }
    }
    let (file, meta) = match open_room_read(&path) {
        Ok(Some(pair)) => pair,
        Ok(None) => return Summary::default(),
        Err(_) => return unreadable(),
    };
    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
    let slot = {
        let mut all = sum_hold().lock().unwrap_or_else(|e| e.into_inner());
        all.tick += 1;
        let tick = all.tick;
        let slot = Arc::clone(&all.rooms.entry(path.clone()).or_insert_with(|| (Arc::default(), tick)).0);
        if let Some(e) = all.rooms.get_mut(&path) {
            e.1 = tick;
        }
        let held = crate::settings::ROOM_SUMMARIES_HELD;
        while all.rooms.len() > held {
            let Some(oldest) = all.rooms.iter().filter(|(p, _)| **p != path).min_by_key(|(_, e)| e.1).map(|(p, _)| p.clone()) else { break };
            all.rooms.remove(&oldest);
        }
        slot
    };
    let mut held = slot.lock().unwrap_or_else(|e| e.into_inner());
    let fits = held.as_ref().is_some_and(|h| (h.dev, h.ino) == (dev, ino) && h.len <= size && probe(&file, h.len).as_ref() == Some(&h.probe));
    let mut h = held.take().filter(|_| fits).unwrap_or(HeldSum { dev, ino, len: 0, stamp: None, seen: Seen::default(), probe: Vec::new(), sum: Summary::default() });
    let (mut next, mut seen, mut tail) = (h.sum.clone(), h.seen, Vec::new());
    let Some(whole) = stream_onto(&file, h.len, size, &mut next, &mut seen, &mut tail) else { return unreadable() };
    if whole > 0 || h.sum.identity.is_none() {
        h.len += whole;
        parse_onto(&mut next, &mut seen, &[], h.len);
        next.identity = Some((dev, ino, h.len));
        (h.sum, h.seen, h.probe) = (next, seen, probe(&file, h.len).unwrap_or_default());
    }
    let mut out = h.sum.clone();
    if !tail.is_empty() {
        parse_onto(&mut out, &mut h.seen.clone(), &tail, h.len);
        out.identity = Some((dev, ino, size));
        h.stamp = None;
    } else if h.len == size {
        let start_stamp = crate::statkey::checked_stamp_of(&meta);
        let end_stamp = file.metadata().ok().and_then(|m| crate::statkey::checked_stamp_of(&m));
        h.stamp = start_stamp.filter(|s| end_stamp == Some(*s));
    } else {
        h.stamp = None;
    }
    *held = Some(h);
    out
}

/// The rooms held parsed: each room's parsed rows, bounded to `chat.rows_hold_bytes` of heap bytes (least recently read
/// dropped first), and the room summaries. An incomplete reading reports why instead of returning partial totals.
pub(crate) fn census(store: &ChatStore) -> Vec<fleetd_infra::heap::Reading> {
    vec![census_in(hold(), store), summary_census_in(sum_hold())]
}

fn census_in(cache: &Mutex<Hold>, store: &ChatStore) -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::{peek, Reading};
    let budget = store.settings().usize("chat.rows_hold_bytes") as u64;
    let reading = Reading::new("chat.rows.hold", "rows.rs:HOLD", "chat.rows_hold_bytes").bound_bytes(budget);
    let slots: Vec<HeldSlot> = match peek(cache) {
        Ok(hold) => hold.rooms.values().map(|e| Arc::clone(&e.0)).collect(),
        Err(why) => return reading.skipped(why),
    };
    let (mut rows, mut bytes) = (0usize, 0u64);
    for slot in slots {
        let held = match peek(&slot) {
            Ok(held) => held,
            Err(why) => return reading.skipped(why),
        };
        if let Some(h) = held.as_ref() {
            rows += h.rows.rows.len();
            bytes += held_heap_bytes(h);
        }
    }
    reading.entries(rows).bytes(bytes)
}

/// The room summaries held: one newest row and a probe per room, at most `ROOM_SUMMARIES_HELD` rooms.
fn summary_census_in(cache: &Mutex<SumHold>) -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::{bytes_of, peek, take_sampled, Reading};
    let reading = Reading::new("chat.rows.summaries", "rows.rs:SUM_HOLD", "ROOM_SUMMARIES_HELD (rooms)")
        .bound(crate::settings::ROOM_SUMMARIES_HELD);
    let slots: Vec<SumSlot> = match peek(cache) {
        Ok(hold) => hold.rooms.values().map(|e| Arc::clone(&e.0)).collect(),
        Err(why) => return reading.skipped(why),
    };
    let mut bytes = 0;
    for slot in &slots {
        let held = match peek(slot) {
            Ok(held) => held,
            Err(why) => {
                // Discard the sampling flag along with the partial measurement.
                take_sampled();
                return reading.skipped(why);
            }
        };
        if let Some(h) = held.as_ref() {
            bytes += bytes_of(&h.sum.last) + h.probe.capacity() as u64;
        }
    }
    reading.entries(slots.len()).bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn torn_and_undecodable_faults_are_classified() {
        let got = parse(b"{\"id\":\"a\"}\nnot json\n");
        assert_eq!((got.rows.len(), got.fault.as_deref()), (1, Some("torn-rows")));
        assert_eq!(got.ends, vec![11]);
        let got = parse(b"{\"text\":\"\xff\"}\n[1]\n");
        assert_eq!((got.rows.len(), got.fault.as_deref()), (1, Some("undecodable")));
        assert_eq!(parse(b"{}\n\n{}").rows.len(), 2);
    }

    /// Whether `room`'s parse is held in `cache` now.
    fn is_held(cache: &Mutex<Hold>, store: &ChatStore, room: &str) -> bool {
        let slot = cache.lock().unwrap().rooms.get(&store.room_path(room)).map(|e| Arc::clone(&e.0));
        slot.is_some_and(|s| s.lock().unwrap().is_some())
    }

    #[test]
    fn hold_evicts_by_heap_bytes_not_file_bytes() {
        use fleetd_infra::heap::{bytes_of, HeapSize};
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!("fleet-chat-rows-hold-cap-{}-{nanos}", std::process::id()));
        let chat = root.join("chat");
        std::fs::create_dir_all(&chat).unwrap();
        let cap: u64 = 32_768;
        std::fs::write(root.join("settings.json"), serde_json::json!({"chat.rows_hold_bytes": cap}).to_string()).unwrap();
        let store = ChatStore::new(&chat, &root);
        let cache = Mutex::new(Hold::default());
        let row_line = |id: String, i: usize| -> String {
            format!("{}\n", serde_json::json!({"id": id, "from": "bob", "ts": "2026-12-08T00:00:00Z", "text": format!("m{i}")}))
        };

        // 4 small rooms whose combined raw JSONL is well under `cap` (~5.5 KiB << 32 KiB),
        // while their parsed Row heap (BTreeMap nodes + strings) exceeds `cap` (~66 KiB > 32 KiB).
        let mut raw_total = 0u64;
        for r in 0..4 {
            let mut body = String::new();
            for i in 0..20 {
                body.push_str(&row_line(format!("r{r}-{i:02}"), i));
            }
            raw_total += body.len() as u64;
            std::fs::write(store.room_path(&format!("r{r}")), body).unwrap();
        }
        assert!(raw_total < cap / 2, "raw JSONL ({raw_total} B) must be well below cap ({cap} B)");

        for r in 0..4 {
            let got = read_checked_in(&cache, &store, &store.room_path(&format!("r{r}")));
            assert_eq!(got.rows.len(), 20);
        }
        let reading = census_in(&cache, &store);
        let held_bytes = reading.bytes.expect("bytes reported");
        assert!(reading.entries > 0, "at least the newest room must stay held");
        let rooms_held = (0..4).filter(|r| is_held(&cache, &store, &format!("r{r}"))).count();
        assert_eq!(reading.entries, 20 * rooms_held, "the census counts every row of every room held");
        assert!(held_bytes <= cap, "chat.rows.hold heap ({held_bytes} B) exceeded cap ({cap} B) despite raw JSONL {raw_total} B");
        // Verify incremental held_heap_bytes matches full bytes_of walk directly.
        let direct_bytes: u64 = cache
            .lock()
            .unwrap()
            .rooms
            .values()
            .filter_map(|(slot, _, _)| {
                slot.lock().unwrap().as_ref().map(|h| {
                    bytes_of(&h.rows.rows)
                        + ((h.rows.starts.capacity() + h.rows.ends.capacity()) * std::mem::size_of::<u64>()) as u64
                        + h.probe.capacity() as u64
                        + h.rows.fault.heap_bytes() as u64
                })
            })
            .sum();
        assert_eq!(held_bytes, direct_bytes, "incremental held_heap_bytes must match direct bytes_of walk");
        assert!(is_held(&cache, &store, "r3"), "most recently read room must remain held");
        assert!(!is_held(&cache, &store, "r0"), "oldest room must be evicted to stay within heap cap");

        // Single room whose raw JSONL is under `cap` (~4 KiB) but whose parsed heap exceeds `cap`
        // must not be held and must not evict already-held rooms.
        let mut big = String::new();
        for i in 0..55 {
            big.push_str(&row_line(format!("b-{i:02}"), i));
        }
        assert!((big.len() as u64) < cap, "single big room raw JSONL ({}) must be below cap ({cap})", big.len());
        std::fs::write(store.room_path("big"), big).unwrap();
        let got_big = read_checked_in(&cache, &store, &store.room_path("big"));
        assert_eq!(got_big.rows.len(), 55);
        assert!(!is_held(&cache, &store, "big"), "single room exceeding heap cap must not be held");
        assert!(is_held(&cache, &store, "r3"), "unheld oversized room must not evict existing held rooms");
        let after = census_in(&cache, &store);
        let after_bytes = after.bytes.expect("bytes reported");
        assert!(after_bytes <= cap, "chat.rows.hold heap ({after_bytes} B) exceeded cap ({cap} B) after oversized room");

        // Appending enough rows to push an already-held room past `cap` drops it cleanly instead of exceeding `cap`.
        let mut extra = String::new();
        for i in 20..65 {
            extra.push_str(&row_line(format!("r3-{i:02}"), i));
        }
        use std::io::Write;
        std::fs::OpenOptions::new().append(true).open(store.room_path("r3")).unwrap().write_all(extra.as_bytes()).unwrap();
        let grown = read_checked_in(&cache, &store, &store.room_path("r3"));
        assert_eq!(grown.rows.len(), 65);
        assert!(!is_held(&cache, &store, "r3"), "room grown past heap cap must be dropped");
        let grown_census = census_in(&cache, &store);
        assert!(grown_census.bytes.expect("bytes") <= cap);

        let _ = std::fs::remove_dir_all(&root);
    }

    fn scratch_store_for_heap_test(tag: &str, cap: u64) -> (PathBuf, ChatStore) {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!("fleet-chat-rows-{tag}-{}-{nanos}", std::process::id()));
        let chat = root.join("chat");
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::write(root.join("settings.json"), serde_json::json!({"chat.rows_hold_bytes": cap}).to_string()).unwrap();
        (root.clone(), ChatStore::new(&chat, &root))
    }

    #[test]
    fn appended_room_charge_includes_every_nested_value() {
        use fleetd_infra::heap::{json_object_bytes_unsampled, SAMPLE};
        use std::io::Write;
        let (root, store) = scratch_store_for_heap_test("delta", 32_768);
        let path = store.room_path("room");
        let cache = Mutex::new(Hold::default());
        let line = |end: &str| {
            let mut labels = vec!["label"; SAMPLE];
            labels.push(end);
            format!("{}\n", serde_json::json!({"metadata": {"labels": labels}}))
        };
        std::fs::write(&path, line("short")).unwrap();
        let first = read_checked_in(&cache, &store, &path);
        assert_eq!(first.rows.len(), 1);
        let before = json_object_bytes_unsampled(&first.rows[0]);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(line("a somewhat longer label").as_bytes())
            .unwrap();
        let got = read_checked_in(&cache, &store, &path);
        assert_eq!(got.rows.len(), 2);
        let after = json_object_bytes_unsampled(&got.rows[1]);
        let last_capacity = |row: &Row| match &row["metadata"]["labels"][SAMPLE] {
            Value::String(s) => s.capacity() as u64,
            _ => panic!("last label is not a string"),
        };
        assert_eq!(after - before, last_capacity(&got.rows[1]) - last_capacity(&first.rows[0]));
        let (slot, charge, total) = {
            let all = cache.lock().unwrap();
            let (slot, charge, _) = &all.rooms[&path];
            (Arc::clone(slot), *charge, all.total)
        };
        let held = slot.lock().unwrap();
        let h = held.as_ref().unwrap();
        assert_eq!(h.row_heap, before + after);
        assert_eq!(charge, held_heap_bytes(h));
        assert_eq!(total, charge);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn incomplete_room_censuses_report_why_without_totals() {
        use fleetd_infra::heap::{set_pass_deadline, Skip};
        let (root, store) = scratch_store_for_heap_test("census", 32_768);
        let path = store.room_path("room");
        let rows = Arc::new(Mutex::new(None));
        let summaries = Arc::new(Mutex::new(None));
        let room_cache = Mutex::new(Hold { rooms: HashMap::from([(path.clone(), (Arc::clone(&rows), 0, 0))]), ..Hold::default() });
        let summary_cache = Mutex::new(SumHold { rooms: HashMap::from([(path, (Arc::clone(&summaries), 0))]), ..SumHold::default() });
        let assert_skipped = |why: Skip| {
            for reading in [census_in(&room_cache, &store), summary_census_in(&summary_cache)] {
                assert_eq!(reading.skipped.as_deref(), Some(why.said()));
                assert_eq!((reading.entries, reading.bytes), (0, None));
            }
        };
        {
            let _room = rows.lock().unwrap();
            let _summary = summaries.lock().unwrap();
            assert_skipped(Skip::Busy);
        }
        assert_eq!(census_in(&room_cache, &store).bytes, Some(0));
        assert_eq!(summary_census_in(&summary_cache).bytes, Some(0));
        set_pass_deadline(Some(std::time::Instant::now()));
        assert_skipped(Skip::OverBudget);
        set_pass_deadline(None);
        std::fs::remove_dir_all(&root).unwrap();
    }

}

#[cfg(test)]
mod ledger_stream_tooth {
    use super::*;
    use crate::teeth::{peak, tooth_ledger, TOOTH_PEAK_MAX};

    fn dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("fleet-ledger-tooth-chat-rows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// One kilobyte that is no JSON row.
    fn line() -> Vec<u8> {
        format!("{}\n", "t".repeat(1023)).into_bytes()
    }

    #[test]
    fn a_64_mib_room_parses_a_line_at_a_time() {
        let d = dir();
        let store = ChatStore::new(d.join("chat"), d.join("global"));
        tooth_ledger(&store.room_path("tooth"), &line()).unwrap();
        let (got, held) = peak(|| read_checked(&store, "tooth"));
        assert_eq!((got.rows.len(), got.fault.as_deref()), (0, Some("torn-rows")));
        assert!(held < TOOTH_PEAK_MAX, "rows::read_checked held {held} bytes over a 64 MiB room");
        std::fs::remove_dir_all(&d).unwrap();
    }
}

#[cfg(test)]
mod failopen_hardening_tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let suffix = fleetd_infra::crypto::hex_encode(
                &fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0x42; 6]),
            );
            let dir = std::env::temp_dir().join(format!("fleet-failopen-rows-{tag}-{suffix}"));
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
    fn summary_fails_closed_on_symlink() {
        let scratch = Scratch::new("summary-sym");
        let store = scratch.store();
        let outside = scratch.0.join("outside.jsonl");
        fs::write(
            &outside,
            br#"{"id":"a1","ts":"2026-12-10T08:00:00Z","from":"alice","text":"secret"}
"#,
        )
        .unwrap();
        symlink(&outside, store.room_path("sym")).unwrap();
        let got = summary(&store, "sym");
        assert_eq!(
            got.fault.as_deref(),
            Some("unreadable"),
            "summary must refuse symlinked room file, got {got:?}"
        );
        assert_eq!(got.total, 0);
    }

    #[test]
    fn read_checked_path_fails_closed_on_non_regular_device() {
        let scratch = Scratch::new("nonreg");
        let store = scratch.store();
        let got = read_checked_path(&store, Path::new("/dev/null"));
        assert_eq!(
            got.fault.as_deref(),
            Some("unreadable"),
            "read_checked_path must refuse non-regular /dev/null, got {got:?}"
        );
    }

    /// danger: stuck: rows::summary opens every settled room file and runs a 128 B probe on every chat.rooms sweep
    #[cfg(target_os = "linux")]
    #[test]
    fn summary_settled_fast_path_skips_probe_reads_and_invalidates_on_append() {
        let scratch = Scratch::new("summary-fast");
        let store = scratch.store();
        let path = store.room_path("quiet");
        fs::write(
            &path,
            br#"{"id":"r1","ts":"2026-12-10T08:00:00Z","from":"alice","text":"hello world with enough bytes to fill the 128-byte probe window cleanly and deterministically"}
"#,
        )
        .unwrap();
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let first = summary(&store, "quiet");
        assert_eq!(first.total, 1);

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..100 {
            let s = summary(&store, "quiet");
            assert_eq!(s.total, 1);
        }
        let warm = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(warm < 2048, "100 warm summary() calls on settled room must skip file probes (< 2 KiB, got {warm} B)");

        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        use std::io::Write as _;
        let row2 = serde_json::json!({"id": "r2", "ts": "2026-12-10T08:05:00Z", "from": "bob", "text": "second"});
        writeln!(f, "{row2}").unwrap();
        drop(f);
        let after = summary(&store, "quiet");
        assert_eq!(after.total, 2, "summary() must reflect appended row immediately");
    }
}
