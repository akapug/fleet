
use crate::error::{ChatError, Result};
use crate::read::{list_room_names, read_room_all, CheckedRead};
use crate::settings::Settings;
use crate::statkey::{self, Lru, Stamp};
use fleetd_infra::duty::CliAnswer;
use crate::store::{
    atomic_write, blake2b_hex, canonical_json_bytes, dm_room, dsan, now_ts, slug, today_utc_date, ChatStore, DM_PREFIX,
    ROWHOME_FAMILY,
};
use crate::types::{ChatRow, FlushMark, FlushReport, RestoreReport, RetentionReport};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Maximum settled clean room entries kept by [`FLUSH_CLEAN`] so repeated `log_flush` ticks skip
/// unchanged rooms with 0 room bytes read.
const FLUSH_CLEAN_MAX: usize = 4096;

/// Settled clean-flush entry: remembers both the settled stat stamp (for 0-byte skip on unchanged rooms)
/// and the last clean newline-terminated row span + end offset on `(dev, ino)` so an appended room can
/// verify its tail fingerprint and flush only the newly appended bytes instead of re-reading from byte 0.
#[derive(Clone)]
struct CleanRoom {
    settled_stamp: Option<Stamp>,
    dev_ino: (u64, u64),
    mark: FlushMark,
    tail_span: Option<(u64, u64)>,
    end_offset: u64,
}

/// Settled clean-flush cache: `room_path -> CleanRoom` recorded only after
/// the room read clean (zero torn/undecodable rows) and its flush mark persisted on disk.
static FLUSH_CLEAN: OnceLock<Mutex<Lru<PathBuf, CleanRoom>>> = OnceLock::new();

fn flush_clean() -> &'static Mutex<Lru<PathBuf, CleanRoom>> {
    FLUSH_CLEAN.get_or_init(Default::default)
}

/// Byte `(start, len)` span of a newline-terminated row in a room file.
type RowSpan = (u64, u64);
/// Device + inode pair identifying one underlying room file.
type DevIno = (u64, u64);

struct CheckedWithTail {
    checked: CheckedRead,
    tail_span: Option<RowSpan>,
    end_offset: u64,
    dev_ino: Option<DevIno>,
}

struct IncrementalFlushRead {
    appended: Vec<ChatRow>,
    tail_span: Option<RowSpan>,
    end_offset: u64,
    dev_ino: DevIno,
}

/// Read lines of `file` starting at `start_offset` with strict UTF-8 and torn-line accounting,
/// tracking the last valid row's `(at, len)` when newline-terminated and the final byte offset read.
fn read_checked_lines(
    file: &fs::File,
    start_offset: u64,
) -> Result<(CheckedRead, Option<RowSpan>, u64)> {
    let mut out = CheckedRead::default();
    let mut last_row_span: Option<(u64, u64)> = None;
    let mut reader = fleetd_infra::lines::Lines::from_offset(file.try_clone()?, start_offset)?;
    while let Some(line) = reader.next_line()? {
        let long = if line.over_long {
            match fleetd_infra::lines::read_span(file, line.at, line.len) {
                Ok(bytes) => Some(bytes),
                Err(_) => {
                    out.torn_lines += 1;
                    continue;
                }
            }
        } else {
            None
        };
        let raw = long
            .as_deref()
            .map_or(line.bytes(), |b| b.strip_suffix(b"\n").unwrap_or(b));
        if raw.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        match std::str::from_utf8(raw) {
            Err(_) => out.undecodable_lines += 1,
            Ok(text) => match serde_json::from_str::<ChatRow>(text) {
                Ok(row) => {
                    out.rows.push(row);
                    last_row_span = line.terminated.then_some((line.at, line.len));
                }
                Err(_) => out.torn_lines += 1,
            },
        }
    }
    Ok((out, last_row_span, reader.offset()))
}

/// Strictly read all valid rows from one pinned room file, returning `CheckedWithTail`.
/// Its own line pass, not [`crate::read::read_checked_path_typed`]: the flush needs the last
/// newline-terminated row's span, the offset past every byte read (an unterminated tail included)
/// and the file's dev/ino from the same open — none of which `CheckedRead` carries.
fn read_checked_with_tail(path: &Path) -> Result<CheckedWithTail> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let file = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CheckedWithTail {
                checked: CheckedRead::default(),
                tail_span: None,
                end_offset: 0,
                dev_ino: None,
            });
        }
        Err(e) => return Err(ChatError::Io(e)),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(ChatError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        )));
    }
    let dev_ino = (meta.dev(), meta.ino());
    let (checked, tail_span, end_offset) = read_checked_lines(&file, 0)?;
    Ok(CheckedWithTail {
        checked,
        tail_span,
        end_offset,
        dev_ino: Some(dev_ino),
    })
}

/// Attempt O(delta) incremental flush read for a room whose inode matches `cached`, whose size is
/// `>= cached.end_offset`, whose on-disk flush mark matches `cached.mark`, and whose cached tail row
/// still hashes to `cached.mark.tail` (proving no in-place rewrite occurred before `cached.end_offset`).
/// Returns `None` on any mismatch, shrink, or torn/undecodable appended line so the caller falls back
/// to a full `read_checked_with_tail` preserving exact quarantine and rotation-gap behavior.
fn try_incremental_read(
    path: &Path,
    cached: &CleanRoom,
    cur_mark: &FlushMark,
) -> Result<Option<IncrementalFlushRead>> {
    if cur_mark != &cached.mark {
        return Ok(None);
    }
    let Some((tail_at, tail_len)) = cached.tail_span else {
        return Ok(None);
    };
    if tail_at.checked_add(tail_len).is_none_or(|end| end > cached.end_offset) {
        return Ok(None);
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    let file = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ChatError::Io(e)),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(ChatError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        )));
    }
    if (meta.dev(), meta.ino()) != cached.dev_ino || meta.len() < cached.end_offset {
        return Ok(None);
    }
    // Verify the cached tail row at [tail_at..tail_at+tail_len) is still intact and newline-terminated.
    let tail_bytes = fleetd_infra::lines::read_span(&file, tail_at, tail_len)?;
    if !tail_bytes.ends_with(b"\n") {
        return Ok(None);
    }
    let Ok(tail_text) = std::str::from_utf8(&tail_bytes[..tail_bytes.len() - 1]) else {
        return Ok(None);
    };
    let Ok(tail_row) = serde_json::from_str::<ChatRow>(tail_text) else {
        return Ok(None);
    };
    let tail_fp = row_fingerprint(&tail_row)?;
    if cur_mark.tail.as_deref() != Some(tail_fp.as_str()) {
        return Ok(None);
    }
    if meta.len() == cached.end_offset {
        return Ok(Some(IncrementalFlushRead {
            appended: Vec::new(),
            tail_span: cached.tail_span,
            end_offset: cached.end_offset,
            dev_ino: cached.dev_ino,
        }));
    }
    let (checked, new_tail_span, new_end_offset) = read_checked_lines(&file, cached.end_offset)?;
    if checked.undecodable_lines > 0 || checked.torn_lines > 0 {
        return Ok(None);
    }
    let final_tail = if checked.rows.is_empty() {
        cached.tail_span
    } else {
        new_tail_span
    };
    Ok(Some(IncrementalFlushRead {
        appended: checked.rows,
        tail_span: final_tail,
        end_offset: new_end_offset,
        dev_ino: cached.dev_ino,
    }))
}

pub const JFRAME_HEAD: &str = "\x1e journal-frame 2";
pub const JEND: &str = "\x1e end ";
pub const JCONT: &str = "\t";
pub const JGAP_NOTE: &str =
    "rotation gap — some rows were dropped before this flush; re-logging the surviving room";
pub const FLUSH_MARKS_FILE: &str = ".chat-flush.json";
/// In a room's flush mark: the delivery key of the last row above its newest restore marker. The marker itself is in no journal, so
/// this is what tells the next restore where that marker stood.
const RESTORED_TO: &str = "restored_to";

pub fn jrec_digest(record_bytes: &[u8]) -> String {
    blake2b_hex(record_bytes, 8)
}

/// Compute the close marker line `\x1e end <16-hex>` for `record_text`.
pub fn jrec_close(record_text: &str) -> String {
    format!("{JEND}{}", jrec_digest(record_text.as_bytes()))
}

/// Wrap `record_text` with its `\x1e end <blake2b8>` close marker.
pub fn framed_record(record_text: &str) -> String {
    format!("{record_text}\n{}", jrec_close(record_text))
}

/// Compute 16-hex BLAKE2b-8 fingerprint of a `ChatRow` for `.chat-flush.json` `tail`.
pub fn row_fingerprint(row: &ChatRow) -> Result<String> {
    let val = serde_json::to_value(row)?;
    let canon = canonical_json_bytes(&val)?;
    Ok(blake2b_hex(&canon, 8))
}

fn is_rfc3339_header_prefix(s: &str) -> bool {
    // Matches `YYYY-MM-DDTHH:MM:SSZ [room] ...`
    let b = s.as_bytes();
    if b.len() < 24 {
        return false;
    }
    b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b'Z'
        && b[20] == b' '
        && b[21] == b'['
        && s[22..].contains("] ")
}

/// A row stamp `YYYY-MM-DDTHH:MM:SSZ`, which compares as text in time order.
fn is_rfc3339_ts(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 20 && b[4] == b'-' && b[7] == b'-' && b[10] == b'T' && b[13] == b':' && b[16] == b':' && b[19] == b'Z'
}

pub(crate) fn is_jend_line(s: &str) -> Option<&str> {
    let rest = s.strip_prefix(JEND)?;
    if rest.len() == 16
        && rest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Some(rest)
    } else {
        None
    }
}

pub(crate) fn is_gap_line(s: &str) -> bool {
    s.starts_with("# ") && s.contains(JGAP_NOTE)
}

/// True when a body line would look like a record header, gap note, or framing marker
/// and therefore must be `JCONT` (`\t`) prefixed in the journal.
pub fn header_shaped(line: &str) -> bool {
    let bare = line.trim_start_matches('\t');
    is_rfc3339_header_prefix(bare)
        || is_gap_line(bare)
        || bare == JFRAME_HEAD
        || is_jend_line(bare).is_some()
}

/// Format one `ChatRow` as a journal record (without its close marker).
/// Rows carrying signature material append ` {row:<canonical-json>}` so `restore_journal`
/// puts them back byte-identically with intact `ksig`.
pub fn row_line(row: &ChatRow, room: &str) -> Result<String> {
    let head = if let Some(ref react) = row.react {
        let verb = if row.un.unwrap_or(false) {
            "un-reacted"
        } else {
            "reacted"
        };
        format!(
            "{} {verb} {react} -> {}@{}",
            dsan(&row.from),
            dsan(row.tfrom.as_deref().unwrap_or("?")),
            row.tts.as_deref().unwrap_or("?")
        )
    } else {
        let ref_str = if row.is_reply() {
            format!(
                " ↳{}@{}",
                dsan(row.rfrom.as_deref().unwrap_or("?")),
                row.rts
                    .as_deref()
                    .or(row.reply_to.as_deref())
                    .unwrap_or("?")
            )
        } else {
            String::new()
        };
        format!(
            "{}{ref_str}: {}",
            dsan(&row.from),
            row.text.as_deref().unwrap_or("")
        )
    };

    let mut body_lines: Vec<String> = head.split('\n').map(String::from).collect();
    let val = serde_json::to_value(row)?;
    if val.as_object().is_some_and(|o| o.keys().all(|k| matches!(k.as_str(), "ts" | "from" | "id" | "text" | "to"))) {
        if let (Some(id), Some(last)) = (row.id.as_deref().filter(|id| fleetd_infra::crypto::is_lower_hex(id, 12)), body_lines.last_mut()) {
            last.push_str(&format!(" {{event-id:{id}}}"));
        }
    } else {
        let canon = String::from_utf8(canonical_json_bytes(&val)?)
            .map_err(|e| ChatError::FlushFault(format!("non-utf8 canonical row: {e}")))?;
        if let Some(last) = body_lines.last_mut() {
            last.push_str(" {row:");
            last.push_str(&canon);
            last.push('}');
        }
    }

    let mut rendered = Vec::with_capacity(body_lines.len());
    rendered.push(format!("{} [{}] {}", row.ts, room, body_lines[0]));
    for ln in &body_lines[1..] {
        if header_shaped(ln) {
            rendered.push(format!("{JCONT}{ln}"));
        } else {
            rendered.push(ln.clone());
        }
    }
    Ok(rendered.join("\n"))
}

fn marks_path(store: &ChatStore) -> PathBuf {
    store.journal_dir().join(FLUSH_MARKS_FILE)
}

/// The stamp before which a room may no longer hold a row: `chat.room_window_s` back from `now`, once a flush has marked rows as journaled (only those are cut).
pub(crate) fn dropped_before(store: &ChatStore, _settings: &Settings, now: i64) -> Option<i64> {
    let window = store.room_window_s as i64;
    (window > 0 && marks_path(store).exists()).then(|| now - window)
}

pub fn load_flush_marks(store: &ChatStore) -> Result<BTreeMap<String, FlushMark>> {
    let path = marks_path(store);
    let bytes = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(ChatError::FlushFault(format!("marks unreadable: {e}"))),
    };
    serde_json::from_slice(&bytes)
        .map_err(|e| ChatError::FlushFault(format!("marks malformed: {e}")))
}

pub(crate) fn save_flush_marks(store: &ChatStore, marks: &BTreeMap<String, FlushMark>) -> Result<()> {
    fs::create_dir_all(store.journal_dir())?;
    atomic_write(&marks_path(store), &serde_json::to_vec(marks)?)
}

/// Parsed room contents with exact byte spans of valid JSONL rows and any torn/undecodable lines.
pub(crate) struct ParsedRoom {
    pub(crate) rows: Vec<ChatRow>,
    pub(crate) row_spans: Vec<(u64, u64, bool)>,
    pub(crate) corrupt_spans: Vec<(u64, u64)>,
}

/// Parse `original_bytes` into valid `ChatRow`s with exact byte spans `(start, end, terminated)`
/// and any non-blank torn/undecodable line spans `(start, end)`.
pub(crate) fn parse_room_spans(original_bytes: &[u8]) -> ParsedRoom {
    let mut rows: Vec<ChatRow> = Vec::new();
    let mut row_spans: Vec<(u64, u64, bool)> = Vec::new();
    let mut corrupt_spans: Vec<(u64, u64)> = Vec::new();
    let mut offset: u64 = 0;
    for chunk in original_bytes.split_inclusive(|&b| b == b'\n') {
        let start = offset;
        let end = start + chunk.len() as u64;
        offset = end;
        let terminated = chunk.ends_with(b"\n");
        let raw = chunk.strip_suffix(b"\n").unwrap_or(chunk);
        if raw.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        match std::str::from_utf8(raw)
            .ok()
            .and_then(|text| serde_json::from_str::<ChatRow>(text).ok())
        {
            Some(row) => {
                rows.push(row);
                row_spans.push((start, end, terminated));
            }
            None => corrupt_spans.push((start, end)),
        }
    }
    ParsedRoom {
        rows,
        row_spans,
        corrupt_spans,
    }
}

/// Durable sidecar path on disk beside the journal (`<journal_dir>/torn/<slug>.torn`, or
/// `<journal_dir>/torn/dm/<rest>.torn` for `dm-*` lanes) where torn/undecodable lines removed by
/// retention are preserved whole across tmpfs reboots.
pub fn torn_path(store: &ChatStore, room: &str) -> PathBuf {
    let key = slug(room);
    let base = store.journal_dir().join("torn");
    if let Some(rest) = key.strip_prefix(DM_PREFIX) {
        base.join("dm").join(format!("{rest}.torn"))
    } else {
        base.join(format!("{key}.torn"))
    }
}

