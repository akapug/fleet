
use crate::lenient::{Lenient, Soft};
use crate::store::ChatStore;
use fleetd_infra::heap::shallow_hash;
use fleetd_infra::wait::{Signal, Waiter};
use serde::de::MapAccess;
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

pub const NAME: &str = ".positions.json";
pub const VERSION: i64 = 1;
const ADOPTED_STAMP: &str = ".adopted";
/// Advisory binary sidecar storing `(family, name, stamp)` metadata (no `text_bytes`) tied to `.positions.json`'s exact
/// `(dev, ino, mtime, mtime_nsec, size)` so a restart avoids re-reading unchanged RAM files on pass 1 without
/// duplicating the payload bytes on disk. Ignored whenever missing, older version, corrupt, or out of sync with
/// `.positions.json`.
const STAMPS_NAME: &str = ".positions.stamps";
const STAMPS_MAGIC: &[u8; 8] = b"FLTPST03";
const STAMPS_HEADER_LEN: usize = 56;
const STAMPS_MIN_REC_LEN: usize = 44;
/// Append-only delta journal beside `.positions.json` carrying per-pass updates/appends/deletions between
/// full snapshot compactions. Replayed on top of `.positions.json` by both `put_back` and `Keeper::load`.
const DELTA_NAME: &str = ".positions.delta.jsonl";
/// When the last whole pass of the keeper began, written after every pass, one that found nothing changed included.
const KEPT_AT_NAME: &str = ".positions.kept-at";
/// Below this base `.positions.json` size, direct snapshot writes are already tiny and no delta sidecar is needed.
const DELTA_MIN_BASE_BYTES: u64 = 32 * 1024;
/// Compact `.positions.delta.jsonl` back into `.positions.json` once the delta journal reaches this byte size (8 MiB).
const DELTA_COMPACT_BYTES: u64 = 8 * 1024 * 1024;
/// Compact `.positions.delta.jsonl` back into `.positions.json` after this many delta passes (120 * 180s = 6 h).
const DELTA_COMPACT_PASSES: usize = 120;
const POSITIONS_KEEP_FAMILIES: &[&str] = &["cursor", "ack", "redacted"];

/// Files at or above this size keep a 64-byte head + 64-byte tail witness so same-inode append growth
/// (e.g. `state/ack/*.jsonl`) reads only the newly appended tail instead of re-reading from offset 0.
const APPEND_WITNESS_MIN_SIZE: u64 = 4096;
const WITNESS_LEN: usize = 64;
/// Buffer size for draining inotify events on the watched family directories.
const WATCH_BUF_BYTES: usize = 64 * 1024;
/// Output buffer for writing `.positions.json` and `.positions.stamps`.
const WRITE_BUF_BYTES: usize = 256 * 1024;

/// Subdirectory under `<state root>` where durable copies of the roster and kept families live.
pub const DURABLE_DIR: &str = "chat-durable";

/// `<state root>/chat-durable/.positions.json` (`positionkeep.durable_path`, beside `roster.durable_path`).
pub fn durable_path(store: &ChatStore) -> Option<PathBuf> {
    Some(store.global_dir.join(DURABLE_DIR).join(NAME))
}

fn stamps_path(durable: &Path) -> PathBuf {
    durable.with_file_name(STAMPS_NAME)
}

fn delta_path(durable: &Path) -> PathBuf {
    durable.with_file_name(DELTA_NAME)
}

/// The stamp of the last kept copy of the positions: what moved before it is in the copy. None when none was ever kept.
pub(crate) fn kept_at(store: &ChatStore) -> Option<String> {
    let bytes = fleetd_infra::fs::read_regular(&durable_path(store)?.with_file_name(KEPT_AT_NAME)).ok()?;
    let at = String::from_utf8(bytes).ok()?;
    crate::readop::parse_ts_epoch(at.trim()).map(|at| crate::store::format_unix_ts(at.max(0) as u64))
}

/// The families this store keeps; a name with a path separator is never one.
pub fn families(_store: &ChatStore) -> Vec<String> {
    POSITIONS_KEEP_FAMILIES.iter().map(|f| (*f).to_string()).collect()
}

/// `_kept(name)`: a position or ack file, not a lock, a temporary or a transaction journal.
fn kept_name(name: &str) -> bool {
    !name.ends_with(".lock") && !name.ends_with(".tmp") && !name.starts_with(".cursor-txn-") && !name.starts_with("tmp") && !name.contains(".tmp")
}

type Stamp = (u64, u64, i64, i64, u64);

fn stamp_from_meta(meta: &fs::Metadata) -> Stamp {
    (meta.dev(), meta.ino(), meta.mtime(), meta.mtime_nsec(), meta.size())
}

struct AppendWitness {
    head: [u8; WITNESS_LEN],
    tail: [u8; WITNESS_LEN],
}

impl AppendWitness {
    fn from_bytes(bytes: &[u8]) -> Option<Box<Self>> {
        if (bytes.len() as u64) < APPEND_WITNESS_MIN_SIZE {
            return None;
        }
        let mut head = [0u8; WITNESS_LEN];
        let mut tail = [0u8; WITNESS_LEN];
        head.copy_from_slice(&bytes[..WITNESS_LEN]);
        tail.copy_from_slice(&bytes[bytes.len() - WITNESS_LEN..]);
        Some(Box::new(Self { head, tail }))
    }
}

/// One file as the durable copy holds it.
struct Entry {
    stamp: Option<Stamp>,
    text: String,
}

type Saved = HashMap<String, Entry>;

/// One file as the running keeper holds it: what says whether it changed, never its text.
struct Kept {
    stamp: Option<Stamp>,
    len: usize,
    hash: u64,
    /// Head/tail witness for large files (`size >= APPEND_WITNESS_MIN_SIZE`) so append-only `.jsonl`
    /// growth verifies unchanged prefix/boundary and reads only the newly appended bytes.
    witness: Option<Box<AppendWitness>>,
    seen_gen: u64,
}

impl Kept {
    fn of(stamp: Option<Stamp>, text: &str, seen_gen: u64) -> Kept {
        let witness = AppendWitness::from_bytes(text.as_bytes());
        Kept { stamp, len: text.len(), hash: fnv1a(FNV_SEED, text), witness, seen_gen }
    }

    fn holds(&self, text: &str) -> bool {
        self.len == text.len() && self.hash == fnv1a(FNV_SEED, text)
    }
}

const FNV_SEED: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a, resumed from `hash`, so an appended tail extends a held file's hash without its text.
fn fnv1a(hash: u64, text: &str) -> u64 {
    text.bytes().fold(hash, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))
}

type Held = HashMap<Box<str>, Kept>;

static KEPT_FILES: AtomicUsize = AtomicUsize::new(0);
static KEPT_BYTES: AtomicU64 = AtomicU64::new(0);

struct WatchedDir {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

struct DirWatcher {
    waiter: Waiter,
    families: BTreeMap<String, WatchedDir>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BaseId {
    ino: u64,
    mtime: i64,
    mtime_nsec: i64,
    size: u64,
    at: Option<String>,
}

/// The resident's copy: {family: {name: Entry}}, read from the RAM files a file at a time as they change.
#[derive(Default)]
pub struct Keeper {
    held: BTreeMap<String, Held>,
    loaded: bool,
    pass_gen: u64,
    watcher: Option<DirWatcher>,
    base: Option<BaseId>,
    delta_bytes: u64,
    delta_passes: usize,
    delta_needs_compact: bool,
}

/// One family's files as the durable copy holds them; a name whose text is not a string is left out.
impl<'de> Soft<'de> for Option<Saved> {
    fn other() -> Self {
        None
    }
    fn object<A: MapAccess<'de>>(mut m: A) -> Result<Self, A::Error> {
        let mut held = Saved::with_capacity(m.size_hint().unwrap_or(0));
        while let Some((name, Lenient(text))) = m.next_entry::<String, Lenient<Option<String>>>()? {
            if let Some(text) = text {
                held.insert(name, Entry { stamp: None, text });
            }
        }
        Ok(Some(held))
    }
}

#[derive(Deserialize)]
struct DurableDoc {
    v: Option<i64>,
    at: Option<String>,
    families: Option<BTreeMap<String, Lenient<Option<Saved>>>>,
}

struct SortedFamily<'a>(&'a [(&'a str, &'a Entry)]);

impl Serialize for SortedFamily<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(self.0.len()))?;
        for (name, ent) in self.0 {
            map.serialize_entry(name, &ent.text)?;
        }
        map.end()
    }
}

struct FamiliesDoc<'a>(&'a [(&'a str, Vec<(&'a str, &'a Entry)>)]);

impl Serialize for FamiliesDoc<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(self.0.len()))?;
        for (family, entries) in self.0 {
            map.serialize_entry(family, &SortedFamily(entries))?;
        }
        map.end()
    }
}

#[derive(Serialize)]
struct PositionsDoc<'a> {
    at: String,
    families: FamiliesDoc<'a>,
    v: i64,
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum DeltaLineRef<'a> {
    Base {
        v: i64,
        ino: u64,
        mtime: i64,
        mtime_nsec: i64,
        size: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        at: Option<&'a str>,
    },
    Set {
        f: &'a str,
        n: &'a str,
        t: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        s: Option<Stamp>,
    },
    App {
        f: &'a str,
        n: &'a str,
        off: usize,
        t: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        s: Option<Stamp>,
    },
    Del {
        f: &'a str,
        n: &'a str,
    },
    Pass,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum DeltaLine {
    Base {
        v: i64,
        ino: u64,
        mtime: i64,
        mtime_nsec: i64,
        size: u64,
        #[serde(default)]
        at: Option<String>,
    },
    Set {
        f: String,
        n: String,
        t: String,
        #[serde(default)]
        s: Option<Stamp>,
    },
    App {
        f: String,
        n: String,
        off: usize,
        t: String,
        #[serde(default)]
        s: Option<Stamp>,
    },
    Del {
        f: String,
        n: String,
    },
    Pass,
}

struct DeltaReplay {
    bytes: u64,
    passes: usize,
    needs_compact: bool,
}

struct LoadedDurable {
    families: BTreeMap<String, Saved>,
    base: BaseId,
    delta: DeltaReplay,
}

/// Replay `.positions.delta.jsonl` onto `families` when its `base` header matches the current `.positions.json`.
/// Any torn trailing partial line (mid-append crash) stops replay safely without losing committed lines and marks
/// the delta journal for compaction on the next write.
fn replay_delta(durable: &Path, base: &BaseId, families: &mut BTreeMap<String, Saved>) -> DeltaReplay {
    let path = delta_path(durable);
    let Ok(buf) = fleetd_infra::fs::read_regular(&path) else {
        return DeltaReplay { bytes: 0, passes: 0, needs_compact: false };
    };
    if buf.is_empty() {
        return DeltaReplay { bytes: 0, passes: 0, needs_compact: false };
    }
    let mut lines = buf.split_inclusive(|&b| b == b'\n');
    let Some(first) = lines.next() else {
        return DeltaReplay { bytes: 0, passes: 0, needs_compact: false };
    };
    if !first.ends_with(b"\n") {
        return DeltaReplay { bytes: 0, passes: 0, needs_compact: false };
    }
    let Ok(DeltaLine::Base { v, ino, mtime, mtime_nsec, size, at }) = serde_json::from_slice::<DeltaLine>(first) else {
        return DeltaReplay { bytes: 0, passes: 0, needs_compact: false };
    };
    if v != VERSION
        || ino != base.ino
        || mtime != base.mtime
        || mtime_nsec != base.mtime_nsec
        || size != base.size
        || at != base.at
    {
        return DeltaReplay { bytes: 0, passes: 0, needs_compact: false };
    }

    let mut passes = 0usize;
    let mut replayed_any = false;
    let mut needs_compact = false;
    for line in lines {
        if !line.ends_with(b"\n") {
            needs_compact = true;
            break;
        }
        match serde_json::from_slice::<DeltaLine>(line) {
            Ok(DeltaLine::Set { f, n, t, s }) => {
                families.entry(f).or_default().insert(n, Entry { stamp: s, text: t });
                replayed_any = true;
            }
            Ok(DeltaLine::App { f, n, off, t, s }) => {
                let Some(ent) = families.get_mut(&f).and_then(|h| h.get_mut(&n)) else {
                    needs_compact = true;
                    break;
                };
                if ent.text.len() != off {
                    needs_compact = true;
                    break;
                }
                ent.text.push_str(&t);
                ent.stamp = s;
                replayed_any = true;
            }
            Ok(DeltaLine::Del { f, n }) => {
                if let Some(h) = families.get_mut(&f) {
                    h.remove(&n);
                }
                replayed_any = true;
            }
            Ok(DeltaLine::Pass) => {
                passes += 1;
            }
            Ok(DeltaLine::Base { .. }) | Err(_) => {
                needs_compact = true;
                break;
            }
        }
    }
    DeltaReplay {
        bytes: buf.len() as u64,
        passes: passes.max(usize::from(replayed_any)),
        needs_compact,
    }
}

