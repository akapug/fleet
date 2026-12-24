//! A Claude Code session transcript, read without following a link: where a session's transcript is
//! ([`newest_transcript`]) and the model the session last ANSWERED with ([`served_model`]): the newest main-chain
//! assistant row's `message.model` in the transcript's tail. A sidechain (a subagent's) row and a `model` attachment never
//! count: an attachment is what Claude Code SELECTED (a proxy seat's is its Claude-side alias, and a session-start one can
//! be older than the rows after it), while an assistant row is what the provider served (a proxy writes its upstream id).
//!
//! PACKED TRANSCRIPTS. A cold-file cleaner replaces an idle session's `<session>.jsonl` with `<session>.jsonl.zst`:
//! the same bytes, mtime and mode, and no plain file. [`newest_transcript`] names whichever is there, [`open`],
//! [`tail`] and [`head`] read either, and a packed one that does not decode is an error, never no lines. A reader
//! that needs the plain NAME on disk, which `claude --resume` does, puts it back first ([`restore`]). The cleaner
//! removes a plain file only under the flock of its `projects/<project>` folder, and only while its ctime is the
//! one it read.

use crate::filecache::FileStamp;
use serde_json::Value;
use ruzstd::decoding::{FrameDecoder, StreamingDecoder};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Error, ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

/// `seats.transcript_tail_bytes`'s shipped default: how much of a transcript's end a reader that holds no settings reads.
pub const TAIL_BYTES: usize = 64 * 1024;
const MODEL_MEMO_CAP: usize = 2048;
/// Shared bounded cache for decoded tails of packed (`.jsonl.zst`) transcripts so every crate
/// (`fleetd-seats`, `fleetd-console`, `fleetd-bones`, `fleetd-store`, `fleetd-infra`) shares one
/// decompression per unchanged `.zst` instead of re-decompressing hundreds of MB on every call.
const PACKED_TAIL_CACHE_MAX_BYTES: u64 = 32 << 20;
const PACKED_TAIL_CACHE_MAX_PATHS: usize = 256;
const PACKED_TAIL_WINDOW_CAP: u64 = 4 << 20;
/// For large `.zst` files (>= 4 MiB compressed), retain at least 1 MiB (`OBSERVED_TAIL`) on the
/// first decode so a 256 KiB tail read followed by a 1 MiB observed-context read never decodes twice.
const PACKED_LARGE_ZST_BYTES: u64 = 4 << 20;
const PACKED_LARGE_MIN_STORE: u64 = 1 << 20;


#[derive(Default)]
struct ModelMemo {
    seq: u64,
    entries: HashMap<(PathBuf, usize), (u64, FileStamp, Vec<String>)>,
}

static MODEL_MEMO: LazyLock<Mutex<ModelMemo>> = LazyLock::new(|| Mutex::new(ModelMemo::default()));

#[derive(Clone)]
struct PackedTailEntry {
    packed_stamp: FileStamp,
    plain_stamp: Option<FileStamp>,
    compressed_bytes: u64,
    total_len: u64,
    window: Arc<[u8]>,
    seq: u64,
}

#[derive(Default)]
struct PackedTailCache {
    seq: u64,
    bytes: u64,
    entries: HashMap<PathBuf, PackedTailEntry>,
}

static PACKED_TAIL_CACHE: LazyLock<Mutex<PackedTailCache>> =
    LazyLock::new(|| Mutex::new(PackedTailCache::default()));

/// Stamp pair `(packed_stamp, plain_stamp)` for cache lookup/validation. Returns `None` when no
/// regular packed file exists or when the plain sibling is a non-file / unreadable (bypass cache).
fn packed_stamps(plain: &Path, packed: &Path) -> Option<(FileStamp, Option<FileStamp>, u64)> {
    if !is_packed(packed) {
        return None;
    }
    let packed_meta = std::fs::symlink_metadata(packed).ok()?;
    if !packed_meta.file_type().is_file() {
        return None;
    }
    let plain_stamp = match std::fs::symlink_metadata(plain) {
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Ok(m) if m.file_type().is_file() => Some(FileStamp::from_meta(&m)),
        _ => return None,
    };
    Some((FileStamp::from_meta(&packed_meta), plain_stamp, packed_meta.len()))
}

fn evict_packed_tail(packed: &Path) {
    let mut cache = PACKED_TAIL_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(gone) = cache.entries.remove(packed) {
        cache.bytes = cache.bytes.saturating_sub(gone.window.len() as u64);
    }
}

fn store_packed_tail(packed: &Path, mut entry: PackedTailEntry) {
    let new_bytes = entry.window.len() as u64;
    if new_bytes > PACKED_TAIL_CACHE_MAX_BYTES {
        return;
    }
    let mut cache = PACKED_TAIL_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    cache.seq = cache.seq.wrapping_add(1);
    entry.seq = cache.seq;
    if let Some(old) = cache.entries.remove(packed) {
        cache.bytes = cache.bytes.saturating_sub(old.window.len() as u64);
    }
    while cache.bytes + new_bytes > PACKED_TAIL_CACHE_MAX_BYTES
        || cache.entries.len() >= PACKED_TAIL_CACHE_MAX_PATHS
    {
        // Cost-aware LRU: among the older half of entries (or all entries if <= 2), evict the one
        // with the smallest compressed `.zst` first so tiny cold files never evict 200-650 MB ones.
        let mut by_age: Vec<(u64, u64, PathBuf)> = cache
            .entries
            .iter()
            .map(|(k, e)| (e.seq, e.compressed_bytes, k.clone()))
            .collect();
        if by_age.is_empty() {
            break;
        }
        by_age.sort_unstable_by_key(|(seq, _, _)| *seq);
        let pool = (by_age.len() / 2).max(1);
        let victim = by_age[..pool]
            .iter()
            .min_by_key(|(seq, comp, _)| (*comp, *seq))
            .map(|(_, _, p)| p.clone());
        let Some(victim) = victim else { break };
        if let Some(gone) = cache.entries.remove(&victim) {
            cache.bytes = cache.bytes.saturating_sub(gone.window.len() as u64);
        }
    }
    cache.bytes += new_bytes;
    cache.entries.insert(packed.to_path_buf(), entry);
}

/// `transcripts.SESSION`: `[A-Za-z0-9_-]+`, so a session id is one path component and never a way out of `projects/*/`.
pub fn session_id(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// A config home a transcript may be read under: absolute, with no `.` or `..` component, and a directory.
pub fn config_home(home: &str) -> bool {
    let path = Path::new(home);
    home.starts_with('/')
        && path.components().all(|c| matches!(c, std::path::Component::RootDir | std::path::Component::Normal(_)))
        && path.is_dir()
}

/// Whether `path` names a transcript a cold-file cleaner has packed.
pub fn is_packed(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name.as_encoded_bytes().ends_with(b".jsonl.zst"))
}