fn check_no_symlink_dir(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => Err(ChatError::FlushFault(format!(
            "torn quarantine directory must not be a symlink: {}",
            path.display()
        ))),
        Ok(m) if !m.file_type().is_dir() => Err(ChatError::FlushFault(format!(
            "torn quarantine directory is not a directory: {}",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Durably append each raw torn/undecodable line in `spans` whole to `torn_file` (mode `0o600`,
/// no symlink follow, fsynced + parent dir synced) BEFORE the trimmed room file is installed.
/// Idempotent across retries: lines already present in `torn_file` are not duplicated.
fn quarantine_torn_lines(
    store: &ChatStore,
    torn_file: &Path,
    original_bytes: &[u8],
    spans: &[(u64, u64)],
) -> Result<usize> {
    if spans.is_empty() {
        return Ok(0);
    }
    let torn_root = store.journal_dir().join("torn");
    check_no_symlink_dir(&torn_root)?;
    if let Some(parent) = torn_file.parent() {
        if parent != torn_root {
            check_no_symlink_dir(parent)?;
        }
        fs::create_dir_all(parent)?;
    }
    let existing = match fleetd_infra::fs::read_regular(torn_file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let mut existing_counts: std::collections::HashMap<&[u8], usize> = std::collections::HashMap::new();
    for line in existing.split_inclusive(|&b| b == b'\n') {
        if !line.is_empty() {
            *existing_counts.entry(line).or_insert(0) += 1;
        }
    }
    let mut payload = Vec::new();
    for &(start, end) in spans {
        let slice = &original_bytes[start as usize..end as usize];
        let mut owned;
        let normalized: &[u8] = if slice.ends_with(b"\n") {
            slice
        } else {
            owned = Vec::with_capacity(slice.len() + 1);
            owned.extend_from_slice(slice);
            owned.push(b'\n');
            &owned
        };
        if let Some(count) = existing_counts.get_mut(normalized).filter(|c| **c > 0) {
            *count -= 1;
            continue;
        }
        payload.extend_from_slice(normalized);
    }
    if !payload.is_empty() {
        let mut opts = OpenOptions::new();
        opts.create(true).append(true).mode(0o600);
        let mut fh = fleetd_infra::fs::open_no_follow(torn_file, &mut opts, false)?;
        if !fh.metadata()?.is_file() {
            return Err(ChatError::FlushFault(format!(
                "torn quarantine path is not a regular file: {}",
                torn_file.display()
            )));
        }
        fh.write_all(&payload)?;
        fh.sync_all()?;
        if let Some(parent) = torn_file.parent() {
            let _ = fleetd_infra::fs::sync_dir(parent);
        }
    }
    Ok(spans.len())
}

/// Rebase `.chat-flush.json` and update/seed `FLUSH_CLEAN` after a room cut installed `new` at `path`.
pub(crate) struct CutMarkRebase<'a> {
    pub(crate) resolved: &'a str,
    pub(crate) path: &'a Path,
    pub(crate) new: DevIno,
    pub(crate) kept: &'a [ChatRow],
    pub(crate) new_mark_n: usize,
    pub(crate) has_corrupt_tail: bool,
    pub(crate) mark_tail_span: Option<RowSpan>,
    pub(crate) mark_end_offset: u64,
}

pub(crate) fn rebase_flush_mark_after_cut(
    store: &ChatStore,
    marks: &mut BTreeMap<String, FlushMark>,
    cut: CutMarkRebase<'_>,
) -> Result<()> {
    let new_mark = if cut.new_mark_n > 0 {
        let new_tail = row_fingerprint(&cut.kept[cut.new_mark_n - 1])?;
        let fm = FlushMark {
            n: cut.new_mark_n,
            tail: Some(new_tail),
            extra: marks.get(cut.resolved).map(|m| m.extra.clone()).unwrap_or_default(),
        };
        marks.insert(cut.resolved.to_string(), fm.clone());
        Some(fm)
    } else {
        marks.remove(cut.resolved);
        None
    };
    if let Err(e) = save_flush_marks(store, marks) {
        flush_clean().lock().unwrap_or_else(|e| e.into_inner()).remove(cut.path);
        return Err(e);
    }
    if let (Some(fm), false, Some(tail_span)) = (new_mark, cut.has_corrupt_tail, cut.mark_tail_span) {
        let settled = (cut.new_mark_n == cut.kept.len())
            .then(|| settled_seed_stamp(statkey::settled(cut.path), cut.new, cut.mark_end_offset, true))
            .flatten();
        flush_clean().lock().unwrap_or_else(|e| e.into_inner()).insert(
            cut.path.to_path_buf(),
            CleanRoom {
                settled_stamp: settled,
                dev_ino: cut.new,
                mark: fm,
                tail_span: Some(tail_span),
                end_offset: cut.mark_end_offset,
            },
            FLUSH_CLEAN_MAX,
        );
    } else {
        flush_clean().lock().unwrap_or_else(|e| e.into_inner()).remove(cut.path);
    }
    Ok(())
}

fn valid_iso_date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    if !b[0..4].iter().chain(&b[5..7]).chain(&b[8..10]).all(u8::is_ascii_digit) {
        return false;
    }
    let month: u32 = s[5..7].parse().unwrap_or(0);
    let day: u32 = s[8..10].parse().unwrap_or(0);
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

fn flush_one_room(
    room: &str,
    rows: &[ChatRow],
    prev: Option<&FlushMark>,
    buffer: &mut String,
    rotation_gaps: &mut usize,
) -> Result<(usize, Option<FlushMark>)> {
    let start_idx = match prev {
        Some(m) if m.n > 0 && m.n <= rows.len() => {
            let tail_fp = row_fingerprint(&rows[m.n - 1])?;
            if m.tail.as_deref() == Some(tail_fp.as_str()) {
                m.n
            } else {
                *rotation_gaps += 1;
                buffer.push_str(&format!("# {} [{room}] {JGAP_NOTE}\n", now_ts()));
                0
            }
        }
        Some(m) if m.n > rows.len() => {
            *rotation_gaps += 1;
            buffer.push_str(&format!("# {} [{room}] {JGAP_NOTE}\n", now_ts()));
            0
        }
        _ => 0,
    };

    if start_idx >= rows.len() {
        return Ok((0, None));
    }
    let mut added = 0usize;
    for row in &rows[start_idx..] {
        let rec = row_line(row, room)?;
        buffer.push_str(&framed_record(&rec));
        buffer.push('\n');
        added += 1;
    }
    let Some(last) = rows.last() else {
        return Ok((0, None));
    };
    let last_fp = row_fingerprint(last)?;
    Ok((
        added,
        Some(FlushMark {
            n: rows.len(),
            tail: Some(last_fp),
            extra: prev.map(|m| m.extra.clone()).unwrap_or_default(),
        }),
    ))
}

/// Flush new rows from all rooms in `store.chat_dir` (only `room`'s when named: the other rooms are not read and
/// their marks do not advance) to `<journal_dir>/chat-<date>.log` using `\x1e journal-frame 2` +
/// `\x1e end <blake2b8>` framing, and update `.chat-flush.json`.
pub fn log_flush(store: &ChatStore, date_override: Option<&str>, room: Option<&str>) -> Result<FlushReport> {
    if let Some(d) = date_override {
        if !valid_iso_date(d) {
            return Err(ChatError::InvalidInput(format!(
                "log_flush date override must be YYYY-MM-DD, got {d:?}"
            )));
        }
    }
    let date = date_override
        .map(String::from)
        .unwrap_or_else(today_utc_date);
    let journal_file = store.journal_dir().join(format!("chat-{date}.log"));
    if let Some(why) = write_refusal(store) {
        return Ok(FlushReport {
            journal_file: journal_file.display().to_string(),
            rooms_flushed: 0,
            rows_flushed: 0,
            rotation_gaps: 0,
            isolated: Some(why),
            rooms_ok: 0,
            quarantined: BTreeMap::new(),
            stranded_rows: 0,
        });
    }
    fs::create_dir_all(store.journal_dir())?;
    let _held = flush_state_lock(store)?;
    let mut marks = load_flush_marks(store)?;
    // Where the journal ended before any room was read: what the next pass looks past for the rows their posts journaled.
    let mut began = journal_end(&journal_file);
    let mut updates: BTreeMap<String, FlushMark> = BTreeMap::new();
    let mut rooms = list_room_names(store, false)?;
    let mut quarantined: BTreeMap<String, String> = BTreeMap::new();
    let dm_dir = store.chat_dir.join("dm");
    match fs::read_dir(&dm_dir) {
        Ok(rd) => {
            for entry in rd.flatten() {
                let name = entry.file_name();
                if let Some(stem) = name.to_string_lossy().strip_suffix(".jsonl").filter(|s| !s.is_empty()) {
                    rooms.push(format!("{DM_PREFIX}{stem}"));
                }
            }
            rooms.sort();
            rooms.dedup();
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            quarantined.insert("dm/".into(), format!("DM lanes not listed: {e}"));
        }
    }
    if let Some(filter) = room {
        rooms.retain(|r| r == filter);
    }

    let mut buffer = String::new();
    let mut rooms_flushed = 0usize;
    let mut rooms_ok = 0usize;
    let mut rows_flushed = 0usize;
    let mut rotation_gaps = 0usize;
    let mut stranded_rows = 0usize;

    let mut pending_clean: Vec<(PathBuf, CleanRoom)> = Vec::new();

    for room in rooms {
        let prev_n = marks.get(&room).map_or(0, |m| m.n);
        let resolved = match store.resolve_dm_target(&room) {
            Ok(r) => r,
            Err(e) => {
                quarantined.insert(room, e.to_string());
                continue;
            }
        };
        // A log lying under a room's second name: the room itself is on this list, and its rows are journaled there. A lane
        // that a rename left is journaled under its own name, from its own log: the restore takes its rows along.
        let resolved = if room.starts_with(DM_PREFIX) { room.clone() } else { resolved };
        if resolved != room {
            rooms_ok += 1;
            continue;
        }
        let room_path = store.room_path(&resolved);
        let settled_stamp = statkey::settled(&room_path);
        let cached = flush_clean()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&room_path)
            .cloned();
        if let (Some(stamp), Some(cur_mark), Some(entry)) = (settled_stamp, marks.get(&room), cached.as_ref()) {
            if entry.settled_stamp == Some(stamp) && &entry.mark == cur_mark {
                rooms_ok += 1;
                continue;
            }
        }
        // A post holds this lock from the room append through the journal append. Do not see the first
        // without the second and copy the same row twice. A missed append is repaired in room order
        // under that same lock, whether the pass or the next poster gets here first.
        let _posting = match store.room_lock(&resolved) {
            Ok(guard) => guard,
            Err(e) => {
                quarantined.insert(room, e.to_string());
                continue;
            }
        };
        let retry = journal_retry(store, &resolved);
        if let Err(e) = retry.try_exists().map_err(ChatError::Io).and_then(|needed| {
            if needed { repair_room(store, &resolved, &retry, &journal_file) } else { Ok(()) }
        }) {
            quarantined.insert(room, e.to_string());
            continue;
        }
        // Fast path 2: when the room was cleanly cached on the same inode and only appended to,
        // verify the cached tail row's fingerprint and read/flush only the newly appended bytes.
        if let (Some(cur_mark), Some(entry)) = (marks.get(&room), cached.as_ref()) {
            let inc = match try_incremental_read(&room_path, entry, cur_mark) {
                Ok(v) => v,
                Err(e) => {
                    flush_clean().lock().unwrap_or_else(|e| e.into_inner()).remove(&room_path);
                    quarantined.insert(room, e.to_string());
                    continue;
                }
            };
            if let Some(IncrementalFlushRead { appended, tail_span, end_offset, dev_ino }) = inc
            {
                let stamp_if_exact = settled_stamp.filter(|s| s.2 == end_offset);
                if appended.is_empty() {
                    rooms_ok += 1;
                    flush_clean().lock().unwrap_or_else(|e| e.into_inner()).insert(
                        room_path,
                        CleanRoom {
                            settled_stamp: stamp_if_exact,
                            dev_ino,
                            mark: cur_mark.clone(),
                            tail_span,
                            end_offset,
                        },
                        FLUSH_CLEAN_MAX,
                    );
                    continue;
                }
                let buf_checkpoint = buffer.len();
                let mut err: Option<ChatError> = None;
                let mut added = 0usize;
                for row in &appended {
                    match row_line(row, &room) {
                        Ok(rec) => {
                            buffer.push_str(&framed_record(&rec));
                            buffer.push('\n');
                            added += 1;
                        }
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                }
                let last_fp = if err.is_none() {
                    appended.last().map(row_fingerprint).transpose()
                } else {
                    Ok(None)
                };
                match (err, last_fp) {
                    (None, Ok(Some(fp))) => {
                        rooms_ok += 1;
                        rooms_flushed += 1;
                        rows_flushed += added;
                        let new_mark = FlushMark {
                            n: cur_mark.n + added,
                            tail: Some(fp),
                            extra: cur_mark.extra.clone(),
                        };
                        updates.insert(room.clone(), new_mark.clone());
                        marks.insert(room, new_mark.clone());
                        pending_clean.push((
                            room_path,
                            CleanRoom {
                                settled_stamp: stamp_if_exact,
                                dev_ino,
                                mark: new_mark,
                                tail_span,
                                end_offset,
                            },
                        ));
                        continue;
                    }
                    (e_opt, fp_res) => {
                        flush_clean().lock().unwrap_or_else(|e| e.into_inner()).remove(&room_path);
                        buffer.truncate(buf_checkpoint);
                        let msg = e_opt
                            .or_else(|| fp_res.err())
                            .map_or_else(|| "incremental flush failed".into(), |e| e.to_string());
                        quarantined.insert(room, msg);
                        stranded_rows += appended.len();
                        continue;
                    }
                }
            }
        }
        let CheckedWithTail { checked, tail_span, end_offset, dev_ino } = match read_checked_with_tail(&room_path) {
            Ok(c) => c,
            Err(e) => {
                flush_clean().lock().unwrap_or_else(|e| e.into_inner()).remove(&room_path);
                quarantined.insert(room, e.to_string());
                continue;
            }
        };
        if checked.undecodable_lines > 0 || checked.torn_lines > 0 {
            flush_clean().lock().unwrap_or_else(|e| e.into_inner()).remove(&room_path);
            let fault = if checked.undecodable_lines > 0 {
                format!("undecodable lines: {}", checked.undecodable_lines)
            } else {
                format!("torn rows: {}", checked.torn_lines)
            };
            quarantined.insert(
                room.clone(),
                format!(
                    "{fault} \u{2014} the room's good rows are journaled; the bad lines stay in RAM until the room window sets them aside"
                ),
            );
        }
        // A mark counts good rows, so rows past a bad line are journaled too: refused whole, every later post stood in RAM alone.
        let whole = checked.undecodable_lines == 0 && checked.torn_lines == 0;
        let rows = checked.rows;
        if rows.is_empty() {
            rooms_ok += 1;
            continue;
        }
        let buf_checkpoint = buffer.len();
        let gaps_checkpoint = rotation_gaps;
        match flush_one_room(&room, &rows, marks.get(&room), &mut buffer, &mut rotation_gaps) {
            Ok((added, mark)) => {
                rooms_ok += 1;
                if added > 0 {
                    rooms_flushed += 1;
                    rows_flushed += added;
                }
                let final_mark = mark.clone().or_else(|| marks.get(&room).cloned());
                if let Some(m) = mark {
                    updates.insert(room.clone(), m.clone());
                    marks.insert(room, m);
                }
                if let (true, Some(di), Some(fm)) = (whole, dev_ino, final_mark) {
                    let clean = CleanRoom {
                        settled_stamp: settled_stamp.filter(|s| s.2 == end_offset),
                        dev_ino: di,
                        mark: fm,
                        tail_span,
                        end_offset,
                    };
                    if added == 0 {
                        flush_clean().lock().unwrap_or_else(|e| e.into_inner()).insert(
                            room_path,
                            clean,
                            FLUSH_CLEAN_MAX,
                        );
                    } else {
                        pending_clean.push((room_path, clean));
                    }
                }
            }
            Err(e) => {
                flush_clean().lock().unwrap_or_else(|e| e.into_inner()).remove(&room_path);
                buffer.truncate(buf_checkpoint);
                rotation_gaps = gaps_checkpoint;
                quarantined.insert(room, e.to_string());
                stranded_rows += rows.len().saturating_sub(prev_n);
            }
        }
    }

    if !buffer.is_empty() {
        // A post journals its own row (`journal_posted`): the pass writes only the records the journal does not hold, which a
        // failed append left out, and moves its marks over all of them.
        let new = unheld(&buffer, &journaled_since(store, &journal_file)?);
        append_records(&journal_file, new, Some(&mut began), false)?;
        save_flush_marks(store, &marks)?;
        if !pending_clean.is_empty() {
            let mut guard = flush_clean().lock().unwrap_or_else(|e| e.into_inner());
            for (path, clean) in pending_clean {
                guard.insert(path, clean, FLUSH_CLEAN_MAX);
            }
        }
    }
    // A quarantined room can already have frames in the journal but still have its old mark.
    // Keep those frames visible to deduplication on both the next pass and a restart.
    if room.is_none() && quarantined.is_empty() {
        let before = read_to().lock().unwrap_or_else(|e| e.into_inner()).insert(store.journal_dir(), began.clone());
        if before.as_ref() != Some(&began) {
            save_upto(store, &began);
        }
    }

    Ok(FlushReport {
        journal_file: journal_file.display().to_string(),
        rooms_flushed,
        rows_flushed,
        rotation_gaps,
        isolated: None,
        rooms_ok,
        quarantined,
        stranded_rows,
    })
}

pub const FLUSH_USAGE: &str = "usage: fleet chat log-flush [--room R]  (append new rows to the disk journal)";

/// One flush's answer as the verb prints it: the appended line (or the refusal of a scratch bus), and each refused room
/// with its reason as a note. rc 1 when every room it read was refused (the watchdog's "failed"), else 0.
pub fn flush_answer(store: &ChatStore, report: &FlushReport) -> CliAnswer {
    let s = |n: usize| if n == 1 { "" } else { "s" };
    let line = match &report.isolated {
        Some(why) => format!("fleet chat: log-flush refused: {why}"),
        None => format!(
            "fleet chat: log-flush appended {} row{} -> {}",
            report.rows_flushed,
            s(report.rows_flushed),
            store.journal_dir().display()
        ),
    };
    let mut notes = Vec::new();
    if !report.quarantined.is_empty() {
        notes.push(format!(
            "fleet chat: log-flush refused {} room{} ({}) — {} row{} stranded in RAM",
            report.quarantined.len(),
            s(report.quarantined.len()),
            crate::flushwatch::refused_rooms(&report.quarantined),
            report.stranded_rows,
            s(report.stranded_rows)
        ));
    }
    let rc = i32::from(!report.quarantined.is_empty() && report.rooms_ok == 0);
    CliAnswer { lines: vec![line], notes, rc }
}

fn flush_refuse(message: String) -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: vec![message, FLUSH_USAGE.to_string()], rc: 2 }
}

pub fn serve_log_flush(store: &ChatStore, args: &[String]) -> CliAnswer {
    if crate::chat_verbs::asks_help(args) {
        return CliAnswer::out(0, vec![FLUSH_USAGE.to_string()]);
    }
    let mut room: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let word = args[i].as_str();
        if word == "--room" && args.get(i + 1).is_some_and(|v| !v.is_empty() && !v.starts_with('-')) {
            room = Some(args[i + 1].clone());
            i += 2;
        } else if let Some(r) = word.strip_prefix("--room=") {
            if r.is_empty() {
                return flush_refuse(format!("fleet chat log-flush: unknown argument {}", dsan(word)));
            }
            room = Some(r.to_string());
            i += 1;
        } else if word == "--install-timer" {
            return CliAnswer::refuse(
                2,
                format!(
                    "fleet chat log-flush: --install-timer is retired: fleetd runs the flush itself every {} s (chat.log_flush_interval_s), and the old timer is off (routes.json old_timers_off fleet-chat-logflush)",
                    store.settings().usize("chat.log_flush_interval_s")
                ),
            );
        } else {
            return flush_refuse(format!("fleet chat log-flush: unknown argument {}", dsan(word)));
        }
    }
    if let Some(ref r) = room {
        if slug(r) != **r {
            return flush_refuse(format!("fleet chat log-flush: {} is no room name", dsan(r)));
        }
    }
    match log_flush(store, None, room.as_deref()) {
        Ok(report) => flush_answer(store, &report),
        Err(e) => CliAnswer {
            lines: Vec::new(),
            notes: vec![format!("fleet chat: log-flush FAILED — {e}")],
            rc: 1,
        },
    }
}

pub(crate) fn parse_header_line(line: &str) -> Option<(String, String, String)> {
    if !is_rfc3339_header_prefix(line) {
        return None;
    }
    let ts = line[..20].to_string();
    let rest = &line[22..];
    let close = rest.find("] ")?;
    let room = rest[..close].to_string();
    let body = rest[close + 2..].to_string();
    Some((ts, room, body))
}

pub(crate) fn strip_journal_tail(text: &str) -> (&str, Option<String>) {
    let mut s = text;
    let mut event_id: Option<String> = None;
    loop {
        let before = s;
        if s.ends_with('}') {
            if let Some(idx) = s.rfind(" {event-id:") {
                let inner = &s[idx + " {event-id:".len()..s.len() - 1];
                if fleetd_infra::crypto::is_lower_hex(inner, 12) {
                    if event_id.is_none() {
                        event_id = Some(inner.to_string());
                    }
                    s = s[..idx].trim_end();
                    continue;
                }
            }
            if let Some(idx) = s.rfind(" {chain ") {
                let inner = &s[idx + " {chain ".len()..s.len() - 1];
                if !inner.is_empty() && !inner.contains(['{', '}', '\n']) {
                    s = s[..idx].trim_end();
                    continue;
                }
            }
        }
        if s.ends_with("[unsigned]") {
            s = s[..s.len() - "[unsigned]".len()].trim_end();
            continue;
        }
        if s.ends_with(']') {
            let search_from = s[..s.len() - 1].rfind(']').map(|i| i + 1).unwrap_or(0);
            if let Some(rel) = s[search_from..].find("[BAD-SIG: ").or_else(|| s[search_from..].find("[DEGRADED ")) {
                let cut = search_from + rel;
                s = s[..cut].trim_end();
                continue;
            }
        }
        if s.len() == before.len() {
            break;
        }
    }
    (s, event_id)
}

fn decode_record_to_row(ts: &str, body_lines: &[String]) -> ChatRow {
    let joined = body_lines
        .iter()
        .enumerate()
        .map(|(i, ln)| {
            if i > 0 && ln.starts_with(JCONT) {
                ln.strip_prefix(JCONT).unwrap_or(ln)
            } else {
                ln.as_str()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    // If the record carries `{row:<canonical-json>}`, restore the exact signed row verbatim.
    if let Some(pos) = joined.rfind(" {row:") {
        if joined.ends_with('}') {
            let json_part = &joined[pos + 6..joined.len() - 1];
            if let Ok(row) = serde_json::from_str::<ChatRow>(json_part) {
                return row;
            }
        }
    }

    let (clean, event_id) = strip_journal_tail(&joined);
    let (from, text) = if let Some((f, t)) = clean.split_once(": ") {
        (f.to_string(), t.to_string())
    } else {
        ("unknown".to_string(), clean.to_string())
    };
    let mut row = ChatRow::new(ts, from, text);
    row.id = event_id;
    row
}

/// A chat journal's lines as `str::lines` gives them (a trailing `\r` dropped, no empty last line), read one at a
/// time through `fleetd_infra::lines`. The first fault ends the lines and is kept in `fault`: a line not UTF-8 (as
/// `read_to_string` refused the file), a line past `fleetd_infra::lines::LINE_MAX_BYTES`, or a read error.
struct JournalLines {
    lines: fleetd_infra::lines::TextLines<fs::File>,
    fault: Option<std::io::Error>,
}

impl JournalLines {
    fn open(path: &Path) -> Result<JournalLines> {
        // fail-open-allow: the read the base held as a whole fs::read, now a line at a time; its open error is carried as before (the open's error returns through ?)
        Ok(JournalLines { lines: fleetd_infra::lines::Lines::new(fs::File::open(path)?, 0).text(), fault: None })
    }
}

impl Iterator for JournalLines {
    type Item = String;

    fn next(&mut self) -> Option<String> {
        self.lines.next()?.map_err(|e| self.fault = Some(e)).ok()
    }
}

pub const LIVE_BUS: &str = "/dev/shm/fleet-chat";

/// Minimum total physical RAM (2 GiB) required to place a fresh Linux estate's chat rooms in RAM.
pub const RAM_BUS_MIN_TOTAL_RAM_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Minimum available space on `/dev/shm` (256 MiB) required to place a fresh Linux estate's chat
/// rooms in RAM (keeps Docker's 64 MiB default `/dev/shm` and nearly-full RAM mounts on disk).
pub const RAM_BUS_MIN_SHM_AVAIL_BYTES: u64 = 256 * 1024 * 1024;

/// Whether this host can keep a fresh estate's chat rooms in RAM, or why they stay on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RamBusEligibility {
    UseRam {
        shm_avail_bytes: u64,
        total_ram_bytes: u64,
    },
    StayOnDisk {
        reason: String,
    },
}

/// Parse `MemTotal` (in bytes) from Linux `/proc/meminfo` text.
pub fn parse_memtotal_bytes(meminfo: &str) -> Option<u64> {
    let kb = meminfo.lines().find_map(|line| {
        line.strip_prefix("MemTotal:")?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()
    })?;
    kb.checked_mul(1024)
}

/// Pure host-eligibility decision for automatic RAM chat rooms (all OS/mount/memory readings passed
/// in so Linux enough-RAM, low-RAM, small `/dev/shm`, non-tmpfs `/dev/shm`, and macOS are all tested
/// deterministically).
pub fn evaluate_ram_bus_host(
    is_linux: bool,
    os_label: &str,
    shm_root: &Path,
    shm_fstype: Option<Option<&str>>,
    total_ram_bytes: Option<u64>,
    shm_avail_bytes: std::result::Result<u64, String>,
) -> RamBusEligibility {
    if !is_linux {
        return RamBusEligibility::StayOnDisk {
            reason: format!("{os_label} has no {} RAM filesystem", shm_root.display()),
        };
    }
    match shm_fstype {
        Some(Some("tmpfs" | "ramfs")) => {}
        Some(Some(other)) => {
            return RamBusEligibility::StayOnDisk {
                reason: format!("{} is mounted as {other}, not tmpfs/ramfs", shm_root.display()),
            };
        }
        Some(None) => {
            return RamBusEligibility::StayOnDisk {
                reason: format!("{} has no tmpfs/ramfs mount entry", shm_root.display()),
            };
        }
        None => {
            return RamBusEligibility::StayOnDisk {
                reason: format!("mount table unreadable; cannot confirm {} is in RAM", shm_root.display()),
            };
        }
    }
    let Some(total_ram) = total_ram_bytes else {
        return RamBusEligibility::StayOnDisk {
            reason: "total RAM unreadable (/proc/meminfo)".into(),
        };
    };
    if total_ram < RAM_BUS_MIN_TOTAL_RAM_BYTES {
        return RamBusEligibility::StayOnDisk {
            reason: format!(
                "total RAM is {} MiB (need at least {} MiB)",
                total_ram >> 20,
                RAM_BUS_MIN_TOTAL_RAM_BYTES >> 20
            ),
        };
    }
    let avail = match shm_avail_bytes {
        Ok(bytes) => bytes,
        Err(why) => {
            return RamBusEligibility::StayOnDisk {
                reason: format!("{} unavailable: {why}", shm_root.display()),
            };
        }
    };
    if avail < RAM_BUS_MIN_SHM_AVAIL_BYTES {
        return RamBusEligibility::StayOnDisk {
            reason: format!(
                "{} has {} MiB free (need at least {} MiB)",
                shm_root.display(),
                avail >> 20,
                RAM_BUS_MIN_SHM_AVAIL_BYTES >> 20
            ),
        };
    }
    RamBusEligibility::UseRam {
        shm_avail_bytes: avail,
        total_ram_bytes: total_ram,
    }
}

/// Probe the current machine for automatic RAM chat room eligibility.
pub fn probe_ram_bus() -> RamBusEligibility {
    let shm_root = Path::new(LIVE_BUS).parent().unwrap_or_else(|| Path::new("/"));
    let is_linux = cfg!(target_os = "linux");
    let os_label = if cfg!(target_os = "macos") { "macOS" } else { std::env::consts::OS };
    if !is_linux {
        return evaluate_ram_bus_host(false, os_label, shm_root, None, None, Err(String::new()));
    }
    let mounts = fleetd_infra::gcmounts::mounts_at(Path::new("/proc/self/mountinfo"));
    let fstype_owned = mounts
        .as_deref()
        .map(|table| fleetd_infra::gcmounts::mount_of(shm_root, table).map(|(_, fs)| fs));
    let shm_fstype = fstype_owned.as_ref().map(|opt| opt.as_deref());
    let total_ram = fleetd_infra::fs::read_regular(Path::new("/proc/meminfo"))
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| parse_memtotal_bytes(&text));
    let shm_avail = fleetd_infra::fs::statvfs(shm_root)
        .map(|space| space.avail)
        .map_err(|e| e.to_string());
    evaluate_ram_bus_host(true, os_label, shm_root, shm_fstype, total_ram, shm_avail)
}

/// Deterministic per-estate RAM bus directory beside `live_bus` (e.g.
/// `/dev/shm/fleet-chat-<uid>-<12hex>`), keyed on `(uid, canonical state_root, chat_dir_rel)` so
/// two estates or two users on one host never collide and a reboot recreates the exact same path.
pub fn estate_ram_bus_path_against(
    state_root: &Path,
    chat_dir_rel: &str,
    uid: u32,
    live_bus: &Path,
) -> PathBuf {
    let canon = resolve_realpath_lenient(state_root).unwrap_or_else(|| state_root.to_path_buf());
    let key = format!("{uid}\0{}\0{chat_dir_rel}", canon.to_string_lossy());
    let hash = blake2b_hex(key.as_bytes(), 6);
    let parent = live_bus.parent().unwrap_or_else(|| Path::new("/"));
    let base = live_bus.file_name().and_then(|n| n.to_str()).unwrap_or("fleet-chat");
    parent.join(format!("{base}-{uid}-{hash}"))
}

/// Resolve `path` like Python's `os.path.realpath`: follows symlinks even when the target leaf does
/// not exist yet (e.g. a dangling `<state_root>/chat -> /dev/shm/fleet-chat` symlink right after a
/// tmpfs reboot). Bounded to 40 symlink hops so a loop never hangs.
fn resolve_realpath_lenient(path: &Path) -> Option<PathBuf> {
    let mut cur = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    for _ in 0..40 {
        if let Ok(canon) = fs::canonicalize(&cur) {
            return Some(canon);
        }
        // Walk up until we find an existing ancestor or a symlink to expand.
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        let mut probe = cur.as_path();
        let expanded;
        loop {
            if let Ok(meta) = fs::symlink_metadata(probe) {
                if meta.file_type().is_symlink() {
                    let target = fs::read_link(probe).ok()?;
                    let mut next = if target.is_absolute() {
                        target
                    } else {
                        probe.parent().unwrap_or_else(|| Path::new("/")).join(target)
                    };
                    for comp in tail.iter().rev() {
                        next.push(comp);
                    }
                    expanded = Some(next);
                    break;
                }
                if let Ok(canon) = fs::canonicalize(probe) {
                    let mut out = canon;
                    for comp in tail.iter().rev() {
                        out.push(comp);
                    }
                    return Some(out);
                }
            }
            let Some(name) = probe.file_name() else {
                return Some(cur);
            };
            tail.push(name.to_os_string());
            let Some(parent) = probe.parent() else {
                return Some(cur);
            };
            probe = parent;
        }
        cur = expanded?;
    }
    None
}

/// Whether `chat_dir` resolves to `live_bus`, even when `live_bus` has been wiped by a reboot and
/// `chat_dir` is a dangling symlink pointing at it.
pub fn is_live_bus_against(chat_dir: &Path, live_bus: &Path) -> bool {
    match (resolve_realpath_lenient(chat_dir), resolve_realpath_lenient(live_bus)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Whether `chat_dir` resolves (leniently, including across a dangling symlink after a tmpfs reboot)
/// to `live_bus` itself or to a per-estate RAM bus directory beside it (`<live_bus>-<uid>-<hash>`).
pub fn is_ram_bus_against(chat_dir: &Path, live_bus: &Path) -> bool {
    let (Some(a), Some(b)) = (resolve_realpath_lenient(chat_dir), resolve_realpath_lenient(live_bus)) else {
        return false;
    };
    if a == b {
        return true;
    }
    let (Some(ap), Some(bp), Some(an), Some(bn)) = (
        a.parent(),
        b.parent(),
        a.file_name().and_then(|n| n.to_str()),
        b.file_name().and_then(|n| n.to_str()),
    ) else {
        return false;
    };
    if ap != bp {
        return false;
    }
    an.strip_prefix(bn)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'))
}

/// Whether `chat_dir` is a RAM bus (the hub's `/dev/shm/fleet-chat` or an auto-linked per-estate
/// `/dev/shm/fleet-chat-<uid>-<hash>`), both sides through lenient realpath so a dangling symlink
/// after a tmpfs reboot still triggers boot restore.
pub fn is_live_bus(chat_dir: &Path) -> bool {
    is_ram_bus_against(chat_dir, Path::new(LIVE_BUS))
}

/// Synchronous boot-restore gate called by `fleetd-front` before binding its listening socket on the
/// live bus: if `.restored-this-boot` is absent, runs [`restore_journal`] now and returns `Err` on
/// any I/O failure or refused room lock so the front never serves an empty wiped bus.
pub fn ensure_boot_restored(store: &ChatStore) -> std::result::Result<Option<RestoreReport>, String> {
    // At every start: a release that keeps them on disk may follow one that did not without a restart of the computer.
    crate::shared_kept::keep_on_disk(store).map_err(|e| format!("the shared rooms are not on disk: {e}"))?;
    if store.restored_sentinel().exists() {
        return Ok(None);
    }
    let rep = restore_journal(store)
        .map_err(|e| format!("boot restore failed (refusing to serve wiped bus): {e}"))?;
    if !rep.rooms_lock_refused.is_empty() {
        return Err(format!(
            "boot restore refused on locked room(s): {} (refusing to serve wiped bus)",
            rep.rooms_lock_refused.join(", ")
        ));
    }
    Ok(Some(rep))
}

/// Why a flush over `store` must not write its journal, else None. Rooms that are not the account's own never write its live
/// journal (`<passwd home>/.fleet/_global/journal`, which a moved HOME does not move), so a staging or shadow front whose
/// settings root is the live estate cannot journal its scratch rooms into it.
pub fn write_refusal(store: &ChatStore) -> Option<String> {
    let uid = fs::metadata("/proc/self").ok()?.uid();
    let home = fleetd_infra::account::home(fleetd_infra::account::Account::Uid(uid)).ok().flatten()?;
    write_refusal_against(store, &PathBuf::from(home).join(".fleet").join("_global"), Path::new(LIVE_BUS))
}

/// [`write_refusal`] for the estate at `live_global`, whose rooms may stand on `live_bus`. The rooms prove they are the
/// estate's own by where they stand: on the bus, or in the folder its front keeps them in (`fleetd-front/` + the estate's
/// `fleetd.chat_dir`), which on a machine without the memory-disk link is a folder on disk. Whether a journal is there yet
/// says nothing about whose rooms these are, so an absent one is neither a reason to refuse nor leave to write.
pub fn write_refusal_against(store: &ChatStore, live_global: &Path, live_bus: &Path) -> Option<String> {
    let live = resolve_realpath_lenient(&live_global.join("journal"))?;
    if resolve_realpath_lenient(&store.journal_dir())? != live {
        return None;
    }
    let rooms = crate::store::chat_dir_setting(live_global);
    let own = live_global.join(crate::store::FRONT_STATE_DIR).join(rooms);
    if is_live_bus_against(&store.chat_dir, live_bus) || is_live_bus_against(&store.chat_dir, &own) {
        return None;
    }
    Some(format!(
        "chat dir {} is neither the live bus nor this estate's own rooms {}, but its journal is the live journal {}, so this flush writes nothing",
        store.chat_dir.display(),
        own.display(),
        live.display()
    ))
}

/// Bounded acquisition of the flush-state lock (`chat.flush_state_lock`, beside `.chat-flush.json`).
/// Global lock order across `fleetd-chat`: `flush_state_lock` < `room_lock` < `cursor::lock_room`.
pub(crate) fn flush_state_lock_until(
    store: &ChatStore,
    deadline: std::time::Instant,
) -> Result<fleetd_infra::fs::LockGuard> {
    const FLUSH_STATE_LOCK: &str = ".chat-flush.lock";
    let name = FLUSH_STATE_LOCK;
    fs::create_dir_all(store.journal_dir())?;
    let poll = crate::settings::LOCK_POLL;
    fleetd_infra::fs::LockGuard::exclusive_until(&store.journal_dir().join(name), deadline, poll)
        .map_err(|e| ChatError::FlushFault(format!("flush-state lock {name} unavailable: {e}")))
}

fn flush_state_lock(store: &ChatStore) -> Result<fleetd_infra::fs::LockGuard> {
    let settings = store.settings();
    let wait = fleetd_infra::time::safe_duration_secs(settings.number("chat.shared_lock_wait_s").max(0.0));
    flush_state_lock_until(store, std::time::Instant::now() + wait)
}

pub(crate) mod durable;

/// Flush only this process's dirty journals after a socket handover. The successor
/// owns the clock now; do not run normal-stop retry repair or advance any marks.
pub fn drain_handed_journals() -> std::io::Result<()> {
    durable::drain()
}

pub(crate) fn journal_posted(store: &ChatStore, room: &str, row: &ChatRow, immediate: bool) -> Result<()> {
    if let Some(why) = write_refusal(store) {
        return if immediate { Err(ChatError::FlushFault(why)) } else { Ok(()) };
    }
    let retry = journal_retry(store, room);
    let path = store.journal_dir().join(format!("chat-{}.log", today_utc_date()));
    let append = || -> Result<Option<(fs::File, fs::Metadata)>> {
        fs::create_dir_all(store.journal_dir())?;
        if retry.try_exists()? {
            // The room already includes this post. Do not put it ahead of the missed row.
            repair_room(store, room, &retry, &path)?;
            return Ok(None);
        }
        write_records(&path, format!("{}\n", framed_record(&row_line(row, room)?)), None).map(Some)
    };
    // A sync error is NOT a gap. Marking it as one would let a later day's
    // repair append a duplicate when the original is behind the flush cursor.
    match append() {
        Ok(Some((file, meta))) => {
            if let Err(e) = durable::written(&path, file, &meta, immediate) {
                if immediate { return Err(e.into()); }
                eprintln!("fleet chat: cannot schedule journal sync for {room}: {e}");
            }
        }
        Ok(None) if immediate => return journal_replayed(store, room, row),
        Ok(None) => (),
        Err(e) => {
            if let Err(err) = crate::store::atomic_write(&retry, b"") {
                eprintln!("fleet chat: could not mark the journal gap in {room}: {err}");
            }
            if immediate { return Err(e); }
            eprintln!("fleet chat: a row of {room} is posted but not yet journaled; the next post or flush pass takes it: {e}");
        }
    }
    Ok(())
}

/// A key hit proves only the room write. The retry can be after midnight or
/// after the flush cursor passed this record. Search newest first and sync the
/// same descriptor that proved the complete frame, not a reopened pathname.
/// A miss reads all retained journals under the room lock: a repair may have
/// written the row days after its timestamp, so the original day is not a bound.
pub(crate) fn journal_replayed(store: &ChatStore, room: &str, row: &ChatRow) -> Result<()> {
    if let Some(why) = write_refusal(store) { return Err(ChatError::FlushFault(why)); }
    let dir = store.journal_dir();
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("chat-{}.log", today_utc_date()));
    let retry = journal_retry(store, room);
    if retry.try_exists()? { repair_room(store, room, &retry, &path)?; }
    let record = format!("{}\n", framed_record(&row_line(row, room)?));
    let mut files = journal_files(&dir)?;
    files.sort_unstable();
    for candidate in files.into_iter().rev() {
        let Some((file, meta)) = fleetd_infra::fs::open_regular(&candidate)? else { continue };
        if holds_frame(&file, meta.len(), record.as_bytes())? {
            return Ok(durable::written(&candidate, file, &meta, true)?);
        }
    }
    // A failed append can outlive even its retry marker (or the room window).
    append_records(&path, record, None, true)
}

/// Work back from EOF in bounded blocks. Check the close digest first, then
/// the entire frame (including the line boundary) even across block edges.
fn holds_frame(file: &fs::File, mut end: u64, record: &[u8]) -> Result<bool> {
    use fleetd_infra::lines::read_span;
    let size = record.len() as u64;
    while end >= size {
        let start = end.saturating_sub(128 * 1024);
        let block = read_span(file, start, end - start)?;
        for (i, &byte) in block.iter().enumerate().rev() {
            if byte != b'\n' { continue; }
            let after = start + i as u64 + 1;
            if after < size { break; }
            if i >= 16 && block[i-16..i] != record[record.len()-17..record.len()-1] { continue; }
            let at = after - size;
            if at > 0 {
                let bytes = read_span(file, at - 1, size + 1)?;
                if bytes[0] == b'\n' && &bytes[1..] == record { return Ok(true); }
            }
        }
        end = start;
    }
    Ok(false)
}

// Beside the room lock in RAM, not in the unavailable journal. Survives changing posters, not wiping the room bus.
fn journal_retry(store: &ChatStore, room: &str) -> PathBuf {
    store.lock_path(room).with_extension("journal-retry")
}

/// The clock has stopped and there may be no next poster. Inspect only the lock directory:
/// no room walk, flush-state lock or mark advancement on the front's stop budget.
pub(crate) fn repair_at_stop(store: &ChatStore) -> Result<()> {
    let entries = match fs::read_dir(store.state_family_dir(crate::store::LOCK_FAMILY)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let retry = entry?.path();
        let Some(room) = retry.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".journal-retry")) else { continue };
        if journal_retry(store, room) != retry { continue; }
        let repair = || -> Result<()> {
            // One immediate attempt: never spend the shared stop budget waiting on another writer.
            let _posting = store.room_lock_until(room, std::time::Instant::now())?;
            if !retry.try_exists()? { return Ok(()); }
            if let Some(why) = write_refusal(store) { return Err(ChatError::InvalidInput(why)); }
            fs::create_dir_all(store.journal_dir())?;
            let path = store.journal_dir().join(format!("chat-{}.log", today_utc_date()));
            repair_room(store, room, &retry, &path)
        };
        if let Err(e) = repair() {
            eprintln!("fleet chat: journal retry for {room} not repaired at the stop: {e}");
        }
    }
    Ok(())
}

/// The room lock is held. Only read the last atomic marks here: never take the flush lock under a room lock.
fn repair_room(store: &ChatStore, room: &str, retry: &Path, path: &Path) -> Result<()> {
    let rows = read_checked_with_tail(&store.room_path(room))?.checked.rows;
    if rows.is_empty() {
        return Err(ChatError::InvalidInput(format!("no readable rows for journal retry in {room}")));
    }
    let mut buffer = String::new();
    flush_one_room(room, &rows, load_flush_marks(store)?.get(room), &mut buffer, &mut 0)?;
    append_records(path, unheld(&buffer, &journaled_since(store, path)?), None, false)?;
    fs::remove_file(retry)?;
    Ok(())
}

fn append_records(path: &Path, records: String, began: Option<&mut Upto>, immediate: bool) -> Result<()> {
    if records.is_empty() { return Ok(()); }
    let (file, meta) = write_records(path, records, began)?;
    Ok(durable::written(path, file, &meta, immediate)?)
}

fn write_records(path: &Path, mut records: String, began: Option<&mut Upto>) -> Result<(fs::File, fs::Metadata)> {
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).append(true);
    let mut fh = fleetd_infra::fs::open_no_follow(path, &mut opts, true)?;
    let meta = fh.metadata()?;
    if !meta.is_file() {
        return Err(ChatError::InvalidInput("journal file must be a regular file".into()));
    }
    if meta.len() == 0 {
        records.insert_str(0, &format!("{JFRAME_HEAD}\n"));
    } else if fleetd_infra::lines::read_span(&fh, meta.len() - 1, 1)? != b"\n" {
        // Do not graft a repair onto a short write's unterminated line.
        records.insert(0, '\n');
    }
    fh.write_all(records.as_bytes())?;
    // Nothing but this write since the pass began: the next pass need not read its own records back.
    if let Some(start) = began {
        let end = meta.len() + records.len() as u64;
        if meta.len() == start.2 && fh.metadata()?.len() == end {
            start.1 = meta.ino();
            start.2 = end;
        }
    }
    Ok((fh, meta))
}

/// A journal file and how far into it: its name, inode and length.
type Upto = (std::ffi::OsString, u64, u64);

/// Per journal folder, where it ended as the last pass over every room began.
fn read_to() -> &'static Mutex<BTreeMap<PathBuf, Upto>> {
    static READ_TO: OnceLock<Mutex<BTreeMap<PathBuf, Upto>>> = OnceLock::new();
    READ_TO.get_or_init(Mutex::default)
}