/// Load `.positions.json`, optionally overlay v3 `.positions.stamps` metadata, and replay any matching
/// `.positions.delta.jsonl`. Returns `None` when `.positions.json` does not read as a valid durable copy.
fn read_durable_state(durable: &Path, load_stamps: bool) -> Option<LoadedDurable> {
    let meta = fs::symlink_metadata(durable).ok()?;
    if !meta.is_file() {
        return None;
    }
    let durable_stamp = stamp_from_meta(&meta);
    let bytes = fleetd_infra::fs::read_regular(durable).ok()?;
    let doc: DurableDoc = serde_json::from_slice(&bytes).ok()?;
    if doc.v != Some(VERSION) {
        return None;
    }
    let raw = doc.families?;
    let mut families: BTreeMap<String, Saved> = raw
        .into_iter()
        .filter_map(|(f, Lenient(h))| h.map(|h| (f, h)))
        .collect();
    if load_stamps {
        if let Some(stamps) = read_stamps_sidecar(durable, durable_stamp) {
            for (family, fam_stamps) in stamps {
                if let Some(held) = families.get_mut(&family) {
                    for (name, stamp) in fam_stamps {
                        if let Some(ent) = held.get_mut(&name) {
                            ent.stamp = Some(stamp);
                        }
                    }
                }
            }
        }
    }
    let base = BaseId {
        ino: meta.ino(),
        mtime: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        size: meta.size(),
        at: doc.at,
    };
    let delta = replay_delta(durable, &base, &mut families);
    Some(LoadedDurable { families, base, delta })
}

// --- Advisory binary warm-start sidecar (`.positions.stamps`, metadata only) ---