/// The session (or agent) a transcript's file name is for, plain or packed.
pub fn stem(name: &str) -> Option<&str> {
    name.strip_suffix(".zst").unwrap_or(name).strip_suffix(".jsonl")
}

/// The name `plain` has once it is packed.
fn packed_name(plain: &Path) -> PathBuf {
    let mut name = plain.as_os_str().to_owned();
    name.push(".zst");
    name.into()
}

/// The name a transcript has as a plain file; a plain one's own.
pub fn plain_name(path: &Path) -> PathBuf {
    if is_packed(path) { path.with_extension("") } else { path.to_path_buf() }
}

/// `session`'s transcript in one project folder: the plain file, else the packed one. While both are there the plain one
/// is the one its session writes. A link or any other non-file never counts.
pub fn in_folder(folder: &Path, session: &str) -> Option<(PathBuf, std::fs::Metadata)> {
    let plain = folder.join(format!("{session}.jsonl"));
    let packed = packed_name(&plain);
    [plain, packed].into_iter().find_map(|path| {
        let meta = std::fs::symlink_metadata(&path).ok()?;
        meta.file_type().is_file().then_some((path, meta))
    })
}

/// `transcripts.newest_transcript(home, session)`: the newest regular file `<home>/projects/*/<session>.jsonl`, or its
/// packed twin ([`in_folder`]), by mtime; dot-folders and non-files (a link included) never count.
pub fn newest_transcript(home: &str, session: &str) -> Option<PathBuf> {
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(Path::new(home).join("projects")).ok()?.flatten() {
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let Some((candidate, st)) = in_folder(&entry.path(), session) else { continue };
        let mtime = st.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if newest.as_ref().is_none_or(|(best, _)| mtime > *best) {
            newest = Some((mtime, candidate));
        }
    }
    newest.map(|(_, path)| path)
}

/// `newest_assistant_model`'s per-line test: the line decodes to an assistant row off the sidechain whose `message.model`
/// reads trimmed, non-empty and not `<synthetic>`.
pub fn assistant_model(line: &str) -> Option<String> {
    if !line.contains("\"model\"") {
        return None;
    }
    let Value::Object(row) = crate::json::decode::<Value>(line.as_bytes()).ok()? else { return None };
    if row.get("type").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    if row.get("isSidechain").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    let model = row.get("message")?.get("model")?.as_str()?.trim();
    (!model.is_empty() && model != "<synthetic>").then(|| model.to_owned())
}

/// The model `session` last answered with, read from the last `tail_bytes` of its newest transcript under `home` (a
/// longer file's first partial line and an unterminated last line dropped). None when the home or the session id is not
/// one a transcript may be read under ([`config_home`], [`session_id`]), no transcript is there, or none of its tail's
/// main-chain assistant rows names a model.
pub fn served_model(home: &str, session: &str, tail_bytes: usize) -> Option<String> {
    served_model_matching(home, session, tail_bytes, |_| true)
}

/// Like [`served_model`], but skip any model rejected by `accepts` and keep looking within the same tail.
pub fn served_model_matching(home: &str, session: &str, tail_bytes: usize, mut accepts: impl FnMut(&str) -> bool) -> Option<String> {
    if !config_home(home) || !session_id(session) {
        return None;
    }
    let path = newest_transcript(home, session)?;
    let tail = tail_bytes.max(1);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let stamp = FileStamp::from_meta(&meta);
    let key = (path.clone(), tail);
    {
        let mut memo = MODEL_MEMO.lock().unwrap_or_else(|p| p.into_inner());
        let seq = memo.seq.wrapping_add(1);
        memo.seq = seq;
        if let Some(entry) = memo.entries.get_mut(&key) {
            if entry.1 == stamp {
                entry.0 = seq;
                return entry.2.iter().find(|m| accepts(m)).cloned();
            }
        }
    }
    let (bytes, cut) = self::tail(&path, tail as u64).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.split('\n').collect();
    if cut {
        lines.remove(0);
    }
    if !text.ends_with('\n') {
        lines.pop();
    }
    let mut models: Vec<String> = Vec::new();
    for line in lines.into_iter().rev() {
        if let Some(model) = assistant_model(line) {
            if !models.contains(&model) {
                models.push(model);
            }
        }
    }
    let answer = models.iter().find(|m| accepts(m)).cloned();
    {
        let mut memo = MODEL_MEMO.lock().unwrap_or_else(|p| p.into_inner());
        if memo.entries.len() >= MODEL_MEMO_CAP && !memo.entries.contains_key(&key) {
            let mut by_age: Vec<(u64, (PathBuf, usize))> = memo
                .entries
                .iter()
                .map(|(k, (s, _, _))| (*s, k.clone()))
                .collect();
            by_age.sort_unstable_by_key(|(s, _)| *s);
            let drop_n = by_age.len() / 2;
            for (_, old_key) in by_age.into_iter().take(drop_n) {
                memo.entries.remove(&old_key);
            }
        }
        let seq = memo.seq.wrapping_add(1);
        memo.seq = seq;
        memo.entries.insert(key, (seq, stamp, models));
    }
    answer
}

/// The sample immediately before a carry's cut. A trailing partial record can extend the sample.
pub const MANIFEST_CUT_BYTES: u64 = 4096;
/// Capture refuses a longer sample even if the caller has a larger scan budget.
pub const MAX_ANCHOR_BYTES: u64 = 1 << 20;

/// Capture and both readers bind the same bytes, including the newline before a partial record.
pub fn manifest_cut_start(cut: u64, offset: u64) -> u64 {
    cut.saturating_sub(MANIFEST_CUT_BYTES).min(offset.saturating_sub(1))
}

/// A file may have been rewritten in place since capture, even at the same inode and length.
pub fn manifest_cut_matches(start: u64, offset: u64, anchor: &[u8], expected: Option<&str>) -> bool {
    let line_start = start + anchor.iter().rposition(|b| *b == b'\n').map_or(0, |p| p as u64 + 1);
    offset == line_start && expected.is_some_and(|digest| crate::crypto::sha256_hex(anchor) == digest)
}

/// The bytes a transcript line must hold to be a compact boundary: a reader tests it before decoding the line.
pub const BOUNDARY_NEEDLE: &str = "\"compact_boundary\"";

/// A transcript record's own `timestamp` (ISO 8601 as Claude Code writes it, milliseconds included) as UTC epoch seconds.
pub fn record_epoch(rec: &serde_json::Map<String, Value>) -> Option<f64> {
    let ts = rec.get("timestamp").and_then(Value::as_str)?.trim();
    crate::time::UtcTimestamp::parse_rfc3339(ts)
        .or_else(|| crate::time::UtcTimestamp::parse_iso_utc(ts))
        .map(crate::time::UtcTimestamp::as_unix_f64)
}