fn journal_end(path: &Path) -> Upto {
    let (ino, len) = fs::metadata(path).map_or((0, 0), |m| (m.ino(), m.len()));
    (path.file_name().unwrap_or_default().to_os_string(), ino, len)
}

/// Beside the marks: [`read_to`] as the last pass over every room left it, so a new process goes on from there instead
/// of reading yesterday's and today's journals whole. Written after the marks, so it is never ahead of them.
const FLUSH_UPTO_FILE: &str = ".chat-flush-upto.json";

fn save_upto(store: &ChatStore, (name, ino, len): &Upto) {
    let (Some(name), Some(boot)) = (name.to_str(), fleetd_infra::proc::host_boot_id()) else { return };
    let path = store.journal_dir().join(FLUSH_UPTO_FILE);
    if let Err(e) = serde_json::to_vec(&(boot, name, ino, len)).map_err(ChatError::from).and_then(|b| atomic_write(&path, &b)) {
        eprintln!("fleet chat: where the flush pass read to is not kept, so the next start reads two days of the journal: {e}");
    }
}

/// The kept point, if this boot kept it (a wiped bus is restored from the journal, and dedupes against whole days), it
/// names a journal no older than `oldest` and the marks it goes with stand. None otherwise, and the pass reads whole
/// files: a doubt here costs a read, never a row.
fn load_upto(store: &ChatStore, oldest: &std::ffi::OsStr) -> Option<Upto> {
    if !marks_path(store).is_file() {
        return None;
    }
    // fail-open-allow: no kept point reads the two days whole, the wider read
    let raw = fs::read(store.journal_dir().join(FLUSH_UPTO_FILE)).ok()?;
    let (boot, name, ino, len) = serde_json::from_slice::<(String, String, u64, u64)>(&raw).ok()?;
    (Some(boot) == fleetd_infra::proc::host_boot_id() && std::ffi::OsStr::new(&name) >= oldest).then(|| (name.into(), ino, len))
}