fn write_stamps_sidecar(durable: &Path, durable_stamp: Stamp, sorted: &[(&str, Vec<(&str, &Entry)>)]) {
    let Ok(fam_count) = u32::try_from(sorted.len()) else { return };
    let path = stamps_path(durable);
    let _ = write_private_unsynced_with(&path, |f| {
        let mut w = BufWriter::with_capacity(WRITE_BUF_BYTES, f);
        w.write_all(STAMPS_MAGIC)?;
        w.write_all(&durable_stamp.0.to_le_bytes())?;
        w.write_all(&durable_stamp.1.to_le_bytes())?;
        w.write_all(&durable_stamp.2.to_le_bytes())?;
        w.write_all(&durable_stamp.3.to_le_bytes())?;
        w.write_all(&durable_stamp.4.to_le_bytes())?;
        w.write_all(&fam_count.to_le_bytes())?;
        w.write_all(&0u32.to_le_bytes())?;
        for (family, entries) in sorted {
            let fam_bytes = family.as_bytes();
            let fam_len = u32::try_from(fam_bytes.len()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            let ent_count = u32::try_from(entries.len()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            w.write_all(&fam_len.to_le_bytes())?;
            w.write_all(fam_bytes)?;
            w.write_all(&ent_count.to_le_bytes())?;
            for (name, ent) in entries {
                let name_bytes = name.as_bytes();
                let name_len = u32::try_from(name_bytes.len()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
                let (dev, ino, mt, mtn, sz) = ent.stamp.unwrap_or((0, 0, 0, -1, 0));
                w.write_all(&dev.to_le_bytes())?;
                w.write_all(&ino.to_le_bytes())?;
                w.write_all(&mt.to_le_bytes())?;
                w.write_all(&mtn.to_le_bytes())?;
                w.write_all(&sz.to_le_bytes())?;
                w.write_all(&name_len.to_le_bytes())?;
                w.write_all(name_bytes)?;
            }
        }
        w.flush()
    });
}

fn read_stamps_sidecar(durable: &Path, durable_stamp: Stamp) -> Option<BTreeMap<String, HashMap<String, Stamp>>> {
    let path = stamps_path(durable);
    let buf = fleetd_infra::fs::read_regular(&path).ok()?;
    if buf.len() < STAMPS_HEADER_LEN || &buf[..8] != STAMPS_MAGIC {
        return None;
    }
    let read_u64 = |pos: &mut usize| -> Option<u64> {
        let s: [u8; 8] = buf.get(*pos..*pos + 8)?.try_into().ok()?;
        *pos += 8;
        Some(u64::from_le_bytes(s))
    };
    let read_i64 = |pos: &mut usize| -> Option<i64> {
        let s: [u8; 8] = buf.get(*pos..*pos + 8)?.try_into().ok()?;
        *pos += 8;
        Some(i64::from_le_bytes(s))
    };
    let read_u32 = |pos: &mut usize| -> Option<u32> {
        let s: [u8; 4] = buf.get(*pos..*pos + 4)?.try_into().ok()?;
        *pos += 4;
        Some(u32::from_le_bytes(s))
    };

    let mut pos = 8;
    let header_stamp: Stamp = (read_u64(&mut pos)?, read_u64(&mut pos)?, read_i64(&mut pos)?, read_i64(&mut pos)?, read_u64(&mut pos)?);
    if header_stamp != durable_stamp {
        return None;
    }
    let fam_count = read_u32(&mut pos)? as usize;
    let flags = read_u32(&mut pos)?;
    if flags != 0 || fam_count > (buf.len() - pos) / 8 {
        return None;
    }

    let mut out = BTreeMap::new();
    for _ in 0..fam_count {
        let fam_len = read_u32(&mut pos)? as usize;
        let fam_bytes = buf.get(pos..pos + fam_len)?;
        pos += fam_len;
        let family = std::str::from_utf8(fam_bytes).ok()?.to_owned();
        let ent_count = read_u32(&mut pos)? as usize;
        if ent_count > (buf.len() - pos) / STAMPS_MIN_REC_LEN {
            return None;
        }
        let mut stamps = HashMap::with_capacity(ent_count);
        for _ in 0..ent_count {
            let dev = read_u64(&mut pos)?;
            let ino = read_u64(&mut pos)?;
            let mt = read_i64(&mut pos)?;
            let mtn = read_i64(&mut pos)?;
            let sz = read_u64(&mut pos)?;
            let name_len = read_u32(&mut pos)? as usize;
            let name_bytes = buf.get(pos..pos + name_len)?;
            pos += name_len;
            let name = std::str::from_utf8(name_bytes).ok()?.to_owned();
            if mtn >= 0 {
                stamps.insert(name, (dev, ino, mt, mtn, sz));
            }
        }
        out.insert(family, stamps);
    }
    (pos == buf.len()).then_some(out)
}

// --- File reading (full + append-only tail read) ---

fn read_full_regular(path: &Path) -> Option<(Stamp, String)> {
    let (bytes, _, meta) = fleetd_infra::fs::read_no_follow_meta(path, u64::MAX, false).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    Some((stamp_from_meta(&meta), text))
}

/// Attempt an incremental append-only tail read for a large file (`old_size >= APPEND_WITNESS_MIN_SIZE`) on the same
/// `(dev, ino)` whose size grew. Verifies both `[0..64]` and `[old_size-64..old_size]` against the stored witness
/// before accepting the tail; returns `None` on any mismatch or race so the caller falls back to a full read.
fn try_read_appended_tail(path: &Path, old_stamp: Stamp, witness: &mut AppendWitness) -> Option<(Stamp, String)> {
    let (old_dev, old_ino, _, _, old_size) = old_stamp;
    // fail-open-allow: passed directly to fleetd_infra::fs::open_no_follow (O_NOFOLLOW | O_NONBLOCK)
    let mut file = fleetd_infra::fs::open_no_follow(path, OpenOptions::new().read(true), true).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.dev() != old_dev || meta.ino() != old_ino || meta.size() <= old_size {
        return None;
    }
    let mut head = [0u8; WITNESS_LEN];
    file.read_exact(&mut head).ok()?;
    if head != witness.head {
        return None;
    }
    file.seek(SeekFrom::Start(old_size - WITNESS_LEN as u64)).ok()?;
    let expected_tail_read = usize::try_from(meta.size() - old_size + WITNESS_LEN as u64).ok()?;
    let mut buf = Vec::with_capacity(expected_tail_read);
    file.read_to_end(&mut buf).ok()?;
    if buf.len() < WITNESS_LEN || buf[..WITNESS_LEN] != witness.tail {
        return None;
    }
    let delta_bytes = &buf[WITNESS_LEN..];
    if delta_bytes.is_empty() {
        return None;
    }
    let delta = std::str::from_utf8(delta_bytes).ok()?.to_owned();
    let final_size = old_size.checked_add(delta_bytes.len() as u64)?;
    let mut final_stamp = stamp_from_meta(&meta);
    if final_stamp.4 != final_size {
        if let Ok(m2) = file.metadata() {
            if m2.dev() != old_dev || m2.ino() != old_ino || m2.size() != final_size {
                return None;
            }
            final_stamp = stamp_from_meta(&m2);
        } else {
            return None;
        }
    }
    witness.tail.copy_from_slice(&buf[buf.len() - WITNESS_LEN..]);
    Some((final_stamp, delta))
}

enum EntryChange {
    Unchanged,
    Set(String),
    Appended { offset: usize, delta: String },
    Deleted,
}

enum PendingOp {
    Set { family: String, name: String, text: String },
    App { family: String, name: String, offset: usize, delta: String },
    Del { family: String, name: String },
}

fn record_change(family: &str, name: &str, change: EntryChange, pending: &mut Vec<PendingOp>) -> usize {
    match change {
        EntryChange::Unchanged => 0,
        EntryChange::Set(text) => {
            pending.push(PendingOp::Set { family: family.to_owned(), name: name.to_owned(), text });
            1
        }
        EntryChange::Appended { offset, delta } => {
            pending.push(PendingOp::App { family: family.to_owned(), name: name.to_owned(), offset, delta });
            1
        }
        EntryChange::Deleted => {
            pending.push(PendingOp::Del { family: family.to_owned(), name: name.to_owned() });
            1
        }
    }
}

fn update_existing_entry(path: &Path, stamp: Stamp, ent: &mut Kept) -> EntryChange {
    if ent.stamp == Some(stamp) {
        return EntryChange::Unchanged;
    }
    if let (Some(old_stamp), Some(witness)) = (ent.stamp, ent.witness.as_deref_mut()) {
        if old_stamp.0 == stamp.0 && old_stamp.1 == stamp.1 && stamp.4 > old_stamp.4 {
            if let Some((new_stamp, delta)) = try_read_appended_tail(path, old_stamp, witness) {
                let offset = ent.len;
                ent.stamp = Some(new_stamp);
                ent.len += delta.len();
                ent.hash = fnv1a(ent.hash, &delta);
                return EntryChange::Appended { offset, delta };
            }
        }
    }
    let Some((read_stamp, text)) = read_full_regular(path) else { return EntryChange::Unchanged };
    let same = ent.holds(&text);
    *ent = Kept::of(Some(read_stamp), &text, ent.seen_gen);
    if same { EntryChange::Unchanged } else { EntryChange::Set(text) }
}

fn insert_new_entry(path: &Path, name: &str, held: &mut Held, pass_gen: u64) -> EntryChange {
    let Some((read_stamp, text)) = read_full_regular(path) else { return EntryChange::Unchanged };
    held.insert(name.into(), Kept::of(Some(read_stamp), &text, pass_gen));
    EntryChange::Set(text)
}

fn scan_dirty_entry(path: &Path, name: &str, held: &mut Held, pass_gen: u64) -> EntryChange {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return if held.remove(name).is_some() { EntryChange::Deleted } else { EntryChange::Unchanged };
    };
    if !meta.is_file() {
        return if held.remove(name).is_some() { EntryChange::Deleted } else { EntryChange::Unchanged };
    }
    let stamp = stamp_from_meta(&meta);
    if let Some(ent) = held.get_mut(name) {
        ent.seen_gen = pass_gen;
        return update_existing_entry(path, stamp, ent);
    }
    insert_new_entry(path, name, held, pass_gen)
}

impl Keeper {
    pub fn new() -> Self {
        Self::default()
    }

    /// The copy on disk is the starting point, so a pass after a restart rewrites nothing that did not change.
    /// Loads `.positions.json`, overlays metadata-only `.positions.stamps` (when matching `.positions.json`'s exact
    /// `(dev, ino, mtime, size)`), and replays any matching `.positions.delta.jsonl` so unchanged RAM files are
    /// verified by `fstatat` alone. Whenever `.positions.stamps` is absent, older version, corrupt, or out of sync,
    /// base entries load with `stamp = None` and pass 1 verifies live RAM bytes once.
    fn load(&mut self, durable: &Path, families: &[String]) {
        self.loaded = true;
        let Some(mut loaded) = read_durable_state(durable, true) else {
            return;
        };
        for family in families {
            if let Some(saved) = loaded.families.remove(family) {
                let held = saved.into_iter().map(|(name, e)| (name.into_boxed_str(), Kept::of(e.stamp, &e.text, 0)));
                self.held.insert(family.clone(), held.collect());
            }
        }
        self.base = Some(loaded.base);
        self.delta_bytes = loaded.delta.bytes;
        self.delta_passes = loaded.delta.passes;
        self.delta_needs_compact = loaded.delta.needs_compact;
    }

    fn heap_bytes(&self) -> usize {
        self.held
            .values()
            .map(|held| {
                let witnessed = held.values().filter(|e| e.witness.is_some()).count();
                shallow_hash(held) + witnessed * std::mem::size_of::<AppendWitness>()
            })
            .sum()
    }

    fn try_append_delta(&mut self, durable: &Path, pending: &[PendingOp]) -> io::Result<bool> {
        if self.delta_needs_compact || self.delta_passes >= DELTA_COMPACT_PASSES {
            return Ok(false);
        }
        let Some(base) = self.base.as_ref() else {
            return Ok(false);
        };
        if base.size < DELTA_MIN_BASE_BYTES {
            return Ok(false);
        }
        let Ok(meta) = fs::symlink_metadata(durable) else {
            return Ok(false);
        };
        if !meta.is_file()
            || meta.ino() != base.ino
            || meta.mtime() != base.mtime
            || meta.mtime_nsec() != base.mtime_nsec
            || meta.size() != base.size
        {
            return Ok(false);
        }

        let mut buf: Vec<u8> = Vec::with_capacity(pending.len().saturating_mul(256) + 256);
        if self.delta_passes == 0 {
            let hdr = DeltaLineRef::Base {
                v: VERSION,
                ino: base.ino,
                mtime: base.mtime,
                mtime_nsec: base.mtime_nsec,
                size: base.size,
                at: base.at.as_deref(),
            };
            serde_json::to_writer(&mut buf, &hdr).map_err(io::Error::other)?;
            buf.push(b'\n');
        }
        for op in pending {
            match op {
                PendingOp::Set { family, name, text } => {
                    let Some(ent) = self.held.get(family).and_then(|h| h.get(name.as_str())) else {
                        return Ok(false);
                    };
                    let rec = DeltaLineRef::Set { f: family, n: name, t: text, s: ent.stamp };
                    serde_json::to_writer(&mut buf, &rec).map_err(io::Error::other)?;
                    buf.push(b'\n');
                }
                PendingOp::App { family, name, offset, delta } => {
                    let Some(ent) = self.held.get(family).and_then(|h| h.get(name.as_str())) else {
                        return Ok(false);
                    };
                    let rec = DeltaLineRef::App { f: family, n: name, off: *offset, t: delta, s: ent.stamp };
                    serde_json::to_writer(&mut buf, &rec).map_err(io::Error::other)?;
                    buf.push(b'\n');
                }
                PendingOp::Del { family, name } => {
                    let rec = DeltaLineRef::Del { f: family, n: name };
                    serde_json::to_writer(&mut buf, &rec).map_err(io::Error::other)?;
                    buf.push(b'\n');
                }
            }
        }
        serde_json::to_writer(&mut buf, &DeltaLineRef::Pass).map_err(io::Error::other)?;
        buf.push(b'\n');

        let batch_bytes = buf.len() as u64;
        if self.delta_bytes.saturating_add(batch_bytes) >= DELTA_COMPACT_BYTES
            || batch_bytes.saturating_mul(2) >= base.size
        {
            return Ok(false);
        }

        let delta = delta_path(durable);
        if self.delta_passes == 0 {
            write_private_with(&delta, |f| f.write_all(&buf))?;
            self.delta_bytes = batch_bytes;
            self.delta_passes = 1;
            return Ok(true);
        }

        // fail-open-allow: passed directly to fleetd_infra::fs::open_no_follow (O_NOFOLLOW | O_NONBLOCK)
        let Ok(mut f) = fleetd_infra::fs::open_no_follow(&delta, OpenOptions::new().write(true).append(true), true)
        else {
            return Ok(false);
        };
        let Ok(dmeta) = f.metadata() else {
            return Ok(false);
        };
        if !dmeta.is_file() || dmeta.size() != self.delta_bytes {
            return Ok(false);
        }
        f.write_all(&buf)?;
        f.sync_all()?;
        self.delta_bytes += batch_bytes;
        self.delta_passes += 1;
        Ok(true)
    }

    /// The text of every held file, for one snapshot: the durable copy's with this pass's changes over it, and the live
    /// file where that no longer matches what is held. A live file that will not read keeps the copy's text, unstamped.
    fn snapshot_texts(&mut self, durable: &Path, store: &ChatStore, pending: Vec<PendingOp>) -> BTreeMap<String, Saved> {
        let mut saved = read_durable_state(durable, false).map(|l| l.families).unwrap_or_default();
        for op in pending {
            match op {
                PendingOp::Set { family, name, text } => {
                    saved.entry(family).or_default().insert(name, Entry { stamp: None, text });
                }
                PendingOp::App { family, name, offset, delta } => {
                    if let Some(e) = saved.get_mut(&family).and_then(|h| h.get_mut(&name)) {
                        if e.text.len() == offset {
                            e.text.push_str(&delta);
                        }
                    }
                }
                PendingOp::Del { .. } => {}
            }
        }
        let mut out = BTreeMap::new();
        for (family, held) in &mut self.held {
            let mut before = saved.remove(family).unwrap_or_default();
            let dir = store.state_family_dir(family);
            let mut texts = Saved::with_capacity(held.len());
            for (name, kept) in held {
                let entry = match before.remove_entry(&**name) {
                    Some((name, e)) if kept.holds(&e.text) => Some((name, Entry { stamp: kept.stamp, text: e.text })),
                    stale => match read_full_regular(&dir.join(&**name)) {
                        Some((stamp, text)) => {
                            *kept = Kept::of(Some(stamp), &text, kept.seen_gen);
                            Some((name.to_string(), Entry { stamp: Some(stamp), text }))
                        }
                        None => stale.map(|(name, e)| (name, Entry { stamp: None, text: e.text })),
                    },
                };
                texts.extend(entry);
            }
            out.insert(family.clone(), texts);
        }
        out
    }

    fn write_full_snapshot(&mut self, durable: &Path, store: &ChatStore, families: &[String], pending: Vec<PendingOp>) -> io::Result<()> {
        let texts = self.snapshot_texts(durable, store, pending);
        let ordered_families: BTreeSet<&str> = families.iter().map(String::as_str).collect();
        let mut sorted: Vec<(&str, Vec<(&str, &Entry)>)> = Vec::with_capacity(ordered_families.len());
        for family in ordered_families {
            let mut entries: Vec<(&str, &Entry)> = texts
                .get(family)
                .map(|m| m.iter().map(|(k, v)| (k.as_str(), v)).collect())
                .unwrap_or_default();
            entries.sort_unstable_by_key(|(a, _)| *a);
            sorted.push((family, entries));
        }
        let at = crate::store::now_ts();
        let doc = PositionsDoc {
            at: at.clone(),
            families: FamiliesDoc(&sorted),
            v: VERSION,
        };
        write_private_with(durable, |f| {
            let mut w = BufWriter::with_capacity(WRITE_BUF_BYTES, f);
            serde_json::to_writer(&mut w, &doc).map_err(io::Error::other)?;
            w.write_all(b"\n")?;
            w.flush()
        })?;
        let _ = fs::remove_file(delta_path(durable));
        if let Ok(meta) = fs::symlink_metadata(durable) {
            write_stamps_sidecar(durable, stamp_from_meta(&meta), &sorted);
            self.base = Some(BaseId {
                ino: meta.ino(),
                mtime: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
                size: meta.size(),
                at: Some(at),
            });
        } else {
            self.base = None;
        }
        self.delta_bytes = 0;
        self.delta_passes = 0;
        self.delta_needs_compact = false;
        Ok(())
    }

    /// One pass -> files the copy changed by (0: nothing written). Err when a family will not list or the copy will not
    /// write.
    pub fn keep(&mut self, store: &ChatStore) -> io::Result<usize> {
        let Some(durable) = durable_path(store) else { return Ok(0) };
        let began = crate::store::now_ts();
        let mut seen_fams = BTreeSet::new();
        let families: Vec<String> = families(store)
            .into_iter()
            .filter(|f| seen_fams.insert(f.clone()))
            .collect();
        if !self.loaded {
            self.load(&durable, &families);
        }
        let before_fams = self.held.len();
        self.held.retain(|f, _| seen_fams.contains(f));
        if self.held.len() < before_fams {
            self.delta_needs_compact = true;
        }
        if let Some(w) = self.watcher.as_mut() {
            let drop_fams: Vec<String> = w.families.keys().filter(|f| !seen_fams.contains(*f)).cloned().collect();
            for fam in drop_fams {
                if let Some(wd) = w.families.remove(&fam) {
                    w.waiter.unwatch_dir(&wd.path);
                }
            }
        } else if let Ok(waiter) = Waiter::new(WATCH_BUF_BYTES) {
            self.watcher = Some(DirWatcher { waiter, families: BTreeMap::new() });
        }

        // Drain all queued inotify signals once at pass start.
        let mut overflow = false;
        let mut invalidated_dirs: BTreeSet<PathBuf> = BTreeSet::new();
        let mut dirty_by_dir: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
        if let Some(w) = self.watcher.as_mut() {
            match w.waiter.wait(Some(Duration::ZERO)) {
                Ok(signals) => {
                    for sig in signals {
                        match sig {
                            Signal::Overflow => {
                                overflow = true;
                            }
                            Signal::Dir { dir, name: None, .. } => {
                                invalidated_dirs.insert(dir);
                            }
                            Signal::Dir { dir, name: Some(os), .. } => {
                                if let Some(name) = os.to_str() {
                                    if kept_name(name) {
                                        dirty_by_dir.entry(dir).or_default().insert(name.to_owned());
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Err(_) => {
                    overflow = true;
                }
            }
        }

        self.pass_gen = self.pass_gen.wrapping_add(1);
        if self.pass_gen == 0 {
            self.pass_gen = 1;
            for held in self.held.values_mut() {
                for ent in held.values_mut() {
                    ent.seen_gen = 0;
                }
            }
        }
        let pass_gen = self.pass_gen;
        let mut changed = 0usize;
        let mut pending_ops: Vec<PendingOp> = Vec::new();

        for family in &families {
            let dir = store.state_family_dir(family);
            let dir_meta = match fs::metadata(&dir) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if let Some(w) = self.watcher.as_mut() {
                        if let Some(wd) = w.families.remove(family) {
                            w.waiter.unwatch_dir(&wd.path);
                        }
                    }
                    continue;
                }
                Err(e) => return Err(e),
            };
            let cur_id = (dir_meta.dev(), dir_meta.ino());

            let can_incremental = !overflow
                && !invalidated_dirs.contains(&dir)
                && self.watcher.as_ref().is_some_and(|w| {
                    w.families
                        .get(family)
                        .is_some_and(|wd| wd.path == dir && wd.dev == cur_id.0 && wd.ino == cur_id.1)
                        && w.waiter.watching(&dir)
                });

            if can_incremental {
                let Some(dirty) = dirty_by_dir.remove(&dir) else { continue };
                if dirty.is_empty() {
                    continue;
                }
                let held = self.held.entry(family.clone()).or_default();
                let mut path = dir;
                for name in dirty {
                    path.push(&name);
                    let change = scan_dirty_entry(&path, &name, held, pass_gen);
                    path.pop();
                    changed += record_change(family, &name, change, &mut pending_ops);
                }
                continue;
            }

            // Full scan path (first pass, new/replaced directory, or inotify overflow):
            // arm the directory watch BEFORE reading entries so any concurrent change queues for next pass.
            if let Some(w) = self.watcher.as_mut() {
                if let Some(old) = w.families.remove(family) {
                    w.waiter.unwatch_dir(&old.path);
                }
                w.waiter.unwatch_dir(&dir);
                if w.waiter.watch_dir(&dir).is_ok() {
                    w.families.insert(family.clone(), WatchedDir { path: dir.clone(), dev: cur_id.0, ino: cur_id.1 });
                }
            }

            let rd = match fs::read_dir(&dir) {
                Ok(rd) => rd,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let held = self.held.entry(family.clone()).or_default();
            let mut path = dir;
            for entry in rd.flatten() {
                let raw = entry.file_name();
                let Some(name) = raw.to_str() else { continue };
                if !kept_name(name) || entry.file_type().is_ok_and(|ft| !ft.is_file()) {
                    continue;
                }
                // `DirEntry::metadata()` uses `fstatat(dirfd, d_name, AT_SYMLINK_NOFOLLOW)` on Linux,
                // avoiding full-path traversal and `PathBuf` push/pop for every unchanged entry.
                let Ok(meta) = entry.metadata() else { continue };
                if !meta.is_file() {
                    continue;
                }
                let stamp = stamp_from_meta(&meta);
                if let Some(ent) = held.get_mut(name) {
                    ent.seen_gen = pass_gen;
                    if ent.stamp == Some(stamp) {
                        continue;
                    }
                    path.push(name);
                    let change = update_existing_entry(&path, stamp, ent);
                    path.pop();
                    changed += record_change(family, name, change, &mut pending_ops);
                } else {
                    path.push(name);
                    let change = insert_new_entry(&path, name, held, pass_gen);
                    path.pop();
                    changed += record_change(family, name, change, &mut pending_ops);
                }
            }
            let removed: Vec<Box<str>> = held
                .iter()
                .filter(|(_, ent)| ent.seen_gen != pass_gen)
                .map(|(name, _)| name.clone())
                .collect();
            for name in removed {
                held.remove(&name);
                pending_ops.push(PendingOp::Del { family: family.clone(), name: name.into() });
                changed += 1;
            }
        }

        if changed > 0 && !self.try_append_delta(&durable, &pending_ops)? {
            self.write_full_snapshot(&durable, store, &families, pending_ops)?;
        }
        if changed > 0 || KEPT_FILES.load(Ordering::Relaxed) == 0 {
            KEPT_FILES.store(self.held.values().map(HashMap::len).sum(), Ordering::Relaxed);
            let names: usize = self.held.values().flat_map(HashMap::keys).map(|n| n.len()).sum();
            KEPT_BYTES.store((self.heap_bytes() + names) as u64, Ordering::Relaxed);
        }
        write_private(&durable.with_file_name(KEPT_AT_NAME), began.as_bytes())?;
        Ok(changed)
    }
}

fn write_private_inner(path: &Path, sync: bool, write_fn: impl FnOnce(&mut fs::File) -> io::Result<()>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("positions");
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = path.with_file_name(format!(".{name}.{}.{nanos}.tmp", std::process::id()));
    // fail-open-allow: a write, never a read: create_new of a fresh temporary refuses any existing path, a planted link included
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    let wrote = write_fn(&mut f).and_then(|()| if sync { f.sync_all() } else { Ok(()) });
    drop(f);
    if let Err(e) = wrote.and_then(|()| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn write_private_with(path: &Path, write_fn: impl FnOnce(&mut fs::File) -> io::Result<()>) -> io::Result<()> {
    write_private_inner(path, true, write_fn)
}

fn write_private_unsynced_with(path: &Path, write_fn: impl FnOnce(&mut fs::File) -> io::Result<()>) -> io::Result<()> {
    write_private_inner(path, false, write_fn)
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_private_with(path, |f| f.write_all(bytes))
}

/// `cursor._family_root`: the cursor family published whole, with its `.adopted` stamp, when it is not there yet and no
/// flat cursor transaction sits in the chat dir; any other family is a plain mkdir.
fn family_root(store: &ChatStore, family: &str) -> io::Result<PathBuf> {
    let dir = store.state_family_dir(family);
    if family != "cursor" || dir.is_dir() {
        fs::create_dir_all(&dir)?;
        return Ok(dir);
    }
    let flat = fs::read_dir(&store.chat_dir)
        .map(|rd| rd.flatten().any(|e| e.file_name().to_str().is_some_and(|n| n.starts_with(".cursor-txn-"))))
        .unwrap_or(false);
    if flat {
        fs::create_dir_all(&dir)?;
        return Ok(dir);
    }
    let state = dir.parent().map(Path::to_path_buf).unwrap_or_else(|| store.chat_dir.clone());
    fs::create_dir_all(&state)?;
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = state.join(format!(".cursor.adopting-{}-{nanos}", std::process::id()));
    fs::create_dir(&tmp)?;
    let got = fs::write(tmp.join(ADOPTED_STAMP), format!("{}\n", crate::store::now_ts())).and_then(|_| fs::rename(&tmp, &dir));
    if got.is_err() {
        let _ = fs::remove_dir_all(&tmp);
        if !dir.is_dir() {
            got?;
        }
    }
    Ok(dir)
}

/// `put_back()`: at boot, while the restore is owed, each position, ack and redaction file the RAM rooms lost comes back
/// from the durable copy -> {family: files put back}. A file still in the rooms is the live one and is left alone; a copy
/// that will not read is an error, never taken for an empty one.
pub fn put_back(store: &ChatStore) -> io::Result<BTreeMap<String, usize>> {
    let mut out = BTreeMap::new();
    let Some(durable) = durable_path(store) else { return Ok(out) };
    if fs::symlink_metadata(&durable).is_err() {
        return Ok(out);
    }
    let Some(mut kept) = read_durable_state(&durable, false).map(|l| l.families) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("positions durable copy {} does not read as one; nothing put back", durable.display()),
        ));
    };
    for family in families(store) {
        let Some(files) = kept.remove(&family) else { continue };
        if files.is_empty() {
            continue;
        }
        crate::store::ensure_dir_following_dangling_link(&store.chat_dir)?;
        let mut path = family_root(store, &family)?;
        let mut n = 0usize;
        for (name, ent) in &files {
            if name.contains('/') || name.is_empty() || name == "." || name == ".." || !kept_name(name) {
                continue;
            }
            if !stands_for_a_member(store, name) {
                continue;
            }
            path.push(name);
            let exists = fs::symlink_metadata(&path).is_ok();
            if !exists {
                write_private(&path, ent.text.as_bytes())?;
                n += 1;
            }
            path.pop();
        }
        if n > 0 {
            out.insert(family, n);
        }
    }
    Ok(out)
}

/// Whether a kept file of `family` named `name` stands for a member of the room it names.
fn stands_for_a_member(store: &ChatStore, name: &str) -> bool {
    let Some((room, after)) = name.split_once(".cursor.") else { return true };
    if !crate::meld::standing::is_standing_room(room) {
        return true;
    }
    let bare = after.split('.').next().unwrap_or("");
    let hex8 = |s: &str| s.len() == 8 && s.chars().all(|c| c.is_ascii_hexdigit());
    let holds = |n: &str| fleetd_infra::pair_room::may_hold(room, n);
    if holds(bare) {
        return true;
    }
    let Some((seat, _)) = bare.rsplit_once('-').filter(|(_, tail)| hex8(tail)) else { return false };
    if holds(seat) {
        return true;
    }
    crate::roster::aliases_for(store, seat).iter().any(|n| holds(n))
}

/// Seconds a cursor of a room that is gone must sit untouched before its position is reaped.
const GONE_ROOM_CURSOR_S: u64 = 3600;
/// The shortest gap between two passes of [`drop_unheld`]: the owed index is folded once per pass and the live hub's
/// cursor family is tens of thousands of files, so the drop is an hourly pass inside the 180 s keep pass.
pub const DROP_MIN_GAP_S: u64 = 3600;
/// When the last drop pass ran, in unix seconds; 0 when none ran.
static DROPPED_AT: AtomicU64 = AtomicU64::new(0);

/// One live cursor, and what the standing-room rule asks of it.
struct Cand {
    path: PathBuf,
    room: String,
    /// The seat the cursor's key stands for, its digest tail cut off.
    bare: String,
    of_others: bool,
}

/// `min_gap_s` is how long the last pass must be; 0 runs whenever called. Best-effort throughout: a cursor family this
/// store cannot read answers 0, and every cursor a fault leaves in doubt stands. The keeper drops what the live directory
/// no longer holds on its own (`scan_dirty_entry`'s `Deleted`), so nothing here touches `.positions.json`.
pub fn drop_unheld(store: &ChatStore, min_gap_s: u64) -> io::Result<usize> {
    let dir = crate::cursor::cursor_dir(store);
    let rd = match fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(_) => return Ok(0),
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let last = DROPPED_AT.load(Ordering::Relaxed);
    if min_gap_s > 0 && last != 0 && now.saturating_sub(last) < min_gap_s {
        return Ok(0);
    }
    DROPPED_AT.store(now, Ordering::Relaxed);

    let mut cands: Vec<Cand> = Vec::new();
    for entry in rd.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
        if !kept_name(&name) {
            continue;
        }
        let path = dir.join(&name);
        let Some(cn) = crate::cursor::parse_cursor_path(&path) else { continue };
        let bare = seat_stem(&cn.seat_key);
        // A room that is not a standing room, and a standing room this seat is one of the pair of, stands as it stands.
        let pair_room = crate::meld::standing::is_standing_room(&cn.room);
        let of_others = pair_room && !fleetd_infra::pair_room::may_hold(&cn.room, &bare);
        cands.push(Cand { path, room: cn.room, bare, of_others });
    }
    if cands.is_empty() {
        return Ok(0);
    }

    // A standing room of two others is one only where a row of it names the seat: the owed index is what
    // `boundary::standing_rooms` admits a room by, so a room the index files under no key of this seat is a room whose
    // boundary pass would have given it no position either. An index not caught up keeps every cursor of the kind, and
    // so does a room the index does not know (a gone room is the roomless rule's, not this one's).
    if cands.iter().any(|c| c.of_others) {
        // An index not caught up is no ground to take a position away on: `standing_rooms` asks the index and
        // does not read its `complete`, so this pass reads it itself and keeps every cursor of the kind while the
        // index is behind (the rule the comment above states). A room the index does not know keeps its position
        // too: a gone room is the roomless rule's, not this one's.
        let complete = crate::owedindex::rooms_for(store, &BTreeSet::new()).complete;
        let mut rooms_of: std::collections::BTreeMap<String, BTreeSet<String>> = std::collections::BTreeMap::new();
        for c in cands.iter().filter(|c| c.of_others && complete) {
            rooms_of.entry(c.bare.clone()).or_default().insert(c.room.clone());
        }
        let mut admitted: std::collections::HashMap<String, BTreeSet<String>> = std::collections::HashMap::new();
        for (bare, rooms) in rooms_of {
            let scope = crate::deliverable::seat_scope(store, &bare, now as i64);
            let mut names = crate::deliverable::seat_names(&bare, &scope);
            // The scope forgets a former name a day after the rename; the reach pass never does, and rings every old row
            // of a room whose position went.
            names.extend(crate::roster::aliases_for(store, &bare));
            let listed: Vec<String> = rooms.into_iter().collect();
            let theirs = crate::boundary::standing_rooms(store, &listed, &names, &bare).into_iter().collect();
            admitted.insert(bare, theirs);
        }
        for c in cands.iter_mut().filter(|c| c.of_others) {
            c.of_others = complete && !admitted.get(&c.bare).is_some_and(|rooms| rooms.contains(&c.room));
        }
    }

    let restored = store.restored_sentinel().exists();
    let mut dropped = 0usize;
    cands.retain(|c| {
        let roomless = restored && room_gone(store, &c.room) && aged(&c.path, now, GONE_ROOM_CURSOR_S) && carries_ino(&c.path);
        if !c.of_others && !roomless {
            return true;
        }
        match fs::remove_file(&c.path) {
            Ok(()) => {
                dropped += 1;
                false
            }
            // A cursor another pass took out from under us stands for the next one.
            Err(_) => true,
        }
    });
    Ok(dropped)
}

fn seat_stem(seat_key: &str) -> String {
    let hex8 = |s: &str| s.len() == 8 && s.chars().all(|c| c.is_ascii_hexdigit());
    seat_key
        .rsplit_once('-')
        .filter(|(_, tail)| hex8(tail))
        .map_or_else(|| seat_key.to_owned(), |(seat, _)| seat.to_owned())
}

/// Whether `room` has no log to read.
fn room_gone(store: &ChatStore, room: &str) -> bool {
    if room.starts_with("dm-") {
        return false;
    }
    !fs::symlink_metadata(store.room_path(room)).is_ok_and(|m| m.is_file())
}

/// Whether `path` has sat untouched for at least `secs` seconds.
fn aged(path: &Path, now: u64, secs: u64) -> bool {
    fs::metadata(path).is_ok_and(|m| now.saturating_sub(m.mtime().max(0) as u64) >= secs)
}

fn carries_ino(path: &Path) -> bool {
    fleetd_infra::fs::read_regular(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|row| row.get("ino").and_then(Value::as_u64))
        .is_some()
}

pub fn put_back_roster(store: &ChatStore) -> io::Result<usize> {
    let copy = store.global_dir.join(DURABLE_DIR).join(".roster.json");
    if fs::symlink_metadata(&copy).is_err() {
        return Ok(0);
    }
    crate::store::ensure_dir_following_dangling_link(&store.chat_dir)?;
    let _lock = store.named_lock(crate::nativejoin::ROSTER_LOCK).map_err(|e| io::Error::other(e.to_string()))?;
    let live = store.chat_dir.join(".roster.json");
    if fs::symlink_metadata(&live).is_ok() {
        return Ok(0);
    }
    let bytes = fleetd_infra::fs::read_regular(&copy)?;
    let Ok(Value::Object(rows)) = serde_json::from_slice::<Value>(&bytes) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("roster durable copy {} does not read as a roster; nothing put back", copy.display()),
        ));
    };
    if rows.is_empty() {
        return Ok(0);
    }
    write_private(&live, &bytes)?;
    Ok(rows.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let d = std::env::temp_dir().join(format!(
                "positionkeep-unit-{tag}-{}-{nanos}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&d).unwrap();
            Self(d)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn same_stamp_atomic_replace_with_new_inode_is_detected() {
        let s = Scratch::new("inode-replace");
        let chat = s.0.join("chat");
        let store = ChatStore::new(&chat, &s.0);
        let cur_dir = chat.join("state/cursor");
        fs::create_dir_all(&cur_dir).unwrap();
        let cur_path = cur_dir.join("ops.cursor.seat-a");
        let initial = format!("{}\n", serde_json::json!({"off": 10}));
        let updated = format!("{}\n", serde_json::json!({"off": 20}));
        assert_eq!(initial.len(), updated.len());
        fs::write(&cur_path, &initial).unwrap();

        let m1 = fs::symlink_metadata(&cur_path).unwrap();
        let orig_mtime = m1.modified().unwrap();

        let mut keeper = Keeper::new();
        assert_eq!(keeper.keep(&store).unwrap(), 1);
        assert_eq!(keeper.keep(&store).unwrap(), 0);

        // Atomic rename to a fresh inode while preserving identical (mtime, mtime_nsec, size).
        let tmp_path = cur_dir.join(".replace.tmp");
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .unwrap();
        std::io::Write::write_all(&mut f, updated.as_bytes()).unwrap();
        f.set_modified(orig_mtime).unwrap();
        drop(f);
        fs::rename(&tmp_path, &cur_path).unwrap();

        let m2 = fs::symlink_metadata(&cur_path).unwrap();
        assert_eq!(
            (m1.mtime(), m1.mtime_nsec(), m1.size()),
            (m2.mtime(), m2.mtime_nsec(), m2.size()),
            "precondition: mtime and size must match"
        );
        assert_ne!(m1.ino(), m2.ino(), "precondition: atomic rename must produce a new inode");

        assert_eq!(
            keeper.keep(&store).unwrap(),
            1,
            "atomic replacement with a new inode must be detected even when mtime and size match"
        );
        let durable = durable_path(&store).unwrap();
        let doc: Value = serde_json::from_slice(&fs::read(&durable).unwrap()).unwrap();
        assert_eq!(doc["families"]["cursor"]["ops.cursor.seat-a"], updated);
    }

    #[test]
    fn positions_json_exact_schema_key_order_and_round_trip() {
        let s = Scratch::new("schema-order");
        let chat = s.0.join("chat");
        let store = ChatStore::new(&chat, &s.0);
        let cur_dir = chat.join("state/cursor");
        let ack_dir = chat.join("state/ack");
        fs::create_dir_all(&cur_dir).unwrap();
        fs::create_dir_all(&ack_dir).unwrap();

        let special_text = "line1 \"quoted\" \\ slash \u{2603}\n";
        let simple_text = format!("{}\n", serde_json::json!({"off": 7, "row": "r1"}));
        let ack_text = format!("{}\n", serde_json::json!({"row": "r1", "state": "done"}));

        fs::write(cur_dir.join("z.cursor.seat-b"), &simple_text).unwrap();
        fs::write(cur_dir.join("a.cursor.seat-a"), special_text).unwrap();
        fs::write(ack_dir.join("ops.jsonl"), &ack_text).unwrap();
        // Non-kept files, symlinks, and subdirectories must all be ignored.
        fs::write(cur_dir.join("ignored.lock"), "lock").unwrap();
        fs::write(cur_dir.join("ignored.tmp"), "tmp").unwrap();
        fs::write(cur_dir.join("mid.tmp.part"), "tmp").unwrap();
        fs::write(cur_dir.join("tmpfile"), "tmp").unwrap();
        fs::write(cur_dir.join(".cursor-txn-room.ops.json"), "txn").unwrap();
        fs::create_dir_all(cur_dir.join("nested-dir")).unwrap();
        symlink(cur_dir.join("a.cursor.seat-a"), cur_dir.join("link.cursor.seat-c")).unwrap();

        let mut keeper = Keeper::new();
        assert_eq!(keeper.keep(&store).unwrap(), 3);
        let held: BTreeMap<String, usize> = keeper.held.iter().map(|(f, h)| (f.clone(), h.len())).collect();
        assert_eq!(held.get("cursor"), Some(&2));
        assert_eq!(held.get("ack"), Some(&1));

        let durable = durable_path(&store).unwrap();
        let raw = fs::read_to_string(&durable).unwrap();
        assert!(raw.ends_with('\n'), "durable copy must end with newline");
        // Verify exact sorted top-level and nested key order matching serde_json::Map.
        let at_idx = raw.find("\"at\":").expect("at key");
        let fam_idx = raw.find("\"families\":").expect("families key");
        let ack_idx = raw.find("\"ack\":").expect("ack family");
        let cur_idx = raw.find("\"cursor\":").expect("cursor family");
        let a_idx = raw.find("\"a.cursor.seat-a\":").expect("first cursor");
        let z_idx = raw.find("\"z.cursor.seat-b\":").expect("second cursor");
        let red_idx = raw.find("\"redacted\":").expect("empty redacted family");
        let v_idx = raw.rfind("\"v\":1").expect("version key");
        assert!(at_idx < fam_idx && fam_idx < ack_idx && ack_idx < cur_idx);
        assert!(cur_idx < a_idx && a_idx < z_idx && z_idx < red_idx && red_idx < v_idx);

        // Cold-start Keeper must verify disk matches and write nothing.
        let before_ino = fs::symlink_metadata(&durable).unwrap().ino();
        let mut cold = Keeper::new();
        assert_eq!(cold.keep(&store).unwrap(), 0);
        assert_eq!(fs::symlink_metadata(&durable).unwrap().ino(), before_ino);

        // Round-trip through put_back after wiping RAM.
        fs::remove_dir_all(&chat).unwrap();
        let back = put_back(&store).unwrap();
        assert_eq!(back.get("cursor"), Some(&2));
        assert_eq!(back.get("ack"), Some(&1));
        assert_eq!(fs::read_to_string(cur_dir.join("a.cursor.seat-a")).unwrap(), special_text);
        assert_eq!(fs::read_to_string(cur_dir.join("z.cursor.seat-b")).unwrap(), simple_text);
        assert_eq!(fs::read_to_string(ack_dir.join("ops.jsonl")).unwrap(), ack_text);
    }

    #[test]
    fn a_compaction_keeps_every_unchanged_position_and_the_keeper_holds_no_text() {
        let s = Scratch::new("no-text");
        let chat = s.0.join("chat");
        let store = ChatStore::new(&chat, &s.0);
        let cur_dir = chat.join("state/cursor");
        fs::create_dir_all(&cur_dir).unwrap();
        let text = |i: usize, c: char| format!("{i}:{}\n", c.to_string().repeat(1000));
        for i in 0..100 {
            fs::write(cur_dir.join(format!("r.cursor.s{i}")), text(i, 'a')).unwrap();
        }
        let mut keeper = Keeper::new();
        assert_eq!(keeper.keep(&store).unwrap(), 100);
        let durable = durable_path(&store).unwrap();
        // One change goes to the delta; then enough change at once to force a full snapshot over it.
        fs::write(cur_dir.join("r.cursor.s0"), text(0, 'b')).unwrap();
        assert_eq!(keeper.keep(&store).unwrap(), 1);
        assert!(delta_path(&durable).exists());
        for i in 1..61 {
            fs::write(cur_dir.join(format!("r.cursor.s{i}")), text(i, 'c')).unwrap();
        }
        assert_eq!(keeper.keep(&store).unwrap(), 60);
        assert!(!delta_path(&durable).exists(), "precondition: a full snapshot replaced the delta");
        let doc: Value = serde_json::from_slice(&fs::read(&durable).unwrap()).unwrap();
        for i in 0..100 {
            let c = match i { 0 => 'b', 1..=60 => 'c', _ => 'a' };
            assert_eq!(doc["families"]["cursor"][format!("r.cursor.s{i}")], text(i, c), "position {i}");
        }
        assert!(keeper.heap_bytes() < 40_000, "100 KB of position text is not held: {} B", keeper.heap_bytes());
    }

    #[test]
    fn cold_start_load_and_mark_sweep_deletions_and_corrupt_entries() {
        let s = Scratch::new("cold-sweep");
        let chat = s.0.join("chat");
        let store = ChatStore::new(&chat, &s.0);
        let cur_dir = chat.join("state/cursor");
        fs::create_dir_all(&cur_dir).unwrap();
        fs::write(cur_dir.join("keep.cursor.s1"), "v1\n").unwrap();
        fs::write(cur_dir.join("drop1.cursor.s2"), "d1\n").unwrap();
        fs::write(cur_dir.join("drop2.cursor.s3"), "d2\n").unwrap();
        fs::write(cur_dir.join("becomes-link.cursor.s4"), "l1\n").unwrap();

        // Seed a durable file containing non-string values and a non-object family alongside valid entries.
        let durable = durable_path(&store).unwrap();
        fs::create_dir_all(durable.parent().unwrap()).unwrap();
        let seeded = serde_json::json!({
            "v": VERSION,
            "at": "2026-12-10T00:00:00Z",
            "families": {
                "cursor": {
                    "keep.cursor.s1": "v1\n",
                    "drop1.cursor.s2": "d1\n",
                    "drop2.cursor.s3": "d2\n",
                    "becomes-link.cursor.s4": "l1\n",
                    "bad-number": 123,
                    "bad-array": [1, 2],
                    "bad-obj": {"nested": true},
                    "bad-null": null
                },
                "ack": "not-an-object",
                "redacted": {}
            }
        });
        fs::write(&durable, format!("{seeded}\n")).unwrap();
        let seeded_ino = fs::symlink_metadata(&durable).unwrap().ino();

        // Cold-start load skips non-string/non-object junk, verifies all 4 valid files unchanged -> 0 writes.
        let mut keeper = Keeper::new();
        assert_eq!(keeper.keep(&store).unwrap(), 0);
        assert_eq!(keeper.held.get("cursor").map(|h| h.len()), Some(4));
        assert_eq!(fs::symlink_metadata(&durable).unwrap().ino(), seeded_ino);

        // Mutate one, add one, delete two, and replace one with a symlink.
        fs::write(cur_dir.join("keep.cursor.s1"), "v2-longer\n").unwrap();
        fs::write(cur_dir.join("added.cursor.s5"), "new\n").unwrap();
        fs::remove_file(cur_dir.join("drop1.cursor.s2")).unwrap();
        fs::remove_file(cur_dir.join("drop2.cursor.s3")).unwrap();
        fs::remove_file(cur_dir.join("becomes-link.cursor.s4")).unwrap();
        symlink(cur_dir.join("keep.cursor.s1"), cur_dir.join("becomes-link.cursor.s4")).unwrap();

        assert_eq!(keeper.keep(&store).unwrap(), 5);
        assert_eq!(keeper.held.get("cursor").map(|h| h.len()), Some(2));
        let doc: Value = serde_json::from_slice(&fs::read(&durable).unwrap()).unwrap();
        let cur_map = doc["families"]["cursor"].as_object().unwrap();
        assert_eq!(cur_map.len(), 2);
        assert_eq!(cur_map["keep.cursor.s1"], "v2-longer\n");
        assert_eq!(cur_map["added.cursor.s5"], "new\n");

        // Next unchanged pass writes nothing.
        let after_ino = fs::symlink_metadata(&durable).unwrap().ino();
        assert_eq!(keeper.keep(&store).unwrap(), 0);
        assert_eq!(fs::symlink_metadata(&durable).unwrap().ino(), after_ino);
    }

    #[test]
    fn multi_pass_large_batch_no_stale_entries_and_put_back_parity() {
        let s = Scratch::new("large-batch");
        let chat = s.0.join("chat");
        let store = ChatStore::new(&chat, &s.0);
        let cur_dir = chat.join("state/cursor");
        let ack_dir = chat.join("state/ack");
        fs::create_dir_all(&cur_dir).unwrap();
        fs::create_dir_all(&ack_dir).unwrap();

        // >110 KiB total payload exercises multiple BufWriter flushes.
        let pad = "x".repeat(180);
        for i in 0..500usize {
            let body = format!("{}\n", serde_json::json!({"v": 1, "off": i, "pad": pad}));
            fs::write(cur_dir.join(format!("room-{i:04}.cursor.seat-{:02}", i % 17)), body).unwrap();
        }
        for i in 0..20usize {
            let body = format!("{}\n", serde_json::json!({"row": format!("r-{i:02}"), "state": "done"}));
            fs::write(ack_dir.join(format!("room-{i:02}.jsonl")), body).unwrap();
        }

        let mut keeper = Keeper::new();
        assert_eq!(keeper.keep(&store).unwrap(), 520);
        assert_eq!(keeper.keep(&store).unwrap(), 0);

        // Mutate 3, delete 2, add 1 -> 6 changes, 519 files remaining.
        for i in [0usize, 250, 499] {
            let body = format!("{}\n", serde_json::json!({"v": 1, "off": i + 9000, "pad": pad}));
            fs::write(cur_dir.join(format!("room-{i:04}.cursor.seat-{:02}", i % 17)), body).unwrap();
        }
        fs::remove_file(cur_dir.join(format!("room-0010.cursor.seat-{:02}", 10))).unwrap();
        fs::remove_file(ack_dir.join("room-05.jsonl")).unwrap();
        let added = format!("{}\n", serde_json::json!({"v": 1, "off": 777}));
        fs::write(cur_dir.join("room-9999.cursor.seat-new"), &added).unwrap();

        assert_eq!(keeper.keep(&store).unwrap(), 6);
        assert_eq!(keeper.held.get("cursor").map(|h| h.len()), Some(500));
        assert_eq!(keeper.held.get("ack").map(|h| h.len()), Some(19));

        // Wipe RAM and verify put_back restores all 519 files accurately.
        fs::remove_dir_all(&chat).unwrap();
        let back = put_back(&store).unwrap();
        assert_eq!(back.get("cursor"), Some(&500));
        assert_eq!(back.get("ack"), Some(&19));
        assert_eq!(fs::read_to_string(cur_dir.join("room-9999.cursor.seat-new")).unwrap(), added);
        assert!(!cur_dir.join(format!("room-0010.cursor.seat-{:02}", 10)).exists());
        assert!(!ack_dir.join("room-05.jsonl").exists());
        let check250 = fs::read_to_string(cur_dir.join(format!("room-0250.cursor.seat-{:02}", 250 % 17))).unwrap();
        assert!(check250.contains("9250"), "mutated cursor must round-trip: {check250}");
    }

    #[test]
    fn large_same_inode_truncate_rewrite_is_never_corrupted_by_tail_read() {
        let s = Scratch::new("trunc-rewrite");
        let chat = s.0.join("chat");
        let store = ChatStore::new(&chat, &s.0);
        let ack_dir = chat.join("state/ack");
        fs::create_dir_all(&ack_dir).unwrap();
        let ack_path = ack_dir.join("ops.jsonl");

        let v1 = format!("{}\n", serde_json::json!({"row": "old-1", "state": "done"})).repeat(300);
        fs::write(&ack_path, &v1).unwrap();
        let ino1 = fs::symlink_metadata(&ack_path).unwrap().ino();

        let mut keeper = Keeper::new();
        assert_eq!(keeper.keep(&store).unwrap(), 1);

        // Overwrite same inode with O_TRUNC and larger content (must fail witness check and full-read).
        let v2 = format!("{}\n", serde_json::json!({"row": "new-rewritten", "state": "done"})).repeat(350);
        fs::write(&ack_path, &v2).unwrap();
        assert_eq!(fs::symlink_metadata(&ack_path).unwrap().ino(), ino1, "precondition: same inode");
        assert!(v2.len() > v1.len(), "precondition: larger size");

        assert_eq!(keeper.keep(&store).unwrap(), 1);
        let durable = durable_path(&store).unwrap();
        let doc: Value = serde_json::from_slice(&fs::read(&durable).unwrap()).unwrap();
        assert_eq!(doc["families"]["ack"]["ops.jsonl"], v2);
    }

    #[test]
    fn directory_replacement_rearms_watch_and_resyncs_entries() {
        let s = Scratch::new("dir-replace");
        let chat = s.0.join("chat");
        let store = ChatStore::new(&chat, &s.0);
        let cur_dir = chat.join("state/cursor");
        fs::create_dir_all(&cur_dir).unwrap();
        fs::write(cur_dir.join("a.cursor.s1"), format!("{}\n", serde_json::json!({"off": 1}))).unwrap();
        fs::write(cur_dir.join("b.cursor.s2"), format!("{}\n", serde_json::json!({"off": 2}))).unwrap();

        let mut keeper = Keeper::new();
        assert_eq!(keeper.keep(&store).unwrap(), 2);
        assert_eq!(keeper.keep(&store).unwrap(), 0);

        // Replace state/cursor directory wholesale with a new inode containing a different file set.
        fs::remove_dir_all(&cur_dir).unwrap();
        fs::create_dir_all(&cur_dir).unwrap();
        fs::write(cur_dir.join("a.cursor.s1"), format!("{}\n", serde_json::json!({"off": 10}))).unwrap();
        fs::write(cur_dir.join("c.cursor.s3"), format!("{}\n", serde_json::json!({"off": 30}))).unwrap();

        assert_eq!(keeper.keep(&store).unwrap(), 3); // a updated, b deleted, c added
        assert_eq!(keeper.held.get("cursor").map(|h| h.len()), Some(2));

        // Watch must be re-armed on the replacement directory and pick up subsequent incremental changes.
        fs::write(cur_dir.join("d.cursor.s4"), format!("{}\n", serde_json::json!({"off": 40}))).unwrap();
        assert_eq!(keeper.keep(&store).unwrap(), 1);
        assert_eq!(keeper.held.get("cursor").map(|h| h.len()), Some(3));
    }

    #[test]
    fn corrupt_or_stale_stamps_sidecar_falls_back_to_byte_verification() {
        let s = Scratch::new("corrupt-stamps");
        let chat = s.0.join("chat");
        let store = ChatStore::new(&chat, &s.0);
        let cur_dir = chat.join("state/cursor");
        fs::create_dir_all(&cur_dir).unwrap();
        let p = cur_dir.join("ops.cursor.s1");
        let live_body = format!("{}\n", serde_json::json!({"off": 1}));
        fs::write(&p, &live_body).unwrap();

        let mut keeper = Keeper::new();
        assert_eq!(keeper.keep(&store).unwrap(), 1);
        let durable = durable_path(&store).unwrap();
        let stamps = stamps_path(&durable);
        assert!(stamps.is_file(), "stamps sidecar written beside durable copy");

        // Corrupt the sidecar and verify cold start ignores it safely.
        fs::write(&stamps, b"CORRUPT-GARBAGE").unwrap();
        let mut cold = Keeper::new();
        assert_eq!(cold.keep(&store).unwrap(), 0);

        // Externally rewrite .positions.json with stale content while leaving old stamps untouched:
        // header stamp mismatch forces byte verification and heals .positions.json!
        let stale_doc = serde_json::json!({
            "v": VERSION,
            "at": "2026-12-10T00:00:00Z",
            "families": {
                "cursor": { "ops.cursor.s1": format!("{}\n", serde_json::json!({"off": 999})) },
                "ack": {},
                "redacted": {}
            }
        });
        fs::write(&durable, format!("{stale_doc}\n")).unwrap();
        let mut cold2 = Keeper::new();
        assert_eq!(cold2.keep(&store).unwrap(), 1);
        let healed: Value = serde_json::from_slice(&fs::read(&durable).unwrap()).unwrap();
        assert_eq!(healed["families"]["cursor"]["ops.cursor.s1"], live_body);
    }

    #[test]
    fn non_canonical_unicode_escapes_in_durable_json_round_trip_cleanly() {
        let s = Scratch::new("unicode-esc");
        let chat = s.0.join("chat");
        let store = ChatStore::new(&chat, &s.0);
        let cur_dir = chat.join("state/cursor");
        fs::create_dir_all(&cur_dir).unwrap();
        let body = "snowman \u{2603} / slash\n";
        fs::write(cur_dir.join("ops.cursor.s1"), body).unwrap();

        // Seed durable file using Python-style \u2603 and \/ escapes.
        let durable = durable_path(&store).unwrap();
        fs::create_dir_all(durable.parent().unwrap()).unwrap();
        let seeded = serde_json::json!({
            "at": "2026-12-10T00:00:00Z",
            "families": {
                "ack": {},
                "cursor": { "ops.cursor.s1": body },
                "redacted": {}
            },
            "v": VERSION
        });
        // Replace UTF-8 snowman and slash with Python ensure_ascii escape spellings.
        let raw = format!("{seeded}\n")
            .replace('\u{2603}', "\\u2603")
            .replace(" / ", " \\/ ");
        fs::write(&durable, raw).unwrap();
        let before_ino = fs::symlink_metadata(&durable).unwrap().ino();

        let mut cold = Keeper::new();
        assert_eq!(cold.keep(&store).unwrap(), 0, "unicode/slash escapes must match live UTF-8 bytes");
        assert_eq!(fs::symlink_metadata(&durable).unwrap().ino(), before_ino);
    }

    fn thread_write_chars() -> u64 {
        fs::read_to_string("/proc/thread-self/io")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("wchar:"))
                    .and_then(|v| v.trim().parse::<u64>().ok())
            })
            .expect("wchar in /proc/thread-self/io")
    }

    #[test]
    fn incremental_delta_pass_bounds_write_bytes_and_stamps_omits_text() {
        let s = Scratch::new("delta-write-bound");
        let chat = s.0.join("chat");
        let store = ChatStore::new(&chat, &s.0);
        let cur_dir = chat.join("state/cursor");
        let ack_dir = chat.join("state/ack");
        fs::create_dir_all(&cur_dir).unwrap();
        fs::create_dir_all(&ack_dir).unwrap();

        let pad = "p".repeat(180);
        for i in 0..500usize {
            let body = format!("{}\n", serde_json::json!({"v": 2, "off": i, "pad": pad}));
            fs::write(cur_dir.join(format!("room-{i:04}.cursor.seat-{:02}", i % 16)), body).unwrap();
        }
        let ack_line = format!("{}\n", serde_json::json!({"row": "r-0001", "seat": "s1", "state": "done", "pad": "a".repeat(64)}));
        fs::write(ack_dir.join("ops.jsonl"), ack_line.repeat(512)).unwrap(); // ~64 KiB

        let mut keeper = Keeper::new();
        assert_eq!(keeper.keep(&store).unwrap(), 501);

        let durable = durable_path(&store).unwrap();
        let stamps = stamps_path(&durable);
        let durable_size = fs::symlink_metadata(&durable).unwrap().size();
        let stamps_size = fs::symlink_metadata(&stamps).unwrap().size();
        let durable_ino_before = fs::symlink_metadata(&durable).unwrap().ino();
        assert!(durable_size > 150 * 1024, "fixture must exceed 150 KiB: {durable_size}");
        assert!(
            stamps_size < durable_size / 3,
            "stamps sidecar must store metadata only, not duplicate text_bytes: stamps={stamps_size} durable={durable_size}"
        );

        // Mutate 1 cursor + append 1 line to 64 KiB ack file.
        let updated_cur = format!("{}\n", serde_json::json!({"v": 2, "off": 99_999, "pad": pad}));
        let tmp = cur_dir.join(".upd.tmp");
        fs::write(&tmp, &updated_cur).unwrap();
        fs::rename(&tmp, cur_dir.join("room-0000.cursor.seat-00")).unwrap();
        let appended_line = format!("{}\n", serde_json::json!({"row": "r-tail", "seat": "s2", "state": "done"}));
        {
            let mut f = fs::OpenOptions::new().append(true).open(ack_dir.join("ops.jsonl")).unwrap();
            f.write_all(appended_line.as_bytes()).unwrap();
        }

        let w0 = thread_write_chars();
        assert_eq!(keeper.keep(&store).unwrap(), 2);
        let pass2_wchar = thread_write_chars().saturating_sub(w0);
        let delta = delta_path(&durable);
        let delta_size = fs::symlink_metadata(&delta).unwrap().size();
        assert!(
            pass2_wchar < 16 * 1024,
            "incremental pass must append small delta (<16 KiB), not rewrite full snapshot: pass2_wchar={pass2_wchar}"
        );
        assert!(delta_size < 4096, "delta journal for 1 cursor + 1 ack append must stay tiny: {delta_size}");
        assert_eq!(
            fs::symlink_metadata(&durable).unwrap().ino(),
            durable_ino_before,
            "incremental pass must not rewrite .positions.json"
        );
    }

    #[test]
    fn crash_and_reboot_delta_replay_restores_updates_appends_deletions_and_ignores_torn_tail() {
        let s = Scratch::new("delta-replay");
        let chat = s.0.join("chat");
        let store = ChatStore::new(&chat, &s.0);
        let cur_dir = chat.join("state/cursor");
        let ack_dir = chat.join("state/ack");
        let red_dir = chat.join("state/redacted");
        fs::create_dir_all(&cur_dir).unwrap();
        fs::create_dir_all(&ack_dir).unwrap();
        fs::create_dir_all(&red_dir).unwrap();

        let pad = "p".repeat(160);
        for i in 0..500usize {
            let body = format!("{}\n", serde_json::json!({"v": 2, "off": i, "pad": pad}));
            fs::write(cur_dir.join(format!("room-{i:04}.cursor.seat-{:02}", i % 16)), body).unwrap();
        }
        let ack_line = format!("{}\n", serde_json::json!({"row": "r-init", "seat": "s1", "state": "done", "pad": "a".repeat(64)}));
        let ack_base = ack_line.repeat(512);
        fs::write(ack_dir.join("ops.jsonl"), &ack_base).unwrap();
        let red_keep = format!("{}\n", serde_json::json!({"row": "red-keep"}));
        fs::write(red_dir.join("keep.jsonl"), &red_keep).unwrap();
        fs::write(red_dir.join("drop.jsonl"), format!("{}\n", serde_json::json!({"row": "red-drop"}))).unwrap();

        let mut keeper = Keeper::new();
        assert_eq!(keeper.keep(&store).unwrap(), 503);
        let durable = durable_path(&store).unwrap();
        let delta = delta_path(&durable);
        let base_ino = fs::symlink_metadata(&durable).unwrap().ino();
        assert!(!delta.exists(), "initial compaction must not leave a delta journal");

        // Pass 2: update 2 cursors, add 1 cursor, append 2 lines to ack, delete 2 cursors and 1 redacted.
        let upd0 = format!("{}\n", serde_json::json!({"v": 2, "off": 88_001, "pad": pad}));
        let upd1 = format!("{}\n", serde_json::json!({"v": 2, "off": 88_002, "pad": pad}));
        let added = format!("{}\n", serde_json::json!({"v": 2, "off": 88_999, "pad": pad}));
        fs::write(cur_dir.join("room-0000.cursor.seat-00"), &upd0).unwrap();
        fs::write(cur_dir.join("room-0001.cursor.seat-01"), &upd1).unwrap();
        fs::write(cur_dir.join("room-9999.cursor.seat-new"), &added).unwrap();
        fs::remove_file(cur_dir.join("room-0002.cursor.seat-02")).unwrap();
        fs::remove_file(cur_dir.join("room-0003.cursor.seat-03")).unwrap();
        fs::remove_file(red_dir.join("drop.jsonl")).unwrap();
        let app1 = format!(
            "{}\n{}\n",
            serde_json::json!({"row": "r-app-1", "seat": "s2", "state": "done"}),
            serde_json::json!({"row": "r-app-2", "seat": "s3", "state": "done"})
        );
        {
            let mut f = fs::OpenOptions::new().append(true).open(ack_dir.join("ops.jsonl")).unwrap();
            f.write_all(app1.as_bytes()).unwrap();
        }
        assert_eq!(keeper.keep(&store).unwrap(), 7);
        assert_eq!(fs::symlink_metadata(&durable).unwrap().ino(), base_ino);
        assert!(delta.is_file());

        // Pass 3: update room-0000 again + append another ack line (exercises append onto existing delta journal).
        let upd0_v2 = format!("{}\n", serde_json::json!({"v": 2, "off": 99_001, "pad": pad}));
        fs::write(cur_dir.join("room-0000.cursor.seat-00"), &upd0_v2).unwrap();
        let app2 = format!("{}\n", serde_json::json!({"row": "r-app-3", "seat": "s4", "state": "done"}));
        {
            let mut f = fs::OpenOptions::new().append(true).open(ack_dir.join("ops.jsonl")).unwrap();
            f.write_all(app2.as_bytes()).unwrap();
        }
        assert_eq!(keeper.keep(&store).unwrap(), 2);
        assert_eq!(fs::symlink_metadata(&durable).unwrap().ino(), base_ino);

        // Simulate crash mid-append: leave a torn trailing partial JSON line with no newline.
        {
            let mut f = fs::OpenOptions::new().append(true).open(&delta).unwrap();
            f.write_all(b"{\"op\":\"set\",\"f\":\"cursor\",\"n\":\"torn-entry\",\"t\":\"partial").unwrap();
        }

        // 1. Cold restart Keeper (fleetd restart, same RAM) with torn tail: sees 0 drift on live RAM,
        //    and does not rewrite .positions.json until a real change arrives.
        let mut cold_same_ram = Keeper::new();
        assert_eq!(cold_same_ram.keep(&store).unwrap(), 0);
        assert_eq!(fs::symlink_metadata(&durable).unwrap().ino(), base_ino);

        // 2. Wipe RAM (/dev/shm) and run put_back -> must replay all committed deltas and ignore the torn tail.
        fs::remove_dir_all(&chat).unwrap();
        let back = put_back(&store).unwrap();
        assert_eq!(back.get("cursor"), Some(&499));
        assert_eq!(back.get("ack"), Some(&1));
        assert_eq!(back.get("redacted"), Some(&1));
        assert_eq!(fs::read_to_string(cur_dir.join("room-0000.cursor.seat-00")).unwrap(), upd0_v2);
        assert_eq!(fs::read_to_string(cur_dir.join("room-0001.cursor.seat-01")).unwrap(), upd1);
        assert_eq!(fs::read_to_string(cur_dir.join("room-9999.cursor.seat-new")).unwrap(), added);
        assert!(!cur_dir.join("room-0002.cursor.seat-02").exists());
        assert!(!cur_dir.join("room-0003.cursor.seat-03").exists());
        assert!(!cur_dir.join("torn-entry").exists());
        assert_eq!(fs::read_to_string(ack_dir.join("ops.jsonl")).unwrap(), format!("{ack_base}{app1}{app2}"));
        assert_eq!(fs::read_to_string(red_dir.join("keep.jsonl")).unwrap(), red_keep);
        assert!(!red_dir.join("drop.jsonl").exists());

        // 3. After reboot restore (which also publishes state/cursor/.adopted), next cold pass compacts the torn delta cleanly.
        let mut cold_after_reboot = Keeper::new();
        assert_eq!(cold_after_reboot.keep(&store).unwrap(), 1, "only .adopted stamp is new after put_back");
        assert_ne!(
            fs::symlink_metadata(&durable).unwrap().ino(),
            base_ino,
            "torn delta tail must trigger full compaction on next write"
        );
        assert!(!delta.exists(), "compaction must remove old torn delta journal");
    }

    #[test]
    fn delta_journal_compacts_cleanly_at_threshold_and_resets() {
        let s = Scratch::new("delta-compact");
        let chat = s.0.join("chat");
        let store = ChatStore::new(&chat, &s.0);
        let cur_dir = chat.join("state/cursor");
        fs::create_dir_all(&cur_dir).unwrap();

        let pad = "c".repeat(180);
        for i in 0..500usize {
            let body = format!("{}\n", serde_json::json!({"v": 2, "off": i, "pad": pad}));
            fs::write(cur_dir.join(format!("room-{i:04}.cursor.seat-{:02}", i % 16)), body).unwrap();
        }

        let mut keeper = Keeper::new();
        assert_eq!(keeper.keep(&store).unwrap(), 500);
        let durable = durable_path(&store).unwrap();
        let delta = delta_path(&durable);
        let stamps = stamps_path(&durable);
        let ino1 = fs::symlink_metadata(&durable).unwrap().ino();
        assert!(!delta.exists());

        // Run DELTA_COMPACT_PASSES delta flushes; each must append to .positions.delta.jsonl without rewriting .positions.json.
        let mut prev_delta_len = 0u64;
        for step in 1..=DELTA_COMPACT_PASSES {
            let body = format!("{}\n", serde_json::json!({"v": 2, "off": 10_000 + step, "pad": pad}));
            fs::write(cur_dir.join("room-0000.cursor.seat-00"), &body).unwrap();
            assert_eq!(keeper.keep(&store).unwrap(), 1);
            assert_eq!(fs::symlink_metadata(&durable).unwrap().ino(), ino1, "pass {step} must stay incremental");
            let cur_len = fs::symlink_metadata(&delta).unwrap().size();
            assert!(cur_len > prev_delta_len, "delta journal must grow on pass {step}: {cur_len} <= {prev_delta_len}");
            prev_delta_len = cur_len;
        }

        // Next change crosses DELTA_COMPACT_PASSES -> full compaction rewrites .positions.json and removes delta.
        let final_body = format!("{}\n", serde_json::json!({"v": 2, "off": 99_999, "pad": pad}));
        fs::write(cur_dir.join("room-0000.cursor.seat-00"), &final_body).unwrap();
        assert_eq!(keeper.keep(&store).unwrap(), 1);
        let ino2 = fs::symlink_metadata(&durable).unwrap().ino();
        assert_ne!(ino2, ino1, "pass after DELTA_COMPACT_PASSES must compact .positions.json");
        assert!(!delta.exists(), "compaction must remove .positions.delta.jsonl");
        let doc: Value = serde_json::from_slice(&fs::read(&durable).unwrap()).unwrap();
        assert_eq!(doc["families"]["cursor"]["room-0000.cursor.seat-00"], final_body);
        assert!(fs::symlink_metadata(&stamps).unwrap().size() < fs::symlink_metadata(&durable).unwrap().size() / 3);

        // Reboot restore after compaction restores exact final state.
        fs::remove_dir_all(&chat).unwrap();
        let back = put_back(&store).unwrap();
        assert_eq!(back.get("cursor"), Some(&500));
        assert_eq!(fs::read_to_string(cur_dir.join("room-0000.cursor.seat-00")).unwrap(), final_body);
    }

    #[test]
    fn upgrade_from_v2_stamps_sidecar_and_legacy_positions_json_succeeds_cleanly() {
        let s = Scratch::new("upgrade-v2");
        let chat = s.0.join("chat");
        let store = ChatStore::new(&chat, &s.0);
        let cur_dir = chat.join("state/cursor");
        fs::create_dir_all(&cur_dir).unwrap();

        let pad = "u".repeat(180);
        let mut cursor_map = serde_json::Map::new();
        for i in 0..500usize {
            let name = format!("room-{i:04}.cursor.seat-{:02}", i % 16);
            let body = format!("{}\n", serde_json::json!({"v": 2, "off": i, "pad": pad}));
            fs::write(cur_dir.join(&name), &body).unwrap();
            cursor_map.insert(name, Value::String(body));
        }

        // Write a pre-upgrade .positions.json and legacy FLTPST02 stamps sidecar beside it.
        let durable = durable_path(&store).unwrap();
        fs::create_dir_all(durable.parent().unwrap()).unwrap();
        let legacy_doc = serde_json::json!({
            "at": "2026-12-13T12:00:00Z",
            "families": { "ack": {}, "cursor": cursor_map, "redacted": {} },
            "v": VERSION
        });
        fs::write(&durable, format!("{legacy_doc}\n")).unwrap();
        let dmeta = fs::symlink_metadata(&durable).unwrap();
        let mut legacy_stamps = Vec::new();
        legacy_stamps.extend_from_slice(b"FLTPST02");
        legacy_stamps.extend_from_slice(&dmeta.dev().to_le_bytes());
        legacy_stamps.extend_from_slice(&dmeta.ino().to_le_bytes());
        legacy_stamps.extend_from_slice(&dmeta.mtime().to_le_bytes());
        legacy_stamps.extend_from_slice(&dmeta.mtime_nsec().to_le_bytes());
        legacy_stamps.extend_from_slice(&dmeta.size().to_le_bytes());
        legacy_stamps.extend_from_slice(&0u32.to_le_bytes());
        legacy_stamps.extend_from_slice(&0u32.to_le_bytes());
        fs::write(stamps_path(&durable), &legacy_stamps).unwrap();
        let before_ino = dmeta.ino();

        // Cold start ignores FLTPST02 without error, verifies all 500 files unchanged -> 0 writes.
        let mut keeper = Keeper::new();
        assert_eq!(keeper.keep(&store).unwrap(), 0);
        assert_eq!(fs::symlink_metadata(&durable).unwrap().ino(), before_ino);

        // Next change appends cleanly to .positions.delta.jsonl against the legacy .positions.json.
        let updated = format!("{}\n", serde_json::json!({"v": 2, "off": 77_777, "pad": pad}));
        fs::write(cur_dir.join("room-0000.cursor.seat-00"), &updated).unwrap();
        assert_eq!(keeper.keep(&store).unwrap(), 1);
        assert_eq!(fs::symlink_metadata(&durable).unwrap().ino(), before_ino);
        assert!(delta_path(&durable).is_file());

        // Reboot restore recovers all 500 entries including the upgraded delta.
        fs::remove_dir_all(&chat).unwrap();
        let back = put_back(&store).unwrap();
        assert_eq!(back.get("cursor"), Some(&500));
        assert_eq!(fs::read_to_string(cur_dir.join("room-0000.cursor.seat-00")).unwrap(), updated);
    }

    #[test]
    fn steady_state_multi_hour_delta_passes_avoid_frequent_full_compactions() {
        let s = Scratch::new("delta-multi-hour");
        let chat = s.0.join("chat");
        let store = ChatStore::new(&chat, &s.0);
        let cur_dir = chat.join("state/cursor");
        let ack_dir = chat.join("state/ack");
        fs::create_dir_all(&cur_dir).unwrap();
        fs::create_dir_all(&ack_dir).unwrap();

        let pad = "m".repeat(180);
        for i in 0..800usize {
            let body = format!("{}\n", serde_json::json!({"v": 2, "off": i, "pad": pad}));
            fs::write(cur_dir.join(format!("room-{i:04}.cursor.seat-{:02}", i % 16)), body).unwrap();
        }
        let ack_line = format!("{}\n", serde_json::json!({"row": "r-0001", "seat": "s1", "state": "done", "pad": "a".repeat(64)}));
        fs::write(ack_dir.join("ops.jsonl"), ack_line.repeat(512)).unwrap();

        let mut keeper = Keeper::new();
        assert_eq!(keeper.keep(&store).unwrap(), 801);
        let durable = durable_path(&store).unwrap();
        let base_ino = fs::symlink_metadata(&durable).unwrap().ino();
        let base_size = fs::symlink_metadata(&durable).unwrap().size();
        assert!(base_size > 200 * 1024, "base must exceed 200 KiB: {base_size}");

        // 25 passes * ~150 changed cursors (~55 KiB/pass => ~1.35 MiB total delta):
        // must stay incremental in .positions.delta.jsonl without triggering premature full compaction at 10 passes / 1 MiB.
        let mut keep_wchar = 0u64;
        for step in 1..=25usize {
            for j in 0..150usize {
                let idx = (step * 7 + j) % 800;
                let body = format!("{}\n", serde_json::json!({"v": 2, "off": 100_000 + step * 1000 + j, "pad": pad}));
                fs::write(cur_dir.join(format!("room-{idx:04}.cursor.seat-{:02}", idx % 16)), body).unwrap();
            }
            let kw0 = thread_write_chars();
            assert_eq!(keeper.keep(&store).unwrap(), 150);
            keep_wchar = keep_wchar.saturating_add(thread_write_chars().saturating_sub(kw0));
            assert_eq!(
                fs::symlink_metadata(&durable).unwrap().ino(),
                base_ino,
                "pass {step} must stay incremental without rewriting base .positions.json"
            );
        }

        let delta = delta_path(&durable);
        let delta_size = fs::symlink_metadata(&delta).unwrap().size();
        assert!(delta_size > 1024 * 1024, "fixture must exceed legacy 1 MiB cap: {delta_size}");
        println!(
            "positionkeep delta proof: base={base_size} B, 25_passes_delta={delta_size} B, keep_wchar={keep_wchar} B ({:.2}% of 25 full rewrites)",
            (keep_wchar as f64) * 100.0 / ((base_size * 25) as f64)
        );

        // Verify exact reboot restore across all 25 delta passes.
        let last_idx = 25 * 7;
        let last_name = format!("room-{last_idx:04}.cursor.seat-{:02}", last_idx % 16);
        let expected_last = fs::read_to_string(cur_dir.join(&last_name)).unwrap();
        fs::remove_dir_all(&chat).unwrap();
        let back = put_back(&store).unwrap();
        assert_eq!(back.get("cursor"), Some(&800));
        assert_eq!(fs::read_to_string(cur_dir.join(&last_name)).unwrap(), expected_last);
    }
}
