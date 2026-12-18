//! Reading operations: `read_room`, `list_rooms`, `search_rooms`, and `read_checked`.

use crate::error::{ChatError, Result};
use crate::store::{dsan, slug, ChatStore, DM_PREFIX};
use crate::types::{ChatRow, InMemorySearchIndex, RoomSummary, SearchHit, SearchIndex, SigVerdict};
use serde::{Deserialize, Serialize};
use std::fs;

/// Filter options for reading a room.
#[derive(Debug, Clone, Default)]
pub struct ReadOptions {
    pub limit: Option<usize>,
    pub since_ts: Option<String>,
    pub from_filter: Option<String>,
}

/// Result of strict `read_checked` over a room log.
#[derive(Debug, Clone, Default)]
pub struct CheckedRead {
    pub rows: Vec<ChatRow>,
    pub torn_lines: usize,
    pub undecodable_lines: usize,
}

/// A decoded chat row paired with its Ed25519 signature verification verdict (`Verified` / `Unsigned` / `BadSig`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifiedReadRow {
    pub row: ChatRow,
    pub sig_verdict: SigVerdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sig_detail: Option<String>,
}

impl VerifiedReadRow {
    /// Human-readable verification badge (`[VERIFIED]`, `[UNSIGNED]`, `[BAD-SIG]`).
    pub fn display_badge(&self) -> &'static str {
        self.sig_verdict.badge()
    }
}

/// What a verified read returns: its rows, and why any line it could not show was left out.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VerifiedRead {
    pub rows: Vec<VerifiedReadRow>,
    pub fault: Option<String>,
}

/// One line of a room as a strict reader meets it.
enum Line {
    Row(Box<ChatRow>),
    Undecodable,
    Torn,
}

/// Each non-blank line of the room file at `path`, in order, read one at a time through `fleetd_infra::lines`.
fn each_row(path: &std::path::Path, mut each: impl FnMut(Line)) -> Result<bool> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    let file = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(ChatError::Io(e)),
    };
    if !file.metadata()?.is_file() {
        return Err(ChatError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        )));
    }
    fleetd_infra::lines::Lines::new(&file, 0)
        .for_each(|line| {
            let long = if line.over_long {
                match fleetd_infra::lines::read_span(&file, line.at, line.len) {
                    Ok(bytes) => Some(bytes),
                    Err(_) => return each(Line::Torn),
                }
            } else {
                None
            };
            let raw = long.as_deref().map_or(line.bytes(), |b| b.strip_suffix(b"\n").unwrap_or(b));
            if raw.iter().all(|b| b.is_ascii_whitespace()) {
                return;
            }
            each(match std::str::from_utf8(raw) {
                Err(_) => Line::Undecodable,
                Ok(text) => serde_json::from_str::<ChatRow>(text).map_or(Line::Torn, |row| Line::Row(Box::new(row))),
            })
        })
        .map_err(ChatError::Io)?;
    Ok(true)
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

pub fn read_room_verified(
    store: &ChatStore,
    room: &str,
    opts: &ReadOptions,
) -> Result<VerifiedRead> {
    let resolved = store.resolve_dm_target(room)?;
    // Each row is filtered and verified as its line is read, so a read holds the rows it answers, never the room: past
    // the limit the lines are still read, for the fault every line of the room is counted toward.
    let (mut undecodable, mut torn) = (0usize, 0usize);
    let (mut out, mut failed) = (Vec::new(), None);
    let verifier = crate::render::Verifier::new(store);
    let found = each_row(&store.room_path(&resolved), |line| {
        let row = match line {
            Line::Row(row) => *row,
            Line::Undecodable => {
                undecodable += 1;
                return;
            }
            Line::Torn => {
                torn += 1;
                return;
            }
        };
        if failed.is_some() || opts.limit.is_some_and(|lim| out.len() >= lim) { return; }
        if opts.since_ts.as_ref().is_some_and(|s| dsan(&row.ts) < dsan(s)) { return; }
        if opts.from_filter.as_ref().is_some_and(|f| &row.from != f) { return; }
        let value = match serde_json::to_value(&row) {
            Ok(v) => v,
            Err(e) => {
                failed = Some(e);
                return;
            }
        };
        let (state, sig_detail) = verifier.verify(&value.as_object().cloned().unwrap_or_default());
        let sig_verdict = match state.as_str() { "VERIFIED" => SigVerdict::Verified, "UNSIGNED" => SigVerdict::Unsigned, _ => SigVerdict::BadSig };
        out.push(VerifiedReadRow { row, sig_verdict, sig_detail });
    })?;
    if !found { return Ok(VerifiedRead::default()); }
    if let Some(e) = failed { return Err(e.into()); }
    let fault = if undecodable > 0 { Some(format!("undecodable lines: {undecodable}")) } else if torn > 0 { Some(format!("torn rows: {torn}")) } else { None };
    Ok(VerifiedRead { rows: out, fault })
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
        let opts = ReadOptions { limit: Some(1), since_ts: None, from_filter: None };
        let (got, held) = peak(|| read_room_verified(&store, "tooth", &opts).unwrap());
        assert_eq!((got.rows.len(), got.fault), (0, Some(format!("torn rows: {n}"))));
        assert!(held < TOOTH_PEAK_MAX, "read_room_verified held {held} bytes over a 64 MiB room");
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