/// The close digests of the records the journal holds since the last pass began; a process's first pass goes on from the
/// point the last one kept, else reads from yesterday's file. A file rewritten since (a redaction) is read whole.
fn journaled_since(store: &ChatStore, target: &Path) -> Result<BTreeSet<String>> {
    let from = read_to().lock().unwrap_or_else(|e| e.into_inner()).get(&store.journal_dir()).cloned();
    let yesterday = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
    let yesterday = yesterday.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let yesterday: std::ffi::OsString = format!("chat-{}.log", &crate::store::format_unix_ts(yesterday)[..10]).into();
    let from = from.or_else(|| load_upto(store, &yesterday));
    let oldest = from.as_ref().map_or(yesterday, |f| f.0.clone());
    let oldest = target.file_name().map_or(oldest.clone(), |t| oldest.clone().min(t.to_os_string()));
    let mut held = BTreeSet::new();
    for path in journal_files(&store.journal_dir())? {
        let Some(name) = path.file_name().filter(|n| *n >= oldest.as_os_str()) else { continue };
        let mut fh = fleetd_infra::fs::open_no_follow(&path, OpenOptions::new().read(true), false)?;
        let meta = fh.metadata()?;
        if let Some((_, _, len)) = from.as_ref().filter(|f| f.0 == name && f.1 == meta.ino() && f.2 <= meta.len()) {
            fh.seek(SeekFrom::Start(*len))?;
        }
        let mut reader = BufReader::new(fh);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? > 0 {
            if let Some(digest) = std::str::from_utf8(&line).ok().and_then(|l| is_jend_line(l.trim_end_matches('\n'))) {
                held.insert(digest.to_owned());
            }
            line.clear();
        }
    }
    Ok(held)
}

/// The records of `buffer` whose close digest is not in `held`, gap notes kept.
fn unheld(buffer: &str, held: &BTreeSet<String>) -> String {
    let (mut out, mut record) = (String::new(), String::new());
    for line in buffer.split_inclusive('\n') {
        if record.is_empty() && is_gap_line(line.trim_end_matches('\n')) {
            out.push_str(line);
            continue;
        }
        record.push_str(line);
        if let Some(digest) = is_jend_line(line.trim_end_matches('\n')) {
            if !held.contains(digest) {
                out.push_str(&record);
            }
            record.clear();
        }
    }
    out
}

/// The journal file's day (`chat-YYYY-MM-DD.log`) as days since the epoch, else None.
fn journal_file_day(path: &Path) -> Option<i64> {
    let name = path.file_name()?.to_str()?;
    let date = name.strip_prefix("chat-")?.strip_suffix(".log")?;
    if !valid_iso_date(date) {
        return None;
    }
    Some(fleetd_infra::time::days_from_civil(date[..4].parse().ok()?, date[5..7].parse().ok()?, date[8..10].parse().ok()?))
}

/// The `chat-*.log` journal files in `dir` (none when it is absent).
fn journal_files(dir: &Path) -> Result<Vec<PathBuf>> {
    match fs::read_dir(dir) {
        Ok(entries) => Ok(entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("chat-") && n.ends_with(".log"))
            })
            .collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(ChatError::Io(e)),
    }
}

/// `restorejournal.marker`: the provenance row that closes a restored region, dated by the newest row it closes. Its id is
/// the one `wake::mark` finds, so a position minted from nothing never stands before it (no seat is flooded with the
/// history the restore put back), except by the rows said since the positions were last kept: `start_after` names the row
/// they follow ("" when they are all the room has), and is absent when there are none.
fn restore_marker(room: &str, journal_dir: &Path, ts: &str, start_after: Option<&str>) -> Result<ChatRow> {
    let mut row = serde_json::json!({
        "id": crate::wake::marker_id(&slug(room)),
        "ts": ts,
        "from": "journal",
        "restored": 1,
        "text": format!(
            "-- rows above were RESTORED from the disk journal (reconstructions: keyed event ids retained, signature-bearing \
             rows verbatim with their signatures, other ids new and unsigned, threading flattened into the rendered quotes). \
             Originals: {}/chat-*.log --",
            journal_dir.display()
        ),
    });
    if let Some(after) = start_after {
        row["start_after"] = after.into();
    }
    Ok(serde_json::from_value(row)?)
}

/// The same key `rotate::said_rows` reads back. Only legacy rows without an event-id need a digest.
fn restored_key(row: &ChatRow) -> Result<String> {
    if let Some(id) = row.id.as_ref().filter(|id| !id.is_empty()) {
        return Ok(id.clone());
    }
    let value = serde_json::to_value(row)?;
    let obj = value.as_object().ok_or_else(|| ChatError::FlushFault("restored row is not an object".into()))?;
    Ok(crate::delivery::row_key(obj))
}

/// No post-keep row: start at the marker. Otherwise start after the immediate predecessor, or at zero.
fn last_before(rows: &[&ChatRow], kept: &str) -> Result<Option<String>> {
    match rows.iter().position(|r| is_rfc3339_ts(&r.ts) && r.ts.as_str() >= kept) {
        None => Ok(None),
        Some(0) => Ok(Some(String::new())),
        Some(i) => restored_key(rows[i - 1]).map(Some),
    }
}

/// `{room: through}` of the journal's retired-room index (`retired-rooms.json`, written by the retire pass before it takes a room and its cursors): a row of the room at or before `through` is in the archive and stays out.
fn retired_through(journal_dir: &Path) -> BTreeMap<String, String> {
    // fail-open-allow: an unreadable index restores a retired room as before; it never drops a row
    let doc = fleetd_infra::fs::read_regular(&journal_dir.join("retired-rooms.json")).ok();
    let doc = doc.and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    let rooms = doc.as_ref().and_then(|d| d.get("rooms")).and_then(serde_json::Value::as_object);
    rooms.into_iter().flatten().filter_map(|(room, e)| Some((room.clone(), e.get("through")?.as_str()?.to_owned()))).collect()
}