/// The compaction a record marks: `Some(at)` for a `system`/`compact_boundary` record (its own time, None when it
/// states none that reads), None for any other record. Powercompact's carry (`fleetd-hooks` attach `since`) and the
/// stack's memory layer (`fleetd-bones` needs `read_memory`) count a fold by this one test.
pub fn compact_boundary(rec: &serde_json::Map<String, Value>) -> Option<Option<f64>> {
    (rec.get("type").and_then(Value::as_str) == Some("system")
        && rec.get("subtype").and_then(Value::as_str) == Some("compact_boundary"))
    .then(|| record_epoch(rec))
}

/// Open a transcript, following final links to a regular file while refusing FIFOs, devices, directories and link loops
/// without blocking.
pub fn open(transcript: impl AsRef<Path>) -> std::io::Result<File> {
    open_own(&crate::fs::shared_target(transcript.as_ref())?)
}

/// [`open`], refusing a final link. A transcript that is packed, in part or whole ([`Source`]), opens as its plain bytes in a
/// file of its own that has no name, so a caller seeks and stats it as the transcript it was.
pub fn open_own(path: &Path) -> std::io::Result<File> {
    match Source::of(path)? {
        Source::Plain(plain) => open_regular(&plain),
        packed => unpacked(&packed),
    }
}

/// The last `max` bytes of a transcript and whether it was cut, as [`crate::fs::read_no_follow`]'s tail read answers them.
pub fn tail(path: &Path, max: u64) -> std::io::Result<(Vec<u8>, bool)> {
    let plain = plain_name(path);
    if std::fs::symlink_metadata(&plain).is_ok_and(|m| m.is_file() && m.len() > max) && !tail_is_packed(&plain, true) {
        return crate::fs::read_no_follow(&plain, max, true);
    }
    tail_and_length(path, max).map(|(held, length)| (held, length > max))
}

/// The last `max` bytes of a transcript and how many it holds in all. A packed one is decoded past, never written
/// out: with [`open_own`], a new front wrote every idle seat's packed session to the disk to read 256 KiB of each.
pub fn tail_and_length(path: &Path, max: u64) -> std::io::Result<(Vec<u8>, u64)> {
    let plain = plain_name(path);
    let packed = packed_name(&plain);
    let before = packed_stamps(&plain, &packed);
    if let Some((ps, pls, _)) = before {
        let hit = {
            let mut cache = PACKED_TAIL_CACHE.lock().unwrap_or_else(|p| p.into_inner());
            cache.seq = cache.seq.wrapping_add(1);
            let seq = cache.seq;
            cache
                .entries
                .get_mut(&packed)
                .filter(|e| {
                    e.packed_stamp == ps
                        && e.plain_stamp == pls
                        && (e.window.len() as u64 >= max || e.window.len() as u64 == e.total_len)
                })
                .map(|e| {
                    e.seq = seq;
                    (Arc::clone(&e.window), e.total_len)
                })
        };
        if let Some((window, total_len)) = hit {
            let want = (max.min(total_len) as usize).min(window.len());
            return Ok((window[window.len() - want..].to_vec(), total_len));
        }
    }
    let source = Source::of(path)?;
    match &source {
        Source::Plain(plain_path) => {
            if before.is_some() {
                evict_packed_tail(&packed);
            }
            let mut file = open_regular(plain_path)?;
            let length = file.metadata()?.len();
            file.seek(SeekFrom::Start(length.saturating_sub(max)))?;
            let mut held = Vec::new();
            file.take(length.min(max)).read_to_end(&mut held)?;
            Ok((held, length))
        }
        Source::Packed(p) | Source::Joined(p, _) => {
            let decode_max = match before {
                Some((_, _, comp)) if max <= PACKED_TAIL_WINDOW_CAP && comp >= PACKED_LARGE_ZST_BYTES => {
                    max.max(PACKED_LARGE_MIN_STORE)
                }
                _ => max,
            };
            let (held, total_len) = match last(source.reader()?, decode_max) {
                Ok(v) => v,
                Err(e) => {
                    evict_packed_tail(p);
                    return Err(e);
                }
            };
            if let (Some((ps, pls, comp)), Some((aps, apls, _))) = (before, packed_stamps(&plain, p)) {
                if ps == aps && pls == apls {
                    let keep = held.len().min(PACKED_TAIL_WINDOW_CAP as usize);
                    let window = Arc::from(&held[held.len() - keep..]);
                    store_packed_tail(
                        p,
                        PackedTailEntry {
                            packed_stamp: ps,
                            plain_stamp: pls,
                            compressed_bytes: comp,
                            total_len,
                            window,
                            seq: 0,
                        },
                    );
                }
            }
            let want = (max.min(total_len) as usize).min(held.len());
            Ok((held[held.len() - want..].to_vec(), total_len))
        }
    }
}

/// The last `max` bytes of `source` and how many it held, holding at most those and one read (1 MiB) at a time.
fn last(mut source: impl Read, max: u64) -> std::io::Result<(Vec<u8>, u64)> {
    let max = usize::try_from(max).unwrap_or(usize::MAX);
    let (mut held, mut length) = (Vec::new(), 0);
    loop {
        let n = (&mut source).take((max as u64).clamp(1 << 16, 1 << 20)).read_to_end(&mut held)?;
        length += n as u64;
        if held.len() > max {
            held.drain(..held.len() - max);
        }
        if n == 0 {
            return Ok((held, length));
        }
    }
}

/// Whether some of a transcript's rows are packed, so that its plain file, if any, is not all of it.
pub fn partly_packed(path: &Path) -> bool {
    !matches!(Source::of(path), Ok(Source::Plain(_)))
}

/// Whether a tail read from the plain file at `plain` alone, `cut` at its start or not, misses packed rows. A cut one is the
/// transcript's own end whatever is packed beside it, unless the file is an unfinished copy of the packed one.
pub fn tail_is_packed(plain: &Path, cut: bool) -> bool {
    if !cut {
        return partly_packed(plain);
    }
    let packed = packed_name(plain);
    if !is_packed(&packed) || !std::fs::symlink_metadata(&packed).is_ok_and(|m| m.is_file()) {
        return false;
    }
    // The header alone settles it for a file as long as the packed one, which each restored session has.
    let short = || {
        let mut part = open_regular(plain)?;
        let whole = Unpack::open(&packed)?.stated().max(START_BYTES);
        Ok::<_, Error>(part.metadata()?.len() < whole && matches!(beside(&mut part, &packed)?, Beside::Short(_)))
    };
    short().unwrap_or(false) // fail-open-allow: the plain file answers for itself where the packed one does not read
}

