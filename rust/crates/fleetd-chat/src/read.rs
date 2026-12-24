//! Reading operations: `read_room`, `list_rooms`, `search_rooms`, and `read_checked`.

use crate::error::{ChatError, Result};
use crate::store::{slug, ChatStore, DM_PREFIX};
use crate::types::{ChatRow, InMemorySearchIndex, RoomSummary, SearchHit, SearchIndex};
use std::fs;

/// Result of strict `read_checked` over a room log.
#[derive(Debug, Clone, Default)]
pub struct CheckedRead {
    pub rows: Vec<ChatRow>,
    pub torn_lines: usize,
    pub undecodable_lines: usize,
}

/// One line of a room as a strict reader meets it.
pub(crate) enum Line {
    Row(Box<ChatRow>),
    Undecodable,
    Torn,
}

/// Look up the most recent `ChatRow` in `room` whose `id` matches any of `ids`, via the
/// incremental in-memory span index. Follows DM rename redirects.
pub fn find_latest_by_ids(store: &ChatStore, room: &str, ids: &[String]) -> Result<Option<ChatRow>> {
    let resolved = store.resolve_dm_target(room)?;
    crate::span_index::find_latest_by_ids_path(&store.room_path(&resolved), ids)
}

/// Each non-blank line of the room file at `path`, in order, read one at a time through `fleetd_infra::lines`.
fn each_row(path: &std::path::Path, mut each: impl FnMut(Line)) -> Result<bool> {
    let Some(file) = open_room(path)? else { return Ok(false) };
    each_line(&file, 0, false, |_, _, line| each(line))?;
    Ok(true)
}

/// Each non-blank whole line of an open room file from byte `from`, passing each whole line's
/// `(offset, byte_len)` in `file`; a last line still being written waits for its newline. -> where the next read starts.
pub(crate) fn each_row_span_from(file: &fs::File, from: u64, each: impl FnMut(u64, u64, Line)) -> Result<u64> {
    each_line(file, from, true, each)
}

/// Each non-blank JSON-object line of an open room file from byte `from`, passing `(terminated, object)`
/// to `each` and returning the byte offset after the last newline-terminated line (`agreement::room_holds`).
pub(crate) fn each_object_from(
    mut file: &fs::File,
    from: u64,
    mut each: impl FnMut(bool, serde_json::Map<String, serde_json::Value>),
) -> Result<u64> {
    use std::io::Seek;
    file.seek(std::io::SeekFrom::Start(from))?;
    let mut end = from;
    fleetd_infra::lines::Lines::new(file, from)
        .for_each(|line| {
            if line.terminated {
                end = line.at + line.len;
            }
            let long = if line.over_long {
                fleetd_infra::lines::read_span(file, line.at, line.len).ok()
            } else {
                None
            };
            let raw = long.as_deref().map_or(line.bytes(), |b| b.strip_suffix(b"\n").unwrap_or(b));
            if raw.iter().all(|b| b.is_ascii_whitespace()) {
                return;
            }
            if let Ok(text) = std::str::from_utf8(raw) {
                if let Ok(serde_json::Value::Object(obj)) = serde_json::from_str::<serde_json::Value>(text) {
                    each(line.terminated, obj);
                }
            }
        })
        .map_err(ChatError::Io)?;
    Ok(end)
}

/// The room file at `path`, open; None when the room has none.
pub(crate) fn open_room(path: &std::path::Path) -> Result<Option<fs::File>> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    let file = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ChatError::Io(e)),
    };
    if !file.metadata()?.is_file() {
        return Err(ChatError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        )));
    }
    Ok(Some(file))
}

fn each_line(mut file: &fs::File, from: u64, whole_only: bool, mut each: impl FnMut(u64, u64, Line)) -> Result<u64> {
    use std::io::Seek;
    file.seek(std::io::SeekFrom::Start(from))?;
    let mut end = from;
    fleetd_infra::lines::Lines::new(file, from)
        .for_each(|line| {
            if line.terminated {
                end = line.at + line.len;
            } else if whole_only {
                return;
            }
            let long = if line.over_long {
                match fleetd_infra::lines::read_span(file, line.at, line.len) {
                    Ok(bytes) => Some(bytes),
                    Err(_) => return each(line.at, line.len, Line::Torn),
                }
            } else {
                None
            };
            let raw = long.as_deref().map_or(line.bytes(), |b| b.strip_suffix(b"\n").unwrap_or(b));
            if raw.iter().all(|b| b.is_ascii_whitespace()) {
                return;
            }
            each(line.at, line.len, match std::str::from_utf8(raw) {
                Err(_) => Line::Undecodable,
                Ok(text) => serde_json::from_str::<ChatRow>(text).map_or(Line::Torn, |row| Line::Row(Box::new(row))),
            })
        })
        .map_err(ChatError::Io)?;
    Ok(end)
}