/// One divergence, for the hub's RAM: only rows inside `chat.room_window_s` are put back (0 restores every row), which is
/// all the RAM window keeps anyway, and a journal day that cannot hold a row inside the window is not read.
///
/// The marks are merged into `.chat-flush.json` under the flush-state lock (never replaced whole), and the
/// `.restored-this-boot` sentinel is written unless a room's lock was refused (the boot retries those).
pub fn restore_journal(store: &ChatStore) -> Result<RestoreReport> {
    store.ensure_dirs()?;
    let jdir = store.journal_dir();
    let mut files = journal_files(&jdir)?;
    let legacy = store.global_dir.join("journal");
    if fs::canonicalize(&legacy).ok().is_some_and(|l| fs::canonicalize(&jdir).ok().as_ref() != Some(&l)) {
        files.extend(journal_files(&legacy)?);
    }
    // Day order across both directories (the file name), so a room's rows keep their journal order.
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()).then_with(|| a.cmp(b)));
    // The window ends at the journal's newest row, never past now: a day's file (named by its local or UTC day) holds
    // rows journaled that day, so none newer than the next day's end. A long outage still restores its last week.
    let window_s = store.room_window_s.max(0.0) as u64;
    let now_s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let newest_end = files.iter().filter_map(|p| journal_file_day(p)).max().map(|day| ((day + 2) * 86_400).max(0) as u64);
    let anchor_s = newest_end.map_or(now_s, |end| end.min(now_s));
    let cutoff_s = (window_s > 0).then(|| anchor_s.saturating_sub(window_s));
    let cutoff_ts = cutoff_s.map(crate::store::format_unix_ts);
    let before = files.len();
    if let Some(cut) = cutoff_s {
        files.retain(|p| journal_file_day(p).is_none_or(|day| (day + 2) * 86_400 > cut as i64));
    }
    let files_skipped_window = before - files.len();

    let mut by_room: BTreeMap<String, Vec<ChatRow>> = BTreeMap::new();
    let mut seen_id: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    let mut seen_unsigned: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    let mut torn_records = 0usize;
    let mut orphan_lines = 0usize;
    let mut outside_window = 0usize;
    let mut repeats = 0usize;
    let retired = retired_through(&jdir);
    // Each journaled room or lane and the one its rows go to (`lane_now`).
    let mut lanes: BTreeMap<String, String> = BTreeMap::new();
    let mut keep = |room: String, row: ChatRow| {
        let room = lanes.entry(room).or_insert_with_key(|lane| lane_now(store, lane, now_s as i64)).clone();
        if retired.get(&room).is_some_and(|through| row.ts <= *through) {
            return;
        }
        if let Some(cut) = cutoff_ts.as_deref() {
            if is_rfc3339_ts(&row.ts) && row.ts.as_str() < cut {
                outside_window += 1;
                return;
            }
        }
        let id_key = row.id.as_deref().filter(|id| !id.is_empty()).map(str::to_owned);
        let unsigned_key = row.ksig.is_none().then(|| {
            let clean_text = row.text.as_deref().map(|t| strip_journal_tail(t).0).unwrap_or("");
            format!("{}|{}|{}", row.ts, row.from, clean_text)
        });
        let rows = by_room.entry(room.clone()).or_default();
        let ids = seen_id.entry(room.clone()).or_default();
        let unsigned = seen_unsigned.entry(room).or_default();
        if let Some(ref id) = id_key {
            if let Some(&idx) = ids.get(id) {
                repeats += 1;
                // Keep the latest copy on a repeated signed/id-bearing row (newest `(ts, ksig.at)`,
                // breaking ties in favor of the later-seen record).
                let new_ord = (row.ts.as_str(), row.ksig.as_ref().and_then(|k| k.at));
                let cur_ord = (rows[idx].ts.as_str(), rows[idx].ksig.as_ref().and_then(|k| k.at));
                if new_ord >= cur_ord {
                    rows[idx] = row;
                }
                return;
            }
        }
        if let Some(ref ukey) = unsigned_key {
            if let Some(&idx) = unsigned.get(ukey) {
                repeats += 1;
                // Prefer the copy that carries an event id if the earlier copy lacked one.
                if id_key.is_some() && rows[idx].id.is_none() {
                    if let Some(ref id) = id_key {
                        ids.insert(id.clone(), idx);
                    }
                    rows[idx] = row;
                }
                return;
            }
        }
        let idx = rows.len();
        rows.push(row);
        if let Some(id) = id_key {
            ids.insert(id, idx);
        }
        if let Some(ukey) = unsigned_key {
            unsigned.insert(ukey, idx);
        }
    };

    for path in &files {
        let mut read = JournalLines::open(path)?;
        let mut lines = read.by_ref().peekable();
        let framed = lines.peek().is_some_and(|l| l == JFRAME_HEAD);
        if framed {
            lines.next();
        }

        let mut cur_ts: Option<String> = None;
        let mut cur_room: Option<String> = None;
        let mut cur_body: Vec<String> = Vec::new();
        let mut cur_raw: Vec<String> = Vec::new();

        let flush_unframed =
            |cur_ts: &mut Option<String>,
             cur_room: &mut Option<String>,
             cur_body: &mut Vec<String>,
             cur_raw: &mut Vec<String>,
             keep: &mut dyn FnMut(String, ChatRow)| {
                if let (Some(ts), Some(room)) = (cur_ts.take(), cur_room.take()) {
                    let row = decode_record_to_row(&ts, cur_body);
                    keep(room, row);
                }
                cur_body.clear();
                cur_raw.clear();
            };

        for line in lines {
            let line = line.as_str();
            if is_gap_line(line) {
                if framed && cur_ts.is_some() {
                    torn_records += 1;
                    cur_ts = None;
                    cur_room = None;
                    cur_body.clear();
                    cur_raw.clear();
                } else {
                    flush_unframed(
                        &mut cur_ts,
                        &mut cur_room,
                        &mut cur_body,
                        &mut cur_raw,
                        &mut keep,
                    );
                }
                continue;
            }

            if framed {
                if let Some(got_hex) = is_jend_line(line) {
                    if let (Some(ts), Some(room)) = (cur_ts.take(), cur_room.take()) {
                        let raw_joined = cur_raw.join("\n");
                        let want_hex = jrec_digest(raw_joined.as_bytes());
                        if want_hex == got_hex {
                            let row = decode_record_to_row(&ts, &cur_body);
                            keep(room, row);
                        } else {
                            torn_records += 1;
                        }
                    } else {
                        torn_records += 1;
                    }
                    cur_body.clear();
                    cur_raw.clear();
                    continue;
                }
            }

            if let Some((ts, room, first_body)) = parse_header_line(line) {
                if framed && cur_ts.is_some() {
                    // Previous framed record was never closed before a new header -> torn!
                    torn_records += 1;
                    cur_body.clear();
                    cur_raw.clear();
                } else if !framed {
                    flush_unframed(
                        &mut cur_ts,
                        &mut cur_room,
                        &mut cur_body,
                        &mut cur_raw,
                        &mut keep,
                    );
                }
                cur_ts = Some(ts);
                cur_room = Some(room);
                cur_body.push(first_body);
                cur_raw.push(line.to_string());
            } else if cur_ts.is_some() {
                cur_body.push(line.to_string());
                cur_raw.push(line.to_string());
            } else if !line.trim().is_empty() {
                orphan_lines += 1;
            }
        }

        // A journal that does not read to its end restores nothing, as a whole read that failed restored nothing.
        if let Some(e) = read.fault.take() {
            return Err(ChatError::Io(e));
        }

        // End of file handling.
        if cur_ts.is_some() {
            if framed {
                torn_records += 1;
            } else {
                flush_unframed(
                    &mut cur_ts,
                    &mut cur_room,
                    &mut cur_body,
                    &mut cur_raw,
                    &mut keep,
                );
            }
        }
    }

    drop(keep);

    let mut rows_restored = 0usize;
    let mut live_rows_kept = 0usize;
    let mut rooms_restored = 0usize;
    let mut rooms_skipped = 0usize;
    let mut rooms_lock_refused: Vec<String> = Vec::new();
    // Restored lanes no seat held a position in.
    let mut unplaced: Vec<String> = Vec::new();
    let mut updates: BTreeMap<String, FlushMark> = BTreeMap::new();
    let mut cursors = crate::rotate::Reanchored::default();
    // One listing of the cursor directory for the whole restore: a room written over a live file is listed again under its
    // locks, so a cursor a reader minted on it meanwhile moves too; one minted for a room left as it stands is on its file
    // already. A listing per skipped room made a repeated `--apply` read the whole directory once per room.
    let mut listed = crate::rotate::cursors_by_room(store)?;
    let mut unreadable: Vec<PathBuf> = Vec::new();
    let since = crate::rotate::reach_since(store, now_s);
    let kept = crate::positionkeep::kept_at(store).unwrap_or_else(|| {
        let newest = by_room.values().flatten().filter_map(|r| crate::readop::parse_ts_epoch(&r.ts)).filter(|at| *at <= now_s as i64).max().unwrap_or(0);
        crate::store::format_unix_ts((newest - crate::store::ChatStore::POSITIONS_KEEP_EVERY_S).max(0) as u64)
    });
    // fail-open-allow: marks nobody can read keep no room from coming back; the positions go by their `ct`, the load below says it
    let last_marks = load_flush_marks(store).unwrap_or_default();
    for (room, rows) in &mut by_room {
        // Rows of two names of one lane were journaled lane by lane: put them back in the order they were said.
        let older: Vec<&String> = lanes.iter().filter(|(was, now)| *now == room && *was != room).map(|(was, _)| was).collect();
        if !older.is_empty() {
            rows.sort_by(|a, b| a.ts.cmp(&b.ts));
        }
        let path = store.room_path(room);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let Ok(_room_lock) = store.room_lock(room) else {
            rooms_lock_refused.push(room.clone());
            continue;
        };
        // The room's cursor-transaction lock after the room lock (redact's order): the cursors move beside the install.
        let Ok(_cursor_lock) = crate::cursor::lock_room(store, room) else {
            rooms_lock_refused.push(room.clone());
            continue;
        };
        let live = read_room_all(store, room)?;
        let marker_id = crate::wake::marker_id(&slug(room));
        if live.iter().any(|r| r.id.as_deref() == Some(marker_id.as_str()) && r.from == "journal") {
            // A retried restore: the room came back, but a cursor put back since may still name the file the wipe took.
            rooms_skipped += 1;
            cursors.add(settle_cursors(store, listed.remove(&slug(room)).unwrap_or_default(), room, &path, &since, &mut unreadable)?);
            continue;
        }
        // A row a lane under an older name still holds live is not said a second time.
        let mut held = Vec::new();
        for was in older {
            held.extend(read_room_all(store, was)?);
        }
        let live_ids: BTreeSet<&str> = live.iter().chain(&held).filter_map(|r| r.id.as_deref()).collect();
        let fresh: Vec<&ChatRow> =
            rows.iter().filter(|r| r.id.as_deref().is_none_or(|id| !live_ids.contains(id))).collect();
        if fresh.is_empty() {
            rooms_skipped += 1;
            cursors.add(settle_cursors(store, listed.remove(&slug(room)).unwrap_or_default(), room, &path, &since, &mut unreadable)?);
            continue;
        }
        let newest = fresh.iter().map(|r| r.ts.as_str()).max().unwrap_or("1970-01-01T00:00:00Z");
        let marker = restore_marker(room, &jdir, newest, last_before(&fresh, &kept)?.as_deref())?;
        let mut out = Vec::new();
        for row in &fresh {
            out.extend_from_slice(&serde_json::to_vec(row)?);
            out.push(b'\n');
        }
        out.extend_from_slice(&serde_json::to_vec(&marker)?);
        out.push(b'\n');
        // fail-open-allow: an absent room is an empty one; any other read error returns, and the room is not written
        let (live_raw, live_at) = match fs::read(&path) {
            Ok(b) => (b, fs::metadata(&path).ok().map(|m| (m.dev(), m.ino()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Vec::new(), None),
            Err(e) => return Err(ChatError::Io(e)),
        };
        let shift = live_at.map(|old| crate::rotate::Shift { old, map: crate::rotate::Offsets::shifted(&live_raw, out.len() as u64) });
        out.extend_from_slice(&live_raw);
        if !live_raw.is_empty() && !live_raw.ends_with(b"\n") {
            out.push(b'\n');
        }
        // The room's new file and every cursor of the room on it, in one cursor transaction: a cursor put back from the
        // durable copy names the inode the reboot took, and the live file's cursors stand above rows this write moves down.
        let names = if live_at.is_some() { crate::cursor::entries(store, room)? } else { listed.remove(&slug(room)).unwrap_or_default() };
        if names.is_empty() && room.starts_with(DM_PREFIX) {
            unplaced.push(room.clone());
        }
        let closed = last_marks.get(room).and_then(|m| m.extra.get(RESTORED_TO)).and_then(serde_json::Value::as_str);
        let plan = crate::rotate::reanchor_plan(names, &out, None, shift.as_ref(), &since, closed)?;
        install_room(store, room, &path, &out, &plan, shift.as_ref())?;
        cursors.add(plan.counts);
        unreadable.extend(plan.unreadable);
        // The mark ends at the marker, taken under the same lock: the restored rows are the journal's own, and every live row
        // below it (a row posted before the restore ran was in no journal yet) is journaled by the next flush.
        let last = fresh.iter().rev().find(|r| r.id.as_deref() != Some(marker_id.as_str()));
        let key = last.map(|r| restored_key(r)).transpose()?;
        let extra = key.map(|key| (RESTORED_TO.to_owned(), key.into())).into_iter().collect();
        updates.insert(room.clone(), FlushMark { n: fresh.len() + 1, tail: Some(row_fingerprint(&marker)?), extra });
        rows_restored += fresh.len();
        live_rows_kept += live.len();
        rooms_restored += 1;
    }

    // A lane its seat held no place in: rows younger than `reach_max_age_s` (72 h) are told once, older history is nobody's
    // news. Outside the loop's locks, which the cursor commit takes itself.
    for seat in crate::roster::roster_checked_shared(store).0.keys() {
        for lane in unplaced.iter().filter(|lane| crate::store::is_lane_of(lane, seat)) {
            crate::rotate::place_since(store, lane, seat, &since)?;
        }
    }

    let isolated = write_refusal(store);
    if isolated.is_none() {
        let _held = flush_state_lock(store)?;
        let mut marks = load_flush_marks(store)?;
        let changed = !updates.is_empty();
        marks.extend(updates);
        if changed {
            save_flush_marks(store, &marks)?;
        }
    }

    let sentinel_written = rooms_lock_refused.is_empty();
    if sentinel_written {
        atomic_write(&store.restored_sentinel(), format!("{}\n", now_ts()).as_bytes())?;
    }

    Ok(RestoreReport {
        files_read: files.len(),
        files_skipped_window,
        rooms_restored,
        rows_restored,
        live_rows_kept,
        rooms_skipped,
        rooms_lock_refused,
        rows_outside_window: outside_window,
        repeated_records: repeats,
        torn_records,
        orphan_lines,
        isolated,
        sentinel_written,
        cursors_reanchored: cursors.anchored,
        cursors_at_start: cursors.start,
        cursors_shifted: cursors.shifted,
        cursors_rewound: cursors.rewound,
        cursors_wake_at_marker: cursors.wake_at_marker,
        cursors_unreadable: cursors.unreadable,
        cursors_unreadable_paths: unreadable.iter().take(UNREADABLE_NAMED).map(|p| p.display().to_string()).collect(),
    })
}

fn lane_now(store: &ChatStore, lane: &str, now: i64) -> String {
    let target = store.resolve_dm_target(lane).unwrap_or_else(|_| lane.to_owned());
    let name = target.strip_prefix(DM_PREFIX).and_then(|rest| rest.rsplit_once('-')).map(|(name, _)| name);
    let held = name.filter(|name| dm_room(name) == target).and_then(|name| crate::roster::resolve_live_seat(store, name, now));
    held.map_or(target, |seat| dm_room(&seat))
}

/// How many unreadable cursor files a restore's report names (it counts them all).
const UNREADABLE_NAMED: usize = 20;

/// Write `body` as `room`'s new file beside it, then install it on the cursor transaction that puts the room's cursors on
/// it (`window_retention`'s order): a failed transaction leaves the old file and the old cursors, and the restore fails.
fn install_room(store: &ChatStore, room: &str, path: &Path, body: &[u8], plan: &crate::rotate::Plan, shift: Option<&crate::rotate::Shift>) -> Result<()> {
    if plan.is_empty() {
        return atomic_write(path, body);
    }
    let next = path.with_extension(format!("restore.{}.next", std::process::id()));
    let _ = fs::remove_file(&next);
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        let mut fh = fleetd_infra::fs::open_no_follow(&next, &mut opts, false)?;
        fh.write_all(body)?;
        fh.sync_all()?;
    }
    let st = fs::metadata(&next)?;
    let images = plan.images((st.dev(), st.ino()), shift);
    let dir = path.parent().map(Path::to_path_buf);
    let install = || -> std::io::Result<()> {
        fs::rename(&next, path)?;
        if let Some(dir) = dir.as_deref() {
            // The rename is the install and has landed: a directory fsync that fails (tmpfs, the bus) cannot undo it, and
            // failing here would roll the cursors back onto the file the rename replaced.
            let _ = fleetd_infra::fs::sync_dir(dir);
        }
        Ok(())
    };
    if !crate::cursor::commit_with_finish(store, images, &install) {
        let _ = fs::remove_file(&next);
        return Err(ChatError::FlushFault(format!("cannot restore {room}: the cursor transaction refused the install")));
    }
    Ok(())
}

/// A room the restore did not rewrite: any cursor of it still naming another file (the one a reboot took) is put on the
/// room's file by its row key, or at its start when the row is gone. The room's bytes are never written here.
fn settle_cursors(store: &ChatStore, names: Vec<crate::cursor::CursorName>, room: &str, path: &Path, since: &str, unreadable: &mut Vec<PathBuf>) -> Result<crate::rotate::Reanchored> {
    let body = match fleetd_infra::fs::read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(ChatError::Io(e)),
    };
    let st = fs::metadata(path)?;
    let here = (st.dev(), st.ino());
    let plan = crate::rotate::reanchor_plan(names, &body, Some(here), None, since, None)?;
    unreadable.extend(plan.unreadable.iter().cloned());
    if plan.is_empty() {
        return Ok(plan.counts);
    }
    let images = plan.images(here, None);
    if !crate::cursor::commit_with_finish(store, images, &|| Ok(())) {
        return Err(ChatError::FlushFault(format!("cannot settle {room}'s cursors: the cursor transaction refused")));
    }
    Ok(plan.counts)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RowHomeEntry {
    ts: String,
    room: String,
    dropped_rows: usize,
    first_kept_ts: Option<String>,
}