/// The first `max` bytes of a transcript; a packed one is decoded no further than that.
pub fn head(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    let source = Source::of(path)?;
    if let Source::Plain(plain) = &source {
        return crate::fs::read_head(plain, max);
    }
    let mut bytes = Vec::new();
    source.reader()?.take(max).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The first `head_max` and last `tail_max` plain bytes of a `.zst` transcript file, decoded in-process
/// up to `limit` decoded bytes without spawning a `zstd` child process or buffering the full file.
pub fn zst_head_and_tail(path: &Path, head_max: u64, tail_max: u64, limit: u64) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let mut reader = Unpack::open(path)?.take(limit);
    let head_cap = usize::try_from(head_max).unwrap_or(usize::MAX);
    let tail_cap = usize::try_from(tail_max).unwrap_or(usize::MAX);
    let mut head = Vec::new();
    let mut tail = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        if head.len() < head_cap {
            let take = chunk.len().min(head_cap - head.len());
            head.extend_from_slice(&chunk[..take]);
        }
        if tail_cap > 0 {
            if chunk.len() >= tail_cap {
                tail.clear();
                tail.extend_from_slice(&chunk[chunk.len() - tail_cap..]);
            } else {
                tail.extend_from_slice(chunk);
                if tail.len() > tail_cap.saturating_mul(2) {
                    tail.drain(..tail.len() - tail_cap);
                }
            }
        }
    }
    if tail.len() > tail_cap {
        tail.drain(..tail.len() - tail_cap);
    }
    Ok((head, tail))
}

/// Put `session`'s plain transcript back whole ([`Source`]), and those of its sub-agents, for a reader that finds them by
/// their plain names. Ok(None) when the session's own is whole already, or none is there. The packed files stay. A plain
/// file takes the mtime and mode of the newest part it is made of, so the session is as old as it was. All of it under the
/// project folder's flock, so a cleaner at work there is waited for and what it removed is put back.
pub fn restore(home: &str, session: &str) -> std::io::Result<Option<PathBuf>> {
    let Some(found) = newest_transcript(home, session) else { return Ok(None) };
    let plain = plain_name(&found);
    let folder = File::open(plain.parent().unwrap_or(Path::new(".")))?;
    while let Err(why) = folder.lock() {
        if why.kind() != ErrorKind::Interrupted {
            return Err(why);
        }
    }
    let back = restore_held(&plain);
    // Said, not left to the close: a process another thread forks meanwhile holds a copy of the descriptor.
    let _ = folder.unlock();
    Ok(back?.then_some(plain))
}

/// [`restore`]'s work, its project folder locked.
fn restore_held(plain: &Path) -> std::io::Result<bool> {
    let back = put_back(plain)?;
    let mut folders = vec![plain.with_extension("").join("subagents")];
    while let Some(folder) = folders.pop() {
        let entries = match std::fs::read_dir(&folder) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            entries => entries.map_err(|e| named(&folder, &e))?,
        };
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() && plain_name(&entry.path()).extension().is_some_and(|e| e == "jsonl") {
                put_back(&plain_name(&entry.path()))?;
            }
        }
    }
    Ok(back)
}

/// No cleaner packs a file written within a day.
const COLD: std::time::Duration = std::time::Duration::from_secs(86400);

/// Change the ctime of a whole plain file, and nothing else: a cleaner that chose it before this resume then leaves it. One
/// that cannot be marked (a link, another user's file) is none the cleaner takes.
// writes: <the agent's claude home>/projects: a packed transcript made whole again; asked fleet seat start
fn mark(plain: &Path) -> std::io::Result<()> {
    let file = open_regular(plain)?;
    let meta = file.metadata()?;
    if meta.modified()?.elapsed().is_ok_and(|age| age > COLD) {
        file.set_permissions(meta.permissions())?;
    }
    Ok(())
}

/// Make the file at `plain` whole; false when it was. It appears whole or not at all. A file that came meanwhile is never
/// written over, and what is appended to a part while its whole takes its place is carried over.
// writes: <the agent's claude home>/projects: a packed transcript made whole again; asked fleet seat start
fn put_back(plain: &Path) -> std::io::Result<bool> {
    let packed = packed_name(plain);
    // Twice: a file that came while its whole was made is judged as the part it is.
    for _ in 0..2 {
        let mut part = match std::fs::symlink_metadata(plain) {
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Ok(m) if !m.is_file() => return Ok(false),
            _ => Some(open_regular(plain)?),
        };
        let is_whole = !is_packed(&packed) || !std::fs::symlink_metadata(&packed).is_ok_and(|m| m.is_file());
        let held = match &mut part {
            _ if is_whole => Beside::Whole,
            None => Beside::Short(0),
            Some(part) => beside(part, &packed)?,
        };
        if matches!(held, Beside::Whole) {
            if part.is_some() {
                let _ = mark(plain);
            }
            return Ok(false);
        }
        let mut scratch = plain.as_os_str().to_owned();
        scratch.push(format!(".restoring-{}-{}", std::process::id(), next_scratch()));
        let scratch = PathBuf::from(scratch);
        let placed = make_whole(plain, &packed, part, &held, &scratch);
        let _ = std::fs::remove_file(&scratch);
        if placed.map_err(|e| named(&packed, &e))? {
            if let Some(folder) = plain.parent() {
                crate::fs::sync_dir(folder)?;
            }
            return Ok(true);
        }
    }
    Err(Error::new(ErrorKind::AlreadyExists, format!("{}: it came and went while its packed rows were put back", plain.display())))
}

/// [`put_back`]'s file, made under the name `scratch` and then given the name `plain`; false when a file came there that was
/// not when it began.
// writes: <the agent's claude home>/projects: a packed transcript made whole again; asked fleet seat start
fn make_whole(plain: &Path, packed: &Path, part: Option<File>, held: &Beside, scratch: &Path) -> std::io::Result<bool> {
    let meta = match &part {
        Some(part) => part.metadata()?,
        None => std::fs::symlink_metadata(packed)?,
    };
    // Appended to: once it has its name, its session may write to it while the last rows of the part are carried over.
    let mut file = std::fs::OpenOptions::new().append(true).create_new(true).mode(0o600).open(scratch)?;
    let newer = matches!(held, Beside::Newer);
    let mut older = Unpack::open(packed)?;
    older.end_row = newer;
    std::io::copy(&mut older, &mut file)?;
    let mut part = part;
    if let (true, Some(part)) = (newer, &mut part) {
        std::io::copy(part, &mut file)?;
    }
    file.set_permissions(meta.permissions())?;
    file.set_modified(meta.modified()?)?;
    file.sync_all()?;
    let Some(mut part) = part else {
        return match std::fs::hard_link(scratch, plain) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
            linked => linked.map(|()| true),
        };
    };
    std::fs::rename(scratch, plain)?;
    let mut late = Vec::new();
    if let Beside::Short(copied) = held {
        part.seek(SeekFrom::Start(*copied))?;
        part.read_to_end(&mut late)?;
        let mut rest = Unpack::open(packed)?;
        std::io::copy(&mut rest.by_ref().take(*copied), &mut std::io::sink())?;
        if agree(&mut &late[..], &mut rest)?.is_some() {
            late.clear(); // its writer went on copying the packed rows, which are all there
        } else if older.last != b'\n' {
            late.insert(0, b'\n');
        }
    } else {
        part.read_to_end(&mut late)?;
    }
    if !late.is_empty() {
        std::io::Write::write_all(&mut file, &late)?; // in one write, so no row of the session comes between two halves of another
        file.sync_all()?;
    }
    Ok(true)
}