/// Read all valid rows in a room with strict UTF-8 and torn-line accounting.
pub fn read_checked(store: &ChatStore, room: &str) -> Result<CheckedRead> {
    let resolved = store.resolve_dm_target(room)?;
    read_checked_path(&store.room_path(&resolved))
}

/// Strictly read all valid rows from one pinned room file without re-resolving `.dm-redirect`.
pub(crate) fn read_checked_path(path: &std::path::Path) -> Result<CheckedRead> {
    let mut out = CheckedRead::default();
    let found = each_row(path, |row| match row {
        Line::Row(row) => out.rows.push(*row),
        Line::Undecodable => out.undecodable_lines += 1,
        Line::Torn => out.torn_lines += 1,
    })?;
    Ok(if found { out } else { CheckedRead::default() })
}

/// Read every valid row in a room (strict `read_checked`).
pub fn read_room_all(store: &ChatStore, room: &str) -> Result<Vec<ChatRow>> {
    Ok(read_checked(store, room)?.rows)
}

fn collect_namespace(dir: &std::path::Path, prefix: &str, out: &mut Vec<String>) -> Result<()> {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(ChatError::Io(e)),
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(stem) = name.strip_suffix(".jsonl") {
            if !stem.is_empty() {
                out.push(format!("{prefix}{stem}"));
            }
        }
    }
    Ok(())
}

/// Room names with a log, sorted; DM lanes are listed under their `dm-` keys when `include_dm`.
pub fn list_room_names(store: &ChatStore, include_dm: bool) -> Result<Vec<String>> {
    let mut names = Vec::new();
    collect_namespace(&store.chat_dir, "", &mut names)?;
    if include_dm {
        let dm_dir = store.chat_dir.join("dm");
        if dm_dir.exists() {
            collect_namespace(&dm_dir, DM_PREFIX, &mut names)?;
        }
    }
    names.sort();
    names.dedup();
    Ok(names)
}

pub fn list_rooms(store: &ChatStore, include_dm: bool) -> Result<Vec<RoomSummary>> {
    let names = list_room_names(store, include_dm)?;
    let mut out = Vec::with_capacity(names.len());
    for room in names {
        let resolved = store.resolve_dm_target(&room)?;
        let sum = crate::span_index::room_summary_path(&store.room_path(&resolved))?;
        out.push(RoomSummary {
            is_dm: room.starts_with(DM_PREFIX),
            last_ts: sum.last_ts,
            last_from: sum.last_from,
            rows: sum.rows,
            room,
        });
    }
    Ok(out)
}

/// Search all rooms for a query string, returning the top `limit` hits.
pub fn search_rooms(
    store: &ChatStore,
    query: &str,
    room_filter: Option<&str>,
    limit: usize,
) -> Result<Vec<SearchHit>> {
    let mut index = InMemorySearchIndex::new();
    let rooms: Vec<String> = match room_filter {
        Some(room) => vec![room.to_string()],
        None => list_room_names(store, true)?,
    };
    for room in &rooms {
        let rows = read_room_all(store, room)?;
        for (idx, row) in rows.iter().enumerate() {
            index.index_row(room, idx, row);
        }
    }
    Ok(index.search(query, room_filter, limit))
}

pub fn room_name_is_slug(room: &str) -> bool {
    slug(room) == room
}

#[cfg(test)]
mod ledger_stream_tooth {
    use super::*;
    use crate::teeth::{peak, tooth_ledger, TOOTH_PEAK_MAX};

    fn dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("fleet-ledger-tooth-chat-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// One kilobyte that is no JSON row.
    fn line() -> Vec<u8> {
        format!("{}\n", "t".repeat(1023)).into_bytes()
    }

    #[test]
    fn a_64_mib_room_reads_a_line_at_a_time() {
        let d = dir();
        let store = ChatStore::new(d.join("chat"), d.join("global"));
        let n = tooth_ledger(&store.room_path("tooth"), &line()).unwrap();
        let (got, held) = peak(|| read_checked(&store, "tooth").unwrap());
        assert_eq!((got.rows.len(), got.torn_lines, got.undecodable_lines), (0, n, 0));
        assert!(held < TOOTH_PEAK_MAX, "read_checked held {held} bytes over a 64 MiB room");
        let (rows, held) = peak(|| read_room_all(&store, "tooth").unwrap());
        assert_eq!(rows.len(), 0);
        assert!(held < TOOTH_PEAK_MAX, "read_room_all held {held} bytes over a 64 MiB room");
        std::fs::remove_dir_all(&d).unwrap();
    }
}

#[cfg(test)]
mod failopen_hardening_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn read_checked_path_fails_closed_on_non_regular_device() {
        let got = read_checked_path(Path::new("/dev/null"));
        assert!(
            matches!(got, Err(ChatError::Io(ref e)) if e.kind() == std::io::ErrorKind::InvalidInput),
            "read_checked_path must refuse non-regular /dev/null with InvalidInput, got {got:?}"
        );
    }
}