/// Only seed `CleanRoom::settled_stamp` when every kept row is already flushed and the settled stat
/// still points at the newly installed `(dev, ino)` with exact size `mark_end_offset`.
fn settled_seed_stamp(
    settled: Option<Stamp>,
    new_dev_ino: DevIno,
    mark_end_offset: u64,
    all_kept_flushed: bool,
) -> Option<Stamp> {
    all_kept_flushed
        .then(|| settled.filter(|s| (s.0, s.1) == new_dev_ino && s.2 == mark_end_offset))
        .flatten()
}

/// RAM window retention: trims only the journal-proven prefix of `room`, records
/// `rowhome`, remaps seat cursors, prunes acks for dropped rows, and updates
/// `.chat-flush.json`.
pub fn window_retention(
    store: &ChatStore,
    room: &str,
    keep_last: usize,
) -> Result<RetentionReport> {
    window_retention_with(store, room, |rows| rows.len().saturating_sub(keep_last))
}

pub fn window_retention_before(
    store: &ChatStore,
    room: &str,
    floor: f64,
) -> Result<RetentionReport> {
    window_retention_with(store, room, |rows| {
        rows.iter()
            .position(|r| {
                !crate::meld::meeting::row_time(Some(r.ts.as_str()))
                    .map(|e| (e as f64) < floor)
                    .unwrap_or(false)
            })
            .unwrap_or(rows.len())
    })
}

fn window_retention_with(
    store: &ChatStore,
    room: &str,
    want_drop_fn: impl FnOnce(&[ChatRow]) -> usize,
) -> Result<RetentionReport> {
    let resolved = store.resolve_dm_target(room)?;
    if let Some(why) = write_refusal(store) {
        return Err(ChatError::FlushFault(why));
    }
    // The room and its mark are rebased with no flush between the two.
    let _flush_lock = flush_state_lock(store)?;
    // The posters' own lock, from the read to the install: a row appended between the two would go to the file the rename
    // replaces and stand nowhere. Room lock, then cursor lock: `restore_journal`'s and redact's order.
    let _append_lock = store.room_lock(&resolved)?;
    let _room_lock = crate::cursor::lock_room(store, &resolved)?;
    let path = store.room_path(&resolved);
    let (original_bytes, _, old_st) = fleetd_infra::fs::read_no_follow_meta(&path, u64::MAX, false)?;
    let old = (old_st.dev(), old_st.ino());
    // Parse rows with their exact byte spans in `original_bytes`, tracking any torn or
    // undecodable lines separately so blank/torn lines never shift the cut byte or cursor
    // remapping, torn lines inside `[0..cut_byte)` are set aside whole beside the room before
    // install, and raw bytes past `cut_byte` (including any torn line past `mark.n`) stay verbatim.
    let parsed = parse_room_spans(&original_bytes);
    let rows = parsed.rows;
    let row_spans = parsed.row_spans;
    let corrupt_spans = parsed.corrupt_spans;
    let original_rows = rows.len();

    let mut marks = load_flush_marks(store)?;
    let Some(mark) = marks.get(&resolved).cloned() else {
        return Err(ChatError::FlushFault(format!(
            "cannot rotate {resolved}: no journal flush mark in {FLUSH_MARKS_FILE}"
        )));
    };
    if mark.n == 0 || mark.n > rows.len() {
        return Err(ChatError::FlushFault(format!(
            "cannot rotate {resolved}: flush mark n={} out of range for {} rows",
            mark.n,
            rows.len()
        )));
    }
    let tail_fp = row_fingerprint(&rows[mark.n - 1])?;
    if mark.tail.as_deref() != Some(tail_fp.as_str()) {
        return Err(ChatError::FlushFault(format!(
            "cannot rotate {resolved}: flush mark tail mismatch (unflushed rewrite)"
        )));
    }

    let want_drop = want_drop_fn(&rows).min(original_rows);
    // Never cut past the journal-proven prefix `mark.n`.
    let dropped_rows = want_drop.min(mark.n);
    let cut_byte = if dropped_rows == 0 {
        0
    } else {
        row_spans[dropped_rows - 1].1
    };
    let min_drop = store.room_window_min_drop_bytes;
    if dropped_rows == 0 || cut_byte < min_drop {
        return Ok(RetentionReport {
            room: resolved,
            original_rows,
            dropped_rows: 0,
            kept_rows: original_rows,
            cursors_remapped: 0,
            acks_pruned: 0,
            torn_quarantined: 0,
            torn_path: None,
        });
    }

    let to_quarantine: Vec<(u64, u64)> = corrupt_spans
        .iter()
        .copied()
        .filter(|&(start, _)| start < cut_byte)
        .collect();
    let has_corrupt_tail = corrupt_spans.iter().any(|&(start, _)| start >= cut_byte);

    // 0. Quarantine any torn/undecodable lines in the dropped prefix whole into
    //    `<journal_dir>/torn/<room>.torn` on disk (fsynced, mode 0o600, no symlink follow,
    //    idempotent on retry) BEFORE touching rowhome or installing the trim, so a crash,
    //    tmpfs reboot, or symlink refusal loses zero bytes.
    let torn_file = torn_path(store, &resolved);
    let torn_quarantined = quarantine_torn_lines(store, &torn_file, &original_bytes, &to_quarantine)?;
    let quarantined_path = (torn_quarantined > 0).then(|| torn_file.display().to_string());

    let dropped_ids: BTreeSet<String> = rows[..dropped_rows]
        .iter()
        .filter_map(|r| r.id.clone())
        .collect();
    let kept = &rows[dropped_rows..];

    // 1. Record rowhome metadata.
    let rh_entry = RowHomeEntry {
        ts: now_ts(),
        room: resolved.clone(),
        dropped_rows,
        first_kept_ts: kept.first().map(|r| r.ts.clone()),
    };
    atomic_write(
        &store.state_path(ROWHOME_FAMILY, &format!("{}.json", slug(&resolved))),
        &serde_json::to_vec(&rh_entry)?,
    )?;
    let cut_ids: Vec<String> = rows[..dropped_rows]
        .iter()
        .filter_map(|r| r.id.clone())
        .collect();
    let _ = crate::rotate::remember_rowhome(store, &resolved, &cut_ids);
    let cut_refs: Vec<crate::rotate::RowRef> = rows[..dropped_rows]
        .iter()
        .filter(|r| r.react.is_none())
        .map(|r| crate::rotate::RowRef {
            id: r.id.clone(),
            ts: r.ts.clone(),
            from: r.from.clone(),
        })
        .collect();
    let _ = crate::rotate::remember_rowhome_refs(store, &resolved, &cut_refs);

    // 2. Write the verbatim kept tail `&original_bytes[cut_byte..]` to a sibling and stage the
    //    install, so cursors remap by exact `-cut_byte` and any bytes past the mark stay intact.
    let new_mark_n = mark.n.saturating_sub(dropped_rows);
    let (mark_tail_span, mark_end_offset) = if new_mark_n > 0 {
        let (tail_start, tail_end, tail_terminated) = row_spans[mark.n - 1];
        let new_start = tail_start - cut_byte;
        let new_end = tail_end - cut_byte;
        (tail_terminated.then_some((new_start, new_end - new_start)), new_end)
    } else {
        (None, 0)
    };
    let retained_starts: Vec<u64> = row_spans[dropped_rows..]
        .iter()
        .map(|&(start, _, _)| start)
        .collect();
    let next = path.with_extension(format!("rotation.{}.next", std::process::id()));
    let _ = fs::remove_file(&next);
    {
        use std::io::Write;
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        let mut fh = fleetd_infra::fs::open_no_follow(&next, &mut opts, false)?;
        fh.write_all(&original_bytes[cut_byte as usize..])?;
        fh.sync_all()?;
    }
    let new_st = fs::metadata(&next)?;
    let new = (new_st.dev(), new_st.ino());
    let dir = path.parent().map(|p| p.to_path_buf());
    let next_for_install = next.clone();
    let path_for_install = path.clone();
    let install = move || -> std::io::Result<()> {
        fs::rename(&next_for_install, &path_for_install)?;
        if let Some(dir) = dir.as_deref() {
            let _ = fleetd_infra::fs::sync_dir(dir);
        }
        Ok(())
    };

    // 3. Remap cursors for this room, beside the install, in one cursor transaction. Each kept row's start on the old file
    // offsets back by the cut on the new one; a cursor naming the old generation moves with it, and any other stands.
    let (committed, cursors_remapped) = crate::rotate::remap_cursors(
        store,
        &resolved,
        old,
        cut_byte,
        new,
        &retained_starts,
        &install,
    )?;
    if !committed {
        let _ = fs::remove_file(&next);
        return Err(ChatError::FlushFault(format!(
            "cannot rotate {resolved}: the cursor transaction refused the install"
        )));
    }
    let _ = crate::rotate::record_reborn(store, &resolved, old, new, cut_byte);

    // 4. Prune acks referencing dropped row IDs. A trim that fails keeps every record; the cut stands.
    let acks_pruned = crate::pending::trim_acks(store, &resolved, &dropped_ids).unwrap_or(0);

    // 5. Update flush mark to match remaining flushed prefix and seed FLUSH_CLEAN so the next
    //    `log_flush` uses O(delta) `try_incremental_read` instead of re-reading the kept room whole.
    rebase_flush_mark_after_cut(
        store,
        &mut marks,
        CutMarkRebase {
            resolved: &resolved,
            path: &path,
            new,
            kept,
            new_mark_n,
            has_corrupt_tail,
            mark_tail_span,
            mark_end_offset,
        },
    )?;

    Ok(RetentionReport {
        room: resolved,
        original_rows,
        dropped_rows,
        kept_rows: kept.len(),
        cursors_remapped,
        acks_pruned,
        torn_quarantined,
        torn_path: quarantined_path,
    })
}