fn next_scratch() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// How much of the start of two files says whether one goes on from the other or holds the same rows.
const START_BYTES: u64 = 64 * 1024;

/// The files that hold a transcript's rows.
enum Source {
    /// One plain file, the packed one beside it (if any) an older copy of its start.
    Plain(PathBuf),
    /// One packed file: nothing plain is there, or no more than the packed one's own start.
    Packed(PathBuf),
    /// The packed older rows, then the plain newer ones: a session that went on after it was packed appends to its plain
    /// name, which begins a new file.
    Joined(PathBuf, PathBuf),
}

/// What a plain file is to the packed one beside it.
enum Beside {
    /// All of the transcript, the packed one an older copy of its start.
    Whole,
    /// An unfinished copy of the packed one: so many of its first bytes, and nothing else.
    Short(u64),
    /// The rows that came after the packed ones, or no row yet.
    Newer,
}

/// Judge `plain` by the packed file, and leave it at its start. Past [`START_BYTES`] it is read on only when it is shorter
/// than the packed one's header says that one is; a header that does not say, or a first frame of several, leaves it whole.
fn beside(plain: &mut File, packed: &Path) -> std::io::Result<Beside> {
    plain.seek(SeekFrom::Start(0))?;
    let mut newer = Vec::new();
    plain.by_ref().take(START_BYTES).read_to_end(&mut newer)?;
    let mut unpack = Unpack::open(packed)?;
    let stated = unpack.stated();
    let mut older = Vec::new();
    unpack.by_ref().take(START_BYTES).read_to_end(&mut older)?;
    let shared = newer.len().min(older.len());
    let held = if newer.is_empty() || newer[..shared] != older[..shared] {
        Beside::Newer
    } else if newer.len() < older.len() {
        Beside::Short(newer.len() as u64)
    } else if plain.metadata()?.len() < stated {
        agree(plain, &mut unpack)?.map_or(Beside::Whole, |more| Beside::Short(newer.len() as u64 + more))
    } else {
        Beside::Whole
    };
    plain.seek(SeekFrom::Start(0))?;
    Ok(held)
}

/// How many bytes `part` still holds, when `whole` goes on with the same ones; None when it does not.
fn agree(part: &mut impl Read, whole: &mut impl Read) -> std::io::Result<Option<u64>> {
    let (mut here, mut there, mut same) = (Vec::new(), Vec::new(), 0);
    loop {
        here.clear();
        there.clear();
        let n = part.by_ref().take(START_BYTES).read_to_end(&mut here)? as u64;
        if n == 0 {
            return Ok(Some(same));
        }
        whole.by_ref().take(n).read_to_end(&mut there)?;
        if here != there {
            return Ok(None);
        }
        same += n;
    }
}

impl Source {
    fn of(path: &Path) -> std::io::Result<Self> {
        let plain = plain_name(path);
        let packed = packed_name(&plain);
        let is_file = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file());
        let gone = std::fs::symlink_metadata(&plain).is_err_and(|e| e.kind() == ErrorKind::NotFound);
        if !is_packed(&packed) || !is_file(&packed) {
            return Ok(Self::Plain(if gone { path.to_path_buf() } else { plain }));
        }
        if gone {
            return Ok(Self::Packed(packed));
        }
        if !is_file(&plain) {
            return Ok(Self::Plain(plain));
        }
        Ok(match beside(&mut open_regular(&plain)?, &packed)? {
            Beside::Newer => Self::Joined(packed, plain),
            Beside::Short(_) => Self::Packed(packed),
            Beside::Whole => Self::Plain(plain),
        })
    }

    fn reader(&self) -> std::io::Result<Box<dyn Read>> {
        Ok(match self {
            Self::Plain(plain) => Box::new(open_regular(plain)?),
            Self::Packed(packed) => Box::new(Unpack::open(packed)?),
            Self::Joined(packed, plain) => {
                let mut older = Unpack::open(packed)?;
                older.end_row = true;
                Box::new(older.chain(open_regular(plain)?))
            }
        })
    }
}

fn open_regular(path: &Path) -> std::io::Result<File> {
    let file = crate::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)?;
    if !file.metadata()?.is_file() {
        return Err(Error::new(ErrorKind::InvalidInput, "transcript is not a regular file"));
    }
    Ok(file)
}

/// The plain bytes of a transcript, in a file with no name.
fn unpacked(source: &Source) -> std::io::Result<File> {
    let (Source::Plain(beside) | Source::Packed(beside) | Source::Joined(beside, _)) = source;
    let mut file = nameless(beside)?;
    std::io::copy(&mut source.reader()?, &mut file)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

/// A scratch file with no name, on the disk that holds `beside`: the temp folder is memory on many hosts, and a transcript
/// can be a gigabyte. The temp folder serves where that disk makes no such file.
// writes: fleet's own
fn nameless(beside: &Path) -> std::io::Result<File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).mode(0o600);
    #[cfg(target_os = "linux")]
    if let Some(file) = beside.parent().and_then(|dir| opts.clone().custom_flags(libc::O_TMPFILE).open(dir).ok()) {
        return Ok(file);
    }
    let scratch = std::env::temp_dir().join(format!("fleet-transcript-{}-{}", std::process::id(), next_scratch()));
    let file = opts.create_new(true).open(&scratch)?;
    std::fs::remove_file(&scratch)?;
    Ok(file)
}

fn named(path: &Path, why: &dyn std::fmt::Display) -> Error {
    Error::new(ErrorKind::InvalidData, format!("{}: {why}", path.display()))
}

/// A packed transcript's plain bytes in order: every zstd frame the file holds, one after the other. A file that ends
/// inside a frame, or holds anything else, is an error where the bytes stop.
struct Unpack {
    path: PathBuf,
    frame: Option<StreamingDecoder<BufReader<File>, FrameDecoder>>,
    /// The last byte read.
    last: u8,
    /// Newer rows follow: a last row that was cut before its newline is given one, or the first newer row would be lost in it.
    end_row: bool,
}

impl Unpack {
    fn open(path: &Path) -> std::io::Result<Self> {
        let mut unpack = Unpack { path: path.to_path_buf(), frame: None, last: b'\n', end_row: false };
        unpack.next(BufReader::new(open_regular(path)?))?;
        Ok(unpack)
    }

    /// How many plain bytes the header of the frame at hand says it holds; 0 when it does not say.
    fn stated(&self) -> u64 {
        self.frame.as_ref().map_or(0, |frame| frame.decoder.content_size())
    }

    fn next(&mut self, source: BufReader<File>) -> std::io::Result<()> {
        self.frame = Some(StreamingDecoder::new(source).map_err(|e| self.damaged(&e))?);
        Ok(())
    }

    fn damaged(&self, why: &dyn std::fmt::Display) -> Error {
        named(&self.path, &format!("its zstd bytes do not decode ({why})"))
    }
}

impl Read for Unpack {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while let Some(mut frame) = self.frame.take() {
            let n = frame.read(buf).map_err(|e| self.damaged(&e))?;
            if n > 0 || buf.is_empty() {
                self.last = if n > 0 { buf[n - 1] } else { self.last };
                self.frame = Some(frame);
                return Ok(n);
            }
            let mut rest = frame.into_inner();
            if !rest.fill_buf()?.is_empty() {
                self.next(rest)?;
            }
        }
        if self.end_row && self.last != b'\n' && !buf.is_empty() {
            (buf[0], self.last) = (b'\n', b'\n');
            return Ok(1);
        }
        Ok(0)
    }
}

#[cfg(any(test, feature = "test-support"))]
#[path = "../tests/support/test_transcript.rs"]
#[doc(hidden)]
mod test_transcript;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use test_transcript::{packed_test_session, stored_frame};

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;

    /// A packed transcript is found, tailed, headed and judged as the plain file it was, whichever name is asked; once its
    /// plain file is back that one is read; cut, foreign and joined frames answer an error, an error and every byte.
    #[test]
    fn a_packed_transcript_answers_as_its_plain_file() {
        let session = packed_test_session();
        let home = std::env::temp_dir().join(format!("fleet-transcript-packed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let folder = home.join("projects/-w");
        std::fs::create_dir_all(&folder).unwrap();
        let (root, plain) = (home.to_str().unwrap(), folder.join("s-1.jsonl"));
        let packed = folder.join("s-1.jsonl.zst");
        std::fs::write(&packed, session).unwrap();

        assert_eq!(newest_transcript(root, "s-1"), Some(packed.clone()));
        assert_eq!(served_model(root, "s-1", 4096).as_deref(), Some("claude-test-1"));
        let (whole, cut) = tail(&packed, u64::MAX).unwrap();
        assert!(!cut && whole.len() == 251_194 && whole.ends_with(b"}\n"));
        for name in [&packed, &plain] {
            assert_eq!(tail(name, 100).unwrap(), (whole[whole.len() - 100..].to_vec(), true));
            assert_eq!(head(name, 100).unwrap(), whole[..100]);
            assert_eq!(open(name).unwrap().metadata().unwrap().len(), whole.len() as u64);
        }

        assert_eq!(restore(root, "s-1").unwrap(), Some(plain.clone()));
        assert_eq!(std::fs::read(&plain).unwrap(), whole);
        assert_eq!((restore(root, "s-1").unwrap(), newest_transcript(root, "s-1")), (None, Some(plain.clone())), "a plain file is never written over");
        assert_eq!(restore(root, "s-2").unwrap(), None);

        std::fs::write(&packed, [session, session].concat()).unwrap();
        std::fs::remove_file(&plain).unwrap();
        assert_eq!(tail(&packed, u64::MAX).unwrap().0, [&whole[..], &whole[..]].concat());
        for (what, bytes) in [("cut", &session[..session.len() - 40]), ("foreign", &b"{}\n"[..]), ("empty", &b""[..]), ("a tail that is no frame", &[session, b"{}\n{}\n"].concat()[..])] {
            std::fs::write(&packed, bytes).unwrap();
            let why = tail(&packed, 100).unwrap_err().to_string();
            assert!(why.contains("zstd") && why.contains(packed.to_str().unwrap()), "{what}: {why}");
            assert!(restore(root, "s-1").is_err() && !plain.exists(), "{what}");
            assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1, "{what}: a scratch file is left");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The other packed bytes here are made by the library that reads them. These the real program made (`zstd` 1.5.7,
    /// `zstd --no-check -19`, of the line below three times): a reader takes what a cleaner's zstd writes.
    #[test]
    fn a_frame_the_zstd_program_made_reads_as_its_text() {
        const MADE: &str = "28b52ffd600b00bd0100b2820910c0b70100b246bb2c8b145c55c110726ea0c6b3547e59bccd2da11ba8c4498d4fcbf0d7ba0c0400cec5049c0b68122a2c7132c7";
        let bytes: Vec<u8> = (0..MADE.len()).step_by(2).map(|i| u8::from_str_radix(&MADE[i..i + 2], 16).unwrap()).collect();
        let line = "the hinge was oiled, and the hinge was oiled again, and the hinge was oiled a third time\n";
        let packed = std::env::temp_dir().join(format!("fleet-transcript-program-{}.jsonl.zst", std::process::id()));
        std::fs::write(&packed, &bytes).unwrap();
        let read = tail(&packed, u64::MAX);
        std::fs::remove_file(&packed).unwrap();
        assert_eq!(read.unwrap(), (line.repeat(3).into_bytes(), false));
    }

    /// A session that went on after it was packed has its newer rows alone in a fresh plain file. Every reader answers the
    /// older rows and the newer ones, by either name, and a restore makes the plain file whole.
    #[test]
    fn a_plain_file_that_went_on_beside_its_packed_one_never_hides_the_older_rows() {
        let session = packed_test_session();
        let home = std::env::temp_dir().join(format!("fleet-transcript-joined-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let folder = home.join("projects/-w");
        std::fs::create_dir_all(&folder).unwrap();
        let (root, plain, packed) = (home.to_str().unwrap(), folder.join("s-1.jsonl"), folder.join("s-1.jsonl.zst"));
        std::fs::write(&packed, session).unwrap();
        #[cfg(target_os = "linux")]
        {
            let wrote = || std::fs::read_to_string("/proc/thread-self/io").unwrap().lines().find_map(|l| l.strip_prefix("wchar: ")?.parse::<u64>().ok()).unwrap();
            let before = wrote();
            assert_eq!(tail(&packed, 100).unwrap().0.len(), 100);
            assert_eq!(wrote() - before, 0, "a tail writes no copy: a scratch would be as large as the transcript");
        }
        let old = tail(&packed, u64::MAX).unwrap().0;
        let newer = b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"third order\"}}\n";
        std::fs::write(&plain, newer).unwrap();
        let whole = [&old[..], newer].concat();
        for name in [&plain, &packed] {
            let mut read = Vec::new();
            open(name).unwrap().read_to_end(&mut read).unwrap();
            assert!(read == whole, "{}: {} of {} bytes", name.display(), read.len(), whole.len());
            assert_eq!(tail(name, u64::MAX).unwrap(), (whole.clone(), false));
            assert_eq!(tail(name, 200).unwrap(), (whole[whole.len() - 200..].to_vec(), true));
            assert_eq!(head(name, 100).unwrap(), old[..100]);
        }
        assert_eq!(restore(root, "s-1").unwrap(), Some(plain.clone()));
        assert_eq!(std::fs::read(&plain).unwrap(), whole);
        // Whole now, and growing: the packed one is an older copy of its start, and the plain file alone is read.
        std::fs::write(&plain, [&whole[..], newer].concat()).unwrap();
        assert_eq!(open(&plain).unwrap().metadata().unwrap().len(), (whole.len() + newer.len()) as u64);
        assert_eq!(restore(root, "s-1").unwrap(), None);
        assert_eq!(std::fs::read(&packed).unwrap(), session);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A newly opened 0-byte plain file beside its packed twin must classify as Joined so a restore copies and drains
    /// anything appended to that open descriptor instead of renaming over it as Packed.
    #[test]
    fn empty_plain_file_beside_packed_classifies_as_joined_not_packed() {
        let session = packed_test_session();
        let home = std::env::temp_dir().join(format!("fleet-transcript-empty-plain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let folder = home.join("projects/-w");
        std::fs::create_dir_all(&folder).unwrap();
        let (plain, packed) = (folder.join("s-empty.jsonl"), folder.join("s-empty.jsonl.zst"));
        std::fs::write(&packed, session).unwrap();
        std::fs::write(&plain, b"").unwrap();
        assert!(
            matches!(Source::of(&plain).unwrap(), Source::Joined(..)),
            "0-byte plain file beside packed must classify as Joined so put_back drains writes to it"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// `bytes` as one zstd frame of stored blocks, its header stating their length as the zstd program's does for a file.
    fn stated_frame(bytes: &[u8]) -> Vec<u8> {
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0x80, 0x38];
        frame.extend(u32::try_from(bytes.len()).unwrap().to_le_bytes());
        let blocks: Vec<&[u8]> = bytes.chunks(100_000).collect();
        for (i, block) in blocks.iter().enumerate() {
            let head = u32::try_from(block.len()).unwrap() << 3 | u32::from(i + 1 == blocks.len());
            frame.extend(&head.to_le_bytes()[..3]);
            frame.extend(*block);
        }
        frame
    }

    fn rows(count: usize) -> Vec<u8> {
        (0..count).map(|i| format!("{{\"row\":{i},\"pad\":\"{}\"}}\n", "x".repeat(80))).collect::<String>().into_bytes()
    }

    fn project(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let home = std::env::temp_dir().join(format!("fleet-transcript-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let folder = home.join("projects/-w");
        std::fs::create_dir_all(&folder).unwrap();
        (home, folder.join("s-1.jsonl"), folder.join("s-1.jsonl.zst"))
    }

    /// A session killed while it wrote leaves a last row with no newline. The first row after the packing is a row of its
    /// own in every reading and after a restore, never the end of the torn one, where no reader would find its words.
    #[test]
    fn a_torn_last_packed_row_never_takes_the_first_newer_row_with_it() {
        let (home, plain, packed) = project("torn");
        let (torn, newer) = (b"{\"row\":1}\n{\"row\":2,\"te", b"{\"row\":3}\n");
        std::fs::write(&packed, stated_frame(torn)).unwrap();
        std::fs::write(&plain, newer).unwrap();
        let whole = [&torn[..], b"\n", newer].concat();
        for name in [&plain, &packed] {
            assert_eq!(tail(name, u64::MAX).unwrap().0, whole);
            let mut read = Vec::new();
            open(name).unwrap().read_to_end(&mut read).unwrap();
            assert_eq!(read, whole);
        }
        assert_eq!(restore(home.to_str().unwrap(), "s-1").unwrap(), Some(plain.clone()));
        assert_eq!(std::fs::read(&plain).unwrap(), whole);
        assert_eq!(restore(home.to_str().unwrap(), "s-1").unwrap(), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// An unfinished plain copy of a packed transcript, however long, hides none of its later rows: not from a short tail,
    /// not from a whole read, and a restore finishes it. A plain file that went another way after its start is left alone.
    #[test]
    fn an_unfinished_plain_copy_never_hides_the_packed_rows_after_it() {
        let (home, plain, packed) = project("short");
        let whole = rows(4000);
        std::fs::write(&packed, stated_frame(&whole)).unwrap();
        for copied in [10_000, 200_000] {
            std::fs::write(&plain, &whole[..copied]).unwrap();
            assert!(partly_packed(&plain), "{copied}");
            for name in [&plain, &packed] {
                assert_eq!(tail(name, 100).unwrap(), (whole[whole.len() - 100..].to_vec(), true), "{copied}");
                assert_eq!(open(name).unwrap().metadata().unwrap().len(), whole.len() as u64, "{copied}");
            }
            assert_eq!(restore(home.to_str().unwrap(), "s-1").unwrap(), Some(plain.clone()), "{copied}");
            assert!(std::fs::read(&plain).unwrap() == whole, "{copied}");
        }
        let other = [&whole[..200_000], b"\n{\"row\":\"another\"}\n"].concat();
        std::fs::write(&plain, &other).unwrap();
        assert_eq!(tail(&plain, 100).unwrap().0, other[other.len() - 100..]);
        assert_eq!(restore(home.to_str().unwrap(), "s-1").unwrap(), None);
        assert!(std::fs::read(&plain).unwrap() == other);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Whatever the plain file held when a restore began (nothing, the packed one's own first rows, newer rows), a row its
    /// session appends while the whole is being made is in the restored file.
    #[test]
    fn a_row_appended_during_a_restore_is_never_lost() {
        let (home, plain, packed) = project("append");
        let whole = rows(200_000);
        std::fs::write(&packed, stated_frame(&whole)).unwrap();
        let folder = plain.parent().unwrap().to_path_buf();
        let restoring = |folder: &Path| std::fs::read_dir(folder).unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains(".restoring-"));
        let first_row = whole.iter().position(|b| *b == b'\n').unwrap() + 1;
        let newer = b"{\"row\":\"newer\"}\n";
        let said = b"{\"row\":\"said meanwhile\"}\n";
        for (what, begun) in [("empty", &b""[..]), ("the packed one's first row", &whole[..first_row]), ("a newer row", &newer[..])] {
            let landed = (0..50).any(|_| {
                std::fs::write(&plain, begun).unwrap();
                let resume = std::thread::spawn({
                    let root = home.to_str().unwrap().to_owned();
                    move || restore(&root, "s-1").unwrap()
                });
                // busy-loop-allow: the row must be written in the moment the restore still has its scratch; a rest misses it
                while !restoring(&folder) && !resume.is_finished() {
                    std::thread::yield_now();
                }
                File::options().append(true).open(&plain).unwrap().write_all(said).unwrap();
                // Its scratch still has its own name: the row went to the old file, before the whole one took its place.
                let before = restoring(&folder);
                assert_eq!(resume.join().unwrap(), Some(plain.clone()), "{what}");
                let mut want = whole.clone();
                if what == "a newer row" {
                    want.extend(newer);
                }
                want.extend(said);
                assert!(!before || std::fs::read(&plain).unwrap() == want, "{what}: the row said during the restore is not at the end");
                before
            });
            assert!(landed, "{what}: no row was appended during a restore");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A resumed session finds its sub-agents by their plain names too, a workflow run's among them.
    #[test]
    fn a_restore_brings_the_packed_sub_agents_back() {
        let session = packed_test_session();
        let home = std::env::temp_dir().join(format!("fleet-transcript-agents-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let folder = home.join("projects/-w");
        let run = folder.join("s-1/subagents/workflows/wf_1");
        std::fs::create_dir_all(&run).unwrap();
        let agents = [folder.join("s-1/subagents/agent-a.jsonl"), run.join("agent-b.jsonl")];
        let root = home.to_str().unwrap();
        for main in ["s-1.jsonl.zst", "s-1.jsonl"] {
            let _ = std::fs::remove_file(folder.join("s-1.jsonl"));
            let bytes = if main.ends_with(".zst") { session } else { b"{}\n" };
            std::fs::write(folder.join(main), bytes).unwrap();
            for agent in &agents {
                let _ = std::fs::remove_file(agent);
                std::fs::write(packed_name(agent), session).unwrap();
            }
            restore(root, "s-1").unwrap();
            for agent in &agents {
                assert_eq!(std::fs::metadata(agent).unwrap().len(), 251_194, "{main}: {}", agent.display());
                assert!(packed_name(agent).exists(), "the packed one stays");
            }
            std::fs::remove_file(folder.join("s-1.jsonl.zst")).unwrap_or(());
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A cleaner removes a plain file under its project folder's flock. A restore waits for it and puts the file back, and
    /// one that found it whole changes its ctime, which the cleaner compares: whichever comes first, the session resumes.
    #[test]
    fn a_restore_and_a_cleaner_never_pass_each_other() {
        let session = packed_test_session();
        let home = std::env::temp_dir().join(format!("fleet-transcript-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let folder = home.join("projects/-w");
        std::fs::create_dir_all(folder.join("s-1/subagents")).unwrap();
        let (root, plain) = (home.to_str().unwrap().to_owned(), folder.join("s-1.jsonl"));
        std::fs::write(folder.join("s-1.jsonl.zst"), session).unwrap();
        std::fs::write(&plain, tail(&plain, u64::MAX).unwrap().0).unwrap();

        let held = File::open(&folder).unwrap();
        held.lock().unwrap();
        let resume = std::thread::spawn({
            let root = root.clone();
            move || restore(&root, "s-1").unwrap()
        });
        let inode = format!(":{} ", std::fs::metadata(&folder).unwrap().ino());
        let waits = || std::fs::read_to_string("/proc/locks").unwrap().lines().any(|l| l.contains("-> FLOCK") && l.contains(&inode));
        crate::testwait::until("the restore waits for the folder's lock", || resume.is_finished() || waits());
        assert!(!resume.is_finished(), "a restore went ahead while a cleaner held the project");
        std::fs::remove_file(&plain).unwrap();
        held.unlock().unwrap();
        assert_eq!(resume.join().unwrap(), Some(plain.clone()));
        assert_eq!(std::fs::metadata(&plain).unwrap().len(), 251_194);

        let agent = folder.join("s-1/subagents/agent-a.jsonl");
        std::fs::write(&agent, b"{}\n").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(20 * 86400);
        let stamps = || [&plain, &agent].map(|path| {
            let meta = std::fs::metadata(path).unwrap();
            ((meta.ctime(), meta.ctime_nsec()), meta.modified().unwrap(), meta.mode())
        });
        for path in [&plain, &agent] {
            File::options().write(true).open(path).unwrap().set_modified(old).unwrap();
        }
        let before = stamps();
        let tick = home.join("tick");
        while std::fs::write(&tick, b"").is_ok_and(|()| std::fs::metadata(&tick).unwrap().ctime_nsec() == before[1].0.1) {}
        assert_eq!(restore(&root, "s-1").unwrap(), None);
        for (was, now) in before.iter().zip(stamps()) {
            assert!(now.0 > was.0, "a cleaner cannot tell that the session was resumed");
            assert_eq!((now.1, now.2), (was.1, was.2));
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// danger: lost-data: a stale packed transcript tail cache would hide newly appended plain rows or rewritten .zst content, while missing cache hits re-decompress multi-hundred-MB .zst transcripts per call.
    #[test]
    fn packed_tail_and_length_caches_unchanged_zst_and_invalidates_on_change() {
        let (home, plain, packed) = project("packed-cache");
        let whole = rows(50_000);
        assert!(whole.len() > 4 * 1024 * 1024);
        std::fs::write(&packed, stated_frame(&whole)).unwrap();

        let (t1, len1) = tail_and_length(&packed, 262_144).unwrap();
        assert_eq!(len1, whole.len() as u64);
        assert_eq!(t1, &whole[whole.len() - 262_144..]);

        #[cfg(target_os = "linux")]
        {
            let rchar = || {
                std::fs::read_to_string("/proc/thread-self/io")
                    .unwrap()
                    .lines()
                    .find_map(|l| l.strip_prefix("rchar: ")?.parse::<u64>().ok())
                    .unwrap()
            };
            let before = rchar();
            let (t2, len2) = tail_and_length(&packed, 262_144).unwrap();
            let (t3, cut3) = tail(&plain, 262_144).unwrap();
            let (t4, len4) = tail_and_length(&packed, 1 << 20).unwrap();
            let delta = rchar().saturating_sub(before);
            assert_eq!((t2, len2), (t1.clone(), len1));
            assert_eq!((t3, cut3), (t1, true));
            assert_eq!(len4, len1);
            assert_eq!(t4, &whole[whole.len() - (1 << 20)..]);
            assert!(
                delta < 16_384,
                "warm packed tail reads (256 KiB, plain alias, 1 MiB OBSERVED_TAIL) must not re-decompress the .zst; read {delta} B"
            );
        }

        let newer = b"{\"row\":\"joined-after-cache\"}\n";
        std::fs::write(&plain, newer).unwrap();
        let (tj, lenj) = tail_and_length(&packed, 256).unwrap();
        assert_eq!(lenj, whole.len() as u64 + newer.len() as u64);
        assert!(tj.ends_with(newer), "plain twin appended beside cached .zst must invalidate");

        std::fs::remove_file(&plain).unwrap();
        let smaller = rows(20);
        std::fs::write(&packed, stated_frame(&smaller)).unwrap();
        let (ts, lens) = tail_and_length(&packed, 262_144).unwrap();
        assert_eq!(lens, smaller.len() as u64);
        assert_eq!(ts, smaller);
        let _ = std::fs::remove_dir_all(&home);
    }

}