/// Set aside all torn/undecodable lines in `room` whole into `<journal_dir>/torn/...` (disk-durable,
/// mode `0o600`, no symlinks, fsynced, idempotent) and rewrite `room` keeping every valid row
/// byte-for-byte verbatim, remapping cursors via per-line [`crate::rotate::Offsets`], moving
/// delivery receipts if present, and rebasing `.chat-flush.json` + seeding `FLUSH_CLEAN`.
///
/// Used by `flushwatch::Pass` so rooms that are never window-cut (under the 2 MiB size cap,
/// standing rooms, `chat.room_window_s <= 0`, or rooms whose tear sits in the kept/in-window
/// region) clear their tear on the pass instead of staying degraded and re-reading whole every 180 s.
pub fn quarantine_room_torn_lines(store: &ChatStore, room: &str) -> Result<RetentionReport> {
    let resolved = store.resolve_dm_target(room)?;
    if let Some(why) = write_refusal(store) {
        return Err(ChatError::FlushFault(why));
    }
    // Strict global lock order: `flush_state_lock` < `room_lock` < `cursor::lock_room`.
    let _flush_lock = flush_state_lock(store)?;
    let _append_lock = store.room_lock(&resolved)?;
    let _room_lock = crate::cursor::lock_room(store, &resolved)?;
    let path = store.room_path(&resolved);
    let (original_bytes, _, old_st) = fleetd_infra::fs::read_no_follow_meta(&path, u64::MAX, false)?;
    let old = (old_st.dev(), old_st.ino());
    let parsed = parse_room_spans(&original_bytes);
    let rows = parsed.rows;
    let row_spans = parsed.row_spans;
    let corrupt_spans = parsed.corrupt_spans;
    let original_rows = rows.len();

    if corrupt_spans.is_empty() {
        return Ok(RetentionReport {
            room: resolved,
            original_rows,
            dropped_rows: 0,
            kept_rows: original_rows,
            cursors_remapped: 0,
            acks_pruned: 0,
            torn_quarantined: 0,
            torn_path: None,
        });
    }

    let mut marks = load_flush_marks(store)?;
    let new_mark_n = if rows.is_empty() {
        0
    } else {
        let Some(mark) = marks.get(&resolved).cloned() else {
            return Err(ChatError::FlushFault(format!(
                "cannot quarantine torn lines in {resolved}: no journal flush mark in {FLUSH_MARKS_FILE}"
            )));
        };
        if mark.n == 0 || mark.n > rows.len() {
            return Err(ChatError::FlushFault(format!(
                "cannot quarantine torn lines in {resolved}: flush mark n={} out of range for {} rows",
                mark.n,
                rows.len()
            )));
        }
        let tail_fp = row_fingerprint(&rows[mark.n - 1])?;
        if mark.tail.as_deref() != Some(tail_fp.as_str()) {
            return Err(ChatError::FlushFault(format!(
                "cannot quarantine torn lines in {resolved}: flush mark tail mismatch (unflushed rewrite)"
            )));
        }
        mark.n
    };

    // 0. Persist all torn/undecodable lines whole on disk beside the journal BEFORE rewriting the room.
    let torn_file = torn_path(store, &resolved);
    let torn_quarantined = quarantine_torn_lines(store, &torn_file, &original_bytes, &corrupt_spans)?;
    let quarantined_path = Some(torn_file.display().to_string());

    // 1. Assemble the clean room bytes keeping every valid row (and blank line) verbatim, while
    //    recording exact per-line Offsets so every cursor and receipt maps onto the new file.
    let mut new_bytes = Vec::with_capacity(original_bytes.len());
    let mut off = crate::rotate::Offsets {
        old_starts: Vec::new(),
        old_ends: Vec::new(),
        new_starts: Vec::new(),
        new_ends: Vec::new(),
        old_size: original_bytes.len() as u64,
        new_size: 0,
    };
    let mut kept_for_receipts: Vec<(String, u64, u64)> = Vec::new();
    let mut mark_tail_span: Option<RowSpan> = None;
    let mut mark_end_offset: u64 = 0;
    let mut corrupt_idx = 0usize;
    let mut row_idx = 0usize;
    let mut offset: u64 = 0;
    for chunk in original_bytes.split_inclusive(|&b| b == b'\n') {
        let start = offset;
        let end = start + chunk.len() as u64;
        offset = end;
        if corrupt_spans.get(corrupt_idx) == Some(&(start, end)) {
            corrupt_idx += 1;
            off.old_starts.push(start);
            off.old_ends.push(end);
            off.new_starts.push(off.new_size);
            off.new_ends.push(off.new_size);
            continue;
        }
        let ns = off.new_size;
        new_bytes.extend_from_slice(chunk);
        off.new_size += chunk.len() as u64;
        off.old_starts.push(start);
        off.old_ends.push(end);
        off.new_starts.push(ns);
        off.new_ends.push(off.new_size);
        if row_spans
            .get(row_idx)
            .is_some_and(|&(rs, re, _)| rs == start && re == end)
        {
            if let Some(id) = rows[row_idx].id.as_deref().filter(|s| !s.is_empty()) {
                kept_for_receipts.push((id.to_string(), start, ns));
            }
            if new_mark_n > 0 && row_idx + 1 == new_mark_n {
                let terminated = row_spans[row_idx].2;
                mark_tail_span = terminated.then_some((ns, off.new_size - ns));
                mark_end_offset = off.new_size;
            }
            row_idx += 1;
        }
    }

    // 2. Write clean room to a sibling temp file, fsync, and stage delivery receipts if present.
    let next = path.with_extension(format!("tornheal.{}.next", std::process::id()));
    let _ = fs::remove_file(&next);
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true).mode(0o600);
        let mut fh = fleetd_infra::fs::open_no_follow(&next, &mut opts, false)?;
        fh.write_all(&new_bytes)?;
        fh.sync_all()?;
    }
    let new_st = fs::metadata(&next)?;
    let new = (new_st.dev(), new_st.ino());
    let receipts = crate::rotate::Receipts {
        root: store.chat_dir.join(crate::rotate::RECEIPTS_DIR),
        room: &resolved,
    };
    let marked = receipts.present();
    let retained_receipts: Vec<(String, String, String)> = if marked {
        kept_for_receipts
            .iter()
            .map(|(id, os, ns)| {
                (
                    id.clone(),
                    crate::cursor::occurrence(old.0, old.1, *os),
                    crate::cursor::occurrence(new.0, new.1, *ns),
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    if marked && !receipts.stage(&retained_receipts) {
        let _ = fs::remove_file(&next);
        return Err(ChatError::FlushFault(format!(
            "cannot quarantine torn lines in {resolved}: could not stage delivery receipts"
        )));
    }
    let dir = path.parent().map(Path::to_path_buf);
    let next_for_install = next.clone();
    let path_for_install = path.clone();
    let install = move || -> std::io::Result<()> {
        fs::rename(&next_for_install, &path_for_install)?;
        if let Some(dir) = dir.as_deref() {
            let _ = fleetd_infra::fs::sync_dir(dir);
        }
        Ok(())
    };

    // 3. Remap every cursor of this room beside the install in one cursor transaction.
    let (committed, cursors_remapped) = match crate::rotate::remap_cursors_with_offsets(
        store, &resolved, old, new, &off, &install,
    ) {
        Ok(res) => res,
        Err(e) => {
            let _ = fs::remove_file(&next);
            if marked {
                receipts.rollback(&retained_receipts);
            }
            return Err(e);
        }
    };
    if !committed {
        let _ = fs::remove_file(&next);
        if marked {
            receipts.rollback(&retained_receipts);
        }
        return Err(ChatError::FlushFault(format!(
            "cannot quarantine torn lines in {resolved}: the cursor transaction refused the install"
        )));
    }
    if marked {
        receipts.finish(&retained_receipts);
    }

    // 4. Rebase flush mark and seed FLUSH_CLEAN so the next log_flush is clean and O(delta).
    rebase_flush_mark_after_cut(
        store,
        &mut marks,
        CutMarkRebase {
            resolved: &resolved,
            path: &path,
            new,
            kept: &rows,
            new_mark_n,
            has_corrupt_tail: false,
            mark_tail_span,
            mark_end_offset,
        },
    )?;

    Ok(RetentionReport {
        room: resolved,
        original_rows,
        dropped_rows: 0,
        kept_rows: rows.len(),
        cursors_remapped,
        acks_pruned: 0,
        torn_quarantined,
        torn_path: quarantined_path,
    })
}

#[cfg(test)]
mod ledger_stream_tooth {
    use super::*;
    use crate::teeth::{peak, tooth_ledger, TOOTH_PEAK_MAX};

    fn dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("fleet-ledger-tooth-chat-journal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// One kilobyte that is no JSON row.
    fn line() -> Vec<u8> {
        format!("{}\n", "t".repeat(1023)).into_bytes()
    }

    #[test]
    fn a_64_mib_journal_restores_a_line_at_a_time() {
        let d = dir();
        let store = ChatStore::new(d.join("chat"), d.join("global"));
        let n = tooth_ledger(&store.journal_dir().join("chat-2026-12-07.log"), &line()).unwrap();
        let (got, held) = peak(|| restore_journal(&store).unwrap());
        assert_eq!((got.files_read, got.rows_restored, got.orphan_lines), (1, 0, n));
        assert!(held < TOOTH_PEAK_MAX, "restore_journal held {held} bytes over a 64 MiB journal");
        std::fs::remove_dir_all(&d).unwrap();
    }
}

#[cfg(test)]
mod flush_crash_tooth {
    //! A front killed between a flush's journal append and its marks journals each row once on the next flush: the
    //! journal itself says what it holds.
    use super::*;

    fn store(tag: &str) -> (PathBuf, ChatStore) {
        let d = std::env::temp_dir().join(format!("fleet-flush-crash-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("chat")).unwrap();
        let store = ChatStore::new(d.join("chat"), d.join("global"));
        (d, store)
    }

    fn post(store: &ChatStore, id: &str, text: &str) {
        let row = serde_json::json!({"id": id, "ts": "2026-12-11T13:45:53Z", "from": "upstream-watch", "text": text});
        let mut f = OpenOptions::new().create(true).append(true).open(store.chat_dir.join("ops.jsonl")).unwrap();
        f.write_all(format!("{row}\n").as_bytes()).unwrap();
    }

    fn journal(store: &ChatStore) -> String {
        fs::read_to_string(store.journal_dir().join(format!("chat-{}.log", today_utc_date()))).unwrap_or_default()
    }

    #[test]
    fn critical_sync_failure_retries_the_original_frame_even_after_midnight() {
        let (d, store) = store("critical-sync");
        post(&store, "00000002a89b", "before midnight");
        let row: ChatRow = serde_json::from_slice(&fs::read(store.room_path("ops")).unwrap()).unwrap();
        durable::FAIL_SYNC.set(true);
        assert!(journal_posted(&store, "ops", &row, true).is_err());
        assert!(!journal_retry(&store, "ops").exists());
        let path = store.journal_dir().join(format!("chat-{}.log", today_utc_date()));
        let previous = store.journal_dir().join("chat-2026-12-11.log");
        fs::rename(&path, &previous).unwrap();
        fs::write(&path, format!("{JFRAME_HEAD}\n")).unwrap();
        read_to().lock().unwrap().insert(store.journal_dir(), journal_end(&path));
        assert!(journal_replayed(&store, "ops", &row).is_err());
        durable::FAIL_SYNC.set(false);
        journal_replayed(&store, "ops", &row).unwrap();
        assert_eq!(fs::read_to_string(previous).unwrap().matches("before midnight").count(), 1);
        assert!(!journal(&store).contains("before midnight"));
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn an_ordinary_gap_precedes_the_next_critical_post_once() {
        let (d, store) = store("ordinary-gap");
        fs::create_dir_all(store.journal_dir()).unwrap();
        let path = store.journal_dir().join(format!("chat-{}.log", today_utc_date()));
        fs::create_dir(&path).unwrap();
        let latest = || read_checked_with_tail(&store.room_path("ops")).unwrap().checked.rows.pop().unwrap();
        post(&store, "00000002a89b", "ordinary gap");
        journal_posted(&store, "ops", &latest(), false).unwrap();
        assert!(journal_retry(&store, "ops").exists());
        fs::remove_dir(&path).unwrap();
        fs::write(&path, format!("{JFRAME_HEAD}\nshort write")).unwrap();
        post(&store, "000000020df0", "critical follow-up");
        journal_posted(&store, "ops", &latest(), true).unwrap();
        journal_replayed(&store, "ops", &latest()).unwrap();
        let got = journal(&store);
        assert!(got.contains("short write\n"));
        assert!(got.find("ordinary gap").unwrap() < got.find("critical follow-up").unwrap());
        assert_eq!(got.matches("critical follow-up").count(), 1);
        assert!(!journal_retry(&store, "ops").exists());
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_flush_whose_marks_did_not_move_journals_no_row_twice() {
        let (d, store) = store("unmarked");
        post(&store, "00000002a89b", "before the first start");
        log_flush(&store, None, None).unwrap();
        fs::remove_file(marks_path(&store)).unwrap();
        post(&store, "000000020df0", "after the restart");
        read_to().lock().unwrap().remove(&store.journal_dir());
        assert_eq!(log_flush(&store, None, None).unwrap().rows_flushed, 2);
        let got = journal(&store);
        assert_eq!(got.matches("before the first start").count(), 1, "{got:?}");
        assert_eq!(got.matches("after the restart").count(), 1, "{got:?}");
        assert_eq!(load_flush_marks(&store).unwrap()["ops"].n, 2);
        fs::remove_dir_all(&d).unwrap();
    }

    // danger: lost-data: advancing past a quarantined room loses the evidence that its unmarked post was already journaled.
    #[test]
    fn restart_after_quarantined_retry_keeps_one_copy() {
        let (d, store) = store("quarantined-retry");
        post(&store, "00000002a89b", "earlier row");
        log_flush(&store, None, None).unwrap();
        post(&store, "000000020df0", "unmarked post");
        let row = read_checked_with_tail(&store.room_path("ops")).unwrap().checked.rows.pop().unwrap();
        journal_posted(&store, "ops", &row, true).unwrap();
        let retry = journal_retry(&store, "ops");
        fs::create_dir(&retry).unwrap(); // repair can read the room but cannot unlink the retry marker
        let failed = log_flush(&store, None, None).unwrap();
        assert!(failed.quarantined.contains_key("ops"));
        assert_eq!(load_flush_marks(&store).unwrap()["ops"].n, 1);
        assert_eq!(journal(&store).matches("unmarked post").count(), 1);
        fs::remove_dir(&retry).unwrap();
        read_to().lock().unwrap().remove(&store.journal_dir());
        flush_clean().lock().unwrap().remove(&store.room_path("ops"));
        log_flush(&store, None, None).unwrap();
        assert_eq!(load_flush_marks(&store).unwrap()["ops"].n, 2);
        assert_eq!(journal(&store).matches("unmarked post").count(), 1);
        fs::remove_dir_all(d).unwrap();
    }

    fn thread_rchar() -> u64 {
        let raw = fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
        raw.lines()
            .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
            .expect("rchar line")
    }

    #[test]
    fn a_new_process_reads_the_journal_past_the_kept_point_only() {
        let (d, store) = store("upto");
        post(&store, "00000002a89b", &"x".repeat(4 << 20));
        log_flush(&store, None, None).unwrap();
        post(&store, "000000020df0", "journaled, never marked");
        let marks = fs::read(marks_path(&store)).unwrap();
        let upto = fs::read(store.journal_dir().join(".chat-flush-upto.json")).unwrap_or_default();
        log_flush(&store, None, None).unwrap();
        fs::write(marks_path(&store), marks).unwrap();
        fs::write(store.journal_dir().join(".chat-flush-upto.json"), upto).unwrap();
        read_to().lock().unwrap().remove(&store.journal_dir());
        let before = thread_rchar();
        journaled_since(&store, &store.journal_dir().join(format!("chat-{}.log", today_utc_date()))).unwrap();
        let spent = thread_rchar() - before;
        assert!(spent < 64 * 1024, "a new process read {spent} B of a journal it had read");
        log_flush(&store, None, None).unwrap();
        assert_eq!(journal(&store).matches("journaled, never marked").count(), 1);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn unchanged_settled_rooms_are_skipped_without_rereading_on_repeat_log_flush() {
        let (d, store) = store("read-rate-skip");
        let payload = "x".repeat(2000);
        for r in 0..8 {
            let room_path = store.chat_dir.join(format!("room-{r:02}.jsonl"));
            let mut f = OpenOptions::new().create(true).truncate(true).write(true).open(&room_path).unwrap();
            for i in 0..100 {
                let row = serde_json::json!({
                    "id": format!("{r:04x}{i:08x}"),
                    "ts": "2026-12-11T13:45:53Z",
                    "from": "upstream-watch",
                    "text": payload,
                });
                f.write_all(format!("{row}\n").as_bytes()).unwrap();
            }
            f.flush().unwrap();
        }
        // Shift thread-local clock past statkey's 2s racy window so settled room stat proofs can be cached.
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let first = log_flush(&store, Some("2026-12-11"), None).unwrap();
        assert_eq!(first.rooms_flushed, 8);
        assert_eq!(first.rows_flushed, 800);

        // 3 subsequent unchanged flush passes: without stat-skip, 3 * 8 * ~210 KiB = ~5 MiB read;
        // with stat-skip, unchanged settled rooms are skipped with 0 room bytes read.
        let before = thread_rchar();
        for _ in 0..3 {
            let rep = log_flush(&store, Some("2026-12-11"), None).unwrap();
            assert_eq!(rep.rooms_ok, 8);
            assert_eq!(rep.rooms_flushed, 0);
            assert_eq!(rep.rows_flushed, 0);
        }
        let delta = thread_rchar().saturating_sub(before);
        assert!(
            delta < 512 * 1024,
            "3 unchanged log_flush passes over 8x210 KiB rooms read {delta} bytes (expected < 512 KiB)"
        );

        // Appending one row to room-00 must flush ONLY room-00 without re-reading the other 7 rooms.
        let mut f = OpenOptions::new().append(true).open(store.chat_dir.join("room-00.jsonl")).unwrap();
        let extra = serde_json::json!({"id": "0000ffffffff", "ts": "2026-12-11T13:45:54Z", "from": "upstream-watch", "text": "one new row"});
        f.write_all(format!("{extra}\n").as_bytes()).unwrap();
        f.flush().unwrap();
        let before_one = thread_rchar();
        let rep = log_flush(&store, Some("2026-12-11"), None).unwrap();
        let delta_one = thread_rchar().saturating_sub(before_one);
        assert_eq!(rep.rooms_ok, 8);
        assert_eq!(rep.rooms_flushed, 1);
        assert_eq!(rep.rows_flushed, 1);
        assert!(
            delta_one < 512 * 1024,
            "flushing 1 dirty room out of 8 read {delta_one} bytes (expected < 512 KiB)"
        );

        // Rewinding room-01's mark in .chat-flush.json must invalidate the skip cache and re-flush.
        let mut marks = load_flush_marks(&store).unwrap();
        marks.remove("room-01");
        save_flush_marks(&store, &marks).unwrap();
        let rewound = log_flush(&store, Some("2026-12-11"), None).unwrap();
        assert_eq!(rewound.rooms_flushed, 1);
        assert_eq!(rewound.rows_flushed, 100);

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn wave6_symlink_reads_fail_closed() {
        let (d, store) = store("wave6-symlink-reads");

        // 1. load_flush_marks must refuse a symlinked flush marks file.
        let real_marks = d.join("real-marks.json");
        fs::write(&real_marks, b"{}").unwrap();
        fs::create_dir_all(store.journal_dir()).unwrap();
        let mp = marks_path(&store);
        std::os::unix::fs::symlink(&real_marks, &mp).unwrap();
        assert!(
            load_flush_marks(&store).is_err(),
            "load_flush_marks must refuse a symlinked marks file"
        );
        fs::remove_file(&mp).unwrap();

        // 2. the ack trim must refuse a symlinked ack file.
        let real_acks = d.join("real-acks.jsonl");
        fs::write(&real_acks, b"").unwrap();
        let ap = store.ack_path("ops");
        if let Some(parent) = ap.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        std::os::unix::fs::symlink(&real_acks, &ap).unwrap();
        assert!(
            crate::pending::trim_acks(&store, "ops", &std::collections::BTreeSet::from(["x".to_string()])).is_err(),
            "trim_acks must refuse a symlinked ack file"
        );
        fs::remove_file(&ap).unwrap();

        // 3. window_retention_with must refuse a symlinked room file.
        let real_room = d.join("real-room.jsonl");
        let row = serde_json::json!({
            "id": "aa0000000001",
            "ts": "2026-12-17T00:00:00Z",
            "from": "alice",
            "text": "hello",
        });
        fs::write(&real_room, format!("{row}\n")).unwrap();
        let rp = store.room_path("ops");
        std::os::unix::fs::symlink(&real_room, &rp).unwrap();
        let parsed: ChatRow = serde_json::from_value(row).unwrap();
        let mut marks = BTreeMap::new();
        marks.insert(
            "ops".to_string(),
            FlushMark {
                n: 1,
                tail: Some(row_fingerprint(&parsed).unwrap()),
                extra: BTreeMap::new(),
            },
        );
        save_flush_marks(&store, &marks).unwrap();
        assert!(
            window_retention_with(&store, "ops", |_| 0).is_err(),
            "window_retention_with must refuse a symlinked room file"
        );

        let _ = fs::remove_dir_all(&d);
    }

    /// danger: revert: window_retention rewrites busy rooms on a new inode without seeding FLUSH_CLEAN, causing the next log_flush to re-read the entire kept room from byte 0
    #[test]
    fn window_retention_seeds_flush_clean_so_next_log_flush_is_incremental() {
        let (d, store) = store("window-retention-flush-clean");
        let pad = "w".repeat(2048);
        let room = "busy-room";
        let mut lines = String::new();
        for i in 0..800usize {
            let ts = if i < 150 { "2026-12-10T00:00:00Z" } else { "2026-12-20T00:00:00Z" };
            let row = serde_json::json!({
                "id": format!("bb{i:010x}"),
                "ts": ts,
                "from": "worker-a",
                "text": format!("row {i} {pad}"),
            });
            lines.push_str(&row.to_string());
            lines.push('\n');
        }
        let rp = store.room_path(room);
        fs::write(&rp, &lines).unwrap();
        let cold = log_flush(&store, Some("2026-12-20"), None).unwrap();
        assert_eq!(cold.rows_flushed, 800);

        let floor = crate::meld::meeting::row_time(Some("2026-12-15T00:00:00Z")).unwrap() as f64;
        let cut = window_retention_before(&store, room, floor).unwrap();
        assert_eq!(cut.dropped_rows, 150);
        assert_eq!(cut.kept_rows, 650);

        // Append 1 new row after retention and flush again: must be O(delta), never re-read the ~1.4 MiB kept room.
        let mut f = OpenOptions::new().append(true).open(&rp).unwrap();
        let extra = serde_json::json!({
            "id": "bbfffffffffe",
            "ts": "2026-12-20T01:00:00Z",
            "from": "worker-a",
            "text": "post-cut row",
        });
        f.write_all(format!("{extra}\n").as_bytes()).unwrap();
        f.flush().unwrap();

        let before = thread_rchar();
        let after_cut = log_flush(&store, Some("2026-12-20"), None).unwrap();
        let delta = thread_rchar().saturating_sub(before);
        eprintln!("[METRIC window_retention_next_flush] post_cut_rchar={delta}");
        assert_eq!(after_cut.rows_flushed, 1);
        assert_eq!(after_cut.rooms_flushed, 1);
        assert!(
            delta < 256 * 1024,
            "post-retention log_flush read {delta} B (expected < 256 KiB via FLUSH_CLEAN incremental read)"
        );
        let _ = fs::remove_dir_all(&d);
    }

    /// danger: lost-data: window_retention_with seeded FLUSH_CLEAN.settled_stamp checking only file length, not (dev, ino) == new
    #[test]
    fn settled_seed_stamp_requires_matching_dev_ino_and_length() {
        let new_dev_ino = (11, 222);
        let matching: Stamp = (11, 222, 4096, 1_700_000_000_000_000_000, 1_700_000_000_000_000_000);
        let wrong_ino: Stamp = (11, 999, 4096, 1_700_000_000_000_000_000, 1_700_000_000_000_000_000);
        let wrong_dev: Stamp = (12, 222, 4096, 1_700_000_000_000_000_000, 1_700_000_000_000_000_000);
        let wrong_len: Stamp = (11, 222, 4097, 1_700_000_000_000_000_000, 1_700_000_000_000_000_000);

        assert_eq!(settled_seed_stamp(Some(matching), new_dev_ino, 4096, true), Some(matching));
        assert_eq!(settled_seed_stamp(Some(wrong_ino), new_dev_ino, 4096, true), None);
        assert_eq!(settled_seed_stamp(Some(wrong_dev), new_dev_ino, 4096, true), None);
        assert_eq!(settled_seed_stamp(Some(wrong_len), new_dev_ino, 4096, true), None);
        assert_eq!(settled_seed_stamp(Some(matching), new_dev_ino, 4096, false), None);
        assert_eq!(settled_seed_stamp(None, new_dev_ino, 4096, true), None);
    }

    fn row_json(id: &str, text: &str) -> String {
        serde_json::json!({
            "id": id,
            "ts": "2026-12-24T12:00:00Z",
            "from": "alice",
            "text": text,
        })
        .to_string()
    }

    fn retention_store(tag: &str) -> (PathBuf, ChatStore) {
        let (d, mut store) = store(tag);
        store.room_window_min_drop_bytes = 0;
        fs::create_dir_all(&store.global_dir).unwrap();
        (d, store)
    }

    /// danger: lost-data: a blank line before the retention cut shifted cut_byte and remapped cursors/held tokens/.reborn past kept rows, silently skipping chat delivery
    #[test]
    fn window_retention_blank_line_before_cut_preserves_exact_cut_and_cursor_offsets() {
        let (d, store) = retention_store("retention-blank-before-cut");
        let r0 = row_json("aa0000000000", "row zero");
        let r1 = row_json("aa0000000001", "row one");
        let r2 = row_json("aa0000000002", "row two");
        let r3 = row_json("aa0000000003", "row three");
        let raw = format!("{r0}\n\n{r1}\n{r2}\n{r3}\n");
        let rp = store.room_path("ops");
        fs::write(&rp, &raw).unwrap();

        let flushed = log_flush(&store, Some("2026-12-24"), None).unwrap();
        assert_eq!(flushed.rows_flushed, 4);
        assert!(flushed.quarantined.is_empty());

        let old_st = fs::metadata(&rp).unwrap();
        let old = (old_st.dev(), old_st.ino());
        let old_r2_start = raw.find(&r2).unwrap() as u64;
        let old_r3_start = raw.find(&r3).unwrap() as u64;
        let mut cur = crate::cursor::state(
            old.0,
            old.1,
            old_r3_start,
            Some("aa0000000002"),
            None,
            true,
            0,
            crate::cursor::Anchor::Key("aa0000000002"),
        );
        crate::cursor::set_tokens(
            &mut cur,
            "held",
            BTreeSet::from([crate::cursor::occurrence(old.0, old.1, old_r2_start)]),
        );
        {
            let _held = crate::cursor::moving(&store, "ops", "bob", None).unwrap();
            crate::cursor::commit(&store, "ops", "bob", None, Some(cur), None).unwrap();
        }

        let rep = window_retention(&store, "ops", 2).unwrap();
        assert_eq!((rep.original_rows, rep.dropped_rows, rep.kept_rows), (4, 2, 2));

        let kept_raw = fs::read_to_string(&rp).unwrap();
        let ids: Vec<Option<String>> = read_room_all(&store, "ops").unwrap().into_iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![Some("aa0000000002".into()), Some("aa0000000003".into())]);

        let new_st = fs::metadata(&rp).unwrap();
        let new = (new_st.dev(), new_st.ino());
        let new_r2_start = kept_raw.find(&r2).unwrap() as u64;
        let new_r3_start = kept_raw.find(&r3).unwrap() as u64;

        let (got, fault) = crate::cursor::checked(&store, "ops", "bob", None, false);
        assert!(fault.is_none());
        let got = got.expect("bob cursor present");
        assert_eq!(got.get("off").and_then(|v| v.as_u64()), Some(new_r3_start));
        let held_tokens: Vec<&str> = got
            .get("held")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        assert_eq!(held_tokens, vec![crate::cursor::occurrence(new.0, new.1, new_r2_start)]);
        assert_eq!(
            crate::rotate::carried_forward(&store, "ops", old.0, old.1, old_r3_start, new),
            (true, Some(new_r3_start))
        );
        let _ = fs::remove_dir_all(&d);
    }

    /// danger: lost-data: window_retention re-serialized kept rows and silently dropped any torn line past the flush mark, misaligning cursors past it
    #[test]
    fn window_retention_preserves_torn_line_past_mark_and_cursor_alignment() {
        let (d, store) = retention_store("retention-torn-past-mark");
        let r0 = row_json("bb0000000000", "row zero");
        let r1 = row_json("bb0000000001", "row one");
        let r2 = row_json("bb0000000002", "row two");
        let torn = "{\"id\":\"bb0000000099\",\"text\":\"partial-unflushed-write";
        let r3 = row_json("bb0000000003", "row three");
        let rp = store.room_path("ops");
        fs::write(&rp, format!("{r0}\n{r1}\n{r2}\n")).unwrap();
        assert_eq!(log_flush(&store, Some("2026-12-24"), None).unwrap().rows_flushed, 3);

        let mut f = OpenOptions::new().append(true).open(&rp).unwrap();
        writeln!(f, "{torn}").unwrap();
        writeln!(f, "{r3}").unwrap();
        f.flush().unwrap();

        let raw = fs::read_to_string(&rp).unwrap();
        let old_st = fs::metadata(&rp).unwrap();
        let old_r3_start = raw.find(&r3).unwrap() as u64;
        let cur = crate::cursor::state(
            old_st.dev(),
            old_st.ino(),
            old_r3_start,
            Some("bb0000000002"),
            None,
            true,
            0,
            crate::cursor::Anchor::Key("bb0000000002"),
        );
        {
            let _held = crate::cursor::moving(&store, "ops", "bob", None).unwrap();
            crate::cursor::commit(&store, "ops", "bob", None, Some(cur), None).unwrap();
        }

        let rep = window_retention(&store, "ops", 2).unwrap();
        assert_eq!((rep.original_rows, rep.dropped_rows, rep.kept_rows), (4, 2, 2));

        let kept_raw = fs::read_to_string(&rp).unwrap();
        assert!(kept_raw.contains(torn), "torn line past flush mark must stay verbatim:\n{kept_raw}");
        let ids: Vec<Option<String>> = read_room_all(&store, "ops").unwrap().into_iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![Some("bb0000000002".into()), Some("bb0000000003".into())]);

        let new_r3_start = kept_raw.find(&r3).unwrap() as u64;
        let (got, fault) = crate::cursor::checked(&store, "ops", "bob", None, false);
        assert!(fault.is_none());
        assert_eq!(got.expect("bob cursor").get("off").and_then(|v| v.as_u64()), Some(new_r3_start));
        assert!(log_flush(&store, Some("2026-12-24"), None).unwrap().quarantined.contains_key("ops"));
        let _ = fs::remove_dir_all(&d);
    }

    /// danger: lost-data: keep_last=0 retention wiped an unflushed trailing torn line past the flush mark, and a torn line inside the flushed prefix must fail closed instead of dropping unjournaled bytes
    #[test]
    fn window_retention_guards_trailing_and_prefixed_torn_lines() {
        // 1. Trailing torn line past mark.n stands verbatim when keep_last=0 drops all flushed rows.
        let (d1, store1) = retention_store("retention-torn-at-eof");
        let r0 = row_json("cc0000000000", "row zero");
        let r1 = row_json("cc0000000001", "row one");
        let torn_eof = "{\"id\":\"cc0000000099\",\"text\":\"trailing-partial";
        let rp1 = store1.room_path("ops");
        fs::write(&rp1, format!("{r0}\n{r1}\n")).unwrap();
        log_flush(&store1, Some("2026-12-24"), None).unwrap();
        write!(OpenOptions::new().append(true).open(&rp1).unwrap(), "{torn_eof}").unwrap();

        let rep = window_retention(&store1, "ops", 0).unwrap();
        assert_eq!((rep.original_rows, rep.dropped_rows, rep.kept_rows, rep.torn_quarantined), (2, 2, 0, 0));
        assert!(rep.torn_path.is_none());
        assert_eq!(fs::read_to_string(&rp1).unwrap(), torn_eof);
        let _ = fs::remove_dir_all(&d1);

        // 2. Symlinked `<room>.torn` sidecar must fail closed BEFORE trimming, leaving all room bytes untouched.
        let (d2, store2) = retention_store("retention-torn-symlink-refuse");
        let r2 = row_json("dd0000000002", "row two");
        let r3 = row_json("dd0000000003", "row three");
        let rp2 = store2.room_path("ops");
        fs::write(&rp2, format!("{r0}\n{r1}\n{r2}\n{r3}\n")).unwrap();
        log_flush(&store2, Some("2026-12-24"), None).unwrap();
        let corrupted = format!("{r0}\n{{corrupt-in-middle\n{r1}\n{r2}\n{r3}\n");
        fs::write(&rp2, &corrupted).unwrap();
        let target = d2.join("outside.torn");
        fs::write(&target, b"").unwrap();
        let tf2 = torn_path(&store2, "ops");
        fs::create_dir_all(tf2.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, &tf2).unwrap();

        assert!(window_retention(&store2, "ops", 2).is_err(), "symlinked .torn sidecar must fail closed");
        assert_eq!(fs::read_to_string(&rp2).unwrap(), corrupted);
        assert!(fs::read(&target).unwrap().is_empty(), "symlink target must never be written");
        let _ = fs::remove_dir_all(&d2);
    }

    /// danger: lost-data: the retention cut held no room lock, so a post that opened the room before the cut's rename wrote its row to the replaced file
    #[test]
    fn window_retention_waits_for_an_append_in_flight() {
        let (d, store) = retention_store("retention-append-race");
        let rp = store.room_path("ops");
        fs::write(&rp, format!("{}\n{}\n", row_json("ee0000000000", "row zero"), row_json("ee0000000001", "row one"))).unwrap();
        log_flush(&store, Some("2026-12-24"), None).unwrap();

        // A poster (another process in the field) holds the room lock with the file open, its row not written yet.
        let posting = store.room_lock("ops").unwrap();
        let mut fh = OpenOptions::new().append(true).open(&rp).unwrap();
        let flush_lock_path = store.journal_dir().join(".chat-flush.lock");
        let cutter = std::thread::spawn({
            let store = store.clone();
            move || window_retention(&store, "ops", 1)
        });
        crate::testwait::until("cutter reaches room_lock or finishes", || {
            cutter.is_finished()
                || fleetd_infra::fs::LockGuard::try_existing(&flush_lock_path).is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)
        });
        assert!(!cutter.is_finished(), "window_retention must wait on room_lock while an append is in flight");
        writeln!(fh, "{}", row_json("ee0000000002", "row two")).unwrap();
        drop(posting);
        cutter.join().unwrap().unwrap();

        let ids: Vec<Option<String>> = read_room_all(&store, "ops").unwrap().into_iter().map(|r| r.id).collect();
        assert_eq!(ids.last(), Some(&Some("ee0000000002".into())), "the posted row stands");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn window_retention_quarantines_torn_line_in_cut_prefix_whole_and_remaps_cursors() {
        let (d, store) = retention_store("retention-quarantine-torn");
        let r0 = row_json("ff0000000000", "row zero");
        let r1 = row_json("ff0000000001", "row one");
        let r2 = row_json("ff0000000002", "row two");
        let r3 = row_json("ff0000000003", "row three");
        let rp = store.room_path("ops");
        fs::write(&rp, format!("{r0}\n{r1}\n{r2}\n{r3}\n")).unwrap();
        assert_eq!(log_flush(&store, Some("2026-12-25"), None).unwrap().rows_flushed, 4);

        // Inject both a torn JSON line and an undecodable non-UTF-8 line inside the flushed prefix.
        let torn_json = b"{corrupt-in-middle\n";
        let torn_bytes = b"\xff\xfe-bad-utf8\n";
        let mut raw = Vec::new();
        raw.extend_from_slice(r0.as_bytes());
        raw.push(b'\n');
        raw.extend_from_slice(torn_json);
        raw.extend_from_slice(torn_bytes);
        raw.extend_from_slice(r1.as_bytes());
        raw.push(b'\n');
        let old_r2_start = raw.len() as u64;
        raw.extend_from_slice(r2.as_bytes());
        raw.push(b'\n');
        let old_r3_start = raw.len() as u64;
        raw.extend_from_slice(r3.as_bytes());
        raw.push(b'\n');
        fs::write(&rp, &raw).unwrap();

        let old_st = fs::metadata(&rp).unwrap();
        let old = (old_st.dev(), old_st.ino());
        let mut cur = crate::cursor::state(
            old.0,
            old.1,
            old_r3_start,
            Some("ff0000000002"),
            None,
            true,
            0,
            crate::cursor::Anchor::Key("ff0000000002"),
        );
        crate::cursor::set_tokens(
            &mut cur,
            "held",
            BTreeSet::from([crate::cursor::occurrence(old.0, old.1, old_r2_start)]),
        );
        {
            let _held = crate::cursor::moving(&store, "ops", "bob", None).unwrap();
            crate::cursor::commit(&store, "ops", "bob", None, Some(cur), None).unwrap();
        }

        let rep = window_retention(&store, "ops", 2)
            .expect("window_retention must quarantine torn lines in the cut prefix and trim cleanly");
        let torn_file = torn_path(&store, "ops");
        assert!(torn_file.starts_with(store.journal_dir()), "torn sidecar must live beside journal on disk: {}", torn_file.display());
        assert!(!torn_file.starts_with(&store.chat_dir), "torn sidecar must not live in tmpfs chat_dir: {}", torn_file.display());
        assert_eq!(torn_path(&store, "dm-alice-1234"), store.journal_dir().join("torn/dm/alice-1234.torn"));
        assert_eq!((rep.original_rows, rep.dropped_rows, rep.kept_rows, rep.torn_quarantined), (4, 2, 2, 2));
        assert_eq!(rep.torn_path.as_deref(), Some(torn_file.display().to_string().as_str()));

        let torn_meta = fs::symlink_metadata(&torn_file).expect("torn sidecar beside journal must exist");
        assert!(torn_meta.file_type().is_file());
        assert_eq!(torn_meta.mode() & 0o777, 0o600, "torn sidecar must be mode 0o600");
        let saved = fs::read(&torn_file).expect("torn sidecar beside journal must hold quarantined lines whole");
        let mut expected_saved = Vec::new();
        expected_saved.extend_from_slice(torn_json);
        expected_saved.extend_from_slice(torn_bytes);
        assert_eq!(saved, expected_saved, "torn lines must be preserved byte-for-byte whole");

        let kept_raw = fs::read_to_string(&rp).unwrap();
        assert_eq!(kept_raw, format!("{r2}\n{r3}\n"), "valid rows past cut must stay verbatim");

        let new_st = fs::metadata(&rp).unwrap();
        let new = (new_st.dev(), new_st.ino());
        let new_r2_start = kept_raw.find(&r2).unwrap() as u64;
        let new_r3_start = kept_raw.find(&r3).unwrap() as u64;
        let (got, fault) = crate::cursor::checked(&store, "ops", "bob", None, false);
        assert!(fault.is_none());
        let got = got.expect("bob cursor");
        assert_eq!(got.get("off").and_then(|v| v.as_u64()), Some(new_r3_start));
        let held_tokens: Vec<&str> = got
            .get("held")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        assert_eq!(held_tokens, vec![crate::cursor::occurrence(new.0, new.1, new_r2_start)]);
        assert_eq!(
            crate::rotate::carried_forward(&store, "ops", old.0, old.1, old_r3_start, new),
            (true, Some(new_r3_start))
        );
        // Room is now clean, so subsequent log_flush must not quarantine it.
        assert!(log_flush(&store, Some("2026-12-25"), None).unwrap().quarantined.is_empty());

        // Retry idempotency: if a previous pass wrote a torn line to `<room>.torn` and died before
        // rename, a subsequent pass must NOT duplicate that torn line, while still appending new ones.
        let r4 = row_json("ff0000000004", "row four");
        let torn_second = b"{second-torn-line\n";
        let mut raw2 = Vec::new();
        raw2.extend_from_slice(r2.as_bytes());
        raw2.push(b'\n');
        raw2.extend_from_slice(torn_json);
        raw2.extend_from_slice(torn_second);
        raw2.extend_from_slice(r3.as_bytes());
        raw2.push(b'\n');
        raw2.extend_from_slice(r4.as_bytes());
        raw2.push(b'\n');
        fs::write(&rp, &raw2).unwrap();
        let rep2 = window_retention(&store, "ops", 1).unwrap();
        assert_eq!((rep2.dropped_rows, rep2.kept_rows, rep2.torn_quarantined), (2, 1, 2));
        expected_saved.extend_from_slice(torn_second);
        assert_eq!(fs::read(&torn_file).unwrap(), expected_saved, "already-quarantined torn line must not be duplicated");
        assert_eq!(fs::read_to_string(&rp).unwrap(), format!("{r4}\n"));
        let _ = fs::remove_dir_all(&d);
    }

    /// danger: lost-data: a torn line past the flush mark stopped the whole room's journaling, so every later post stood in RAM alone and a reboot took it
    #[test]
    fn rows_after_a_torn_line_past_the_mark_reach_the_journal() {
        let (d, store) = retention_store("flush-past-torn");
        let rp = store.room_path("ops");
        fs::write(&rp, format!("{}\n", row_json("ab0000000000", "row zero"))).unwrap();
        log_flush(&store, Some("2026-12-24"), None).unwrap();
        let mut f = OpenOptions::new().append(true).open(&rp).unwrap();
        f.write_all(b"{\"id\":\"ab0000000009\",\"te\n").unwrap();
        writeln!(f, "{}", row_json("ab0000000001", "after the tear")).unwrap();

        let rep = log_flush(&store, Some("2026-12-24"), None).unwrap();
        assert!(rep.quarantined.contains_key("ops"), "the tear is still told");
        writeln!(f, "{}", row_json("ab0000000002", "later still")).unwrap();
        log_flush(&store, Some("2026-12-24"), None).unwrap();
        let got = fs::read_to_string(store.journal_dir().join("chat-2026-12-24.log")).unwrap();
        for words in ["row zero", "after the tear", "later still"] {
            assert_eq!(got.matches(words).count(), 1, "{words}: {got:?}");
        }
        let _ = fs::remove_dir_all(&d);
    }
}
