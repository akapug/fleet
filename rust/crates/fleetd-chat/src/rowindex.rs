//! A per-room index of row ids to their byte spans, so `locate` asks the index which lane holds an id
//! instead of parsing every lane whole (gen3 fleetd/chatread/roomindex.py `locate`: the log stays the
//! truth; any doubt falls back to the whole-room scan). gen3's index is a sqlite file a keeper keeps
//! caught up; this one is humbler: one append-only TSV per room under `<chat>/state/rowindex/`, built
//! and caught up by the reads that need it, and validated by the room file's own (dev, ino) — every
//! rewrite in this crate replaces the file (redact, rotation, restore all rename), so a matching
//! inode means append-only and every span the index names is still the row it named.
//!
//! THE FILE. `<state>/rowindex/<room>.idx`, one TSV record per line:
//!   `r\t<rid>\t<dev>\t<ino>\t<off>\t<end>`  a row's id and the byte span of its line
//!   `m\t<dev>\t<ino>\t<cov>\t<fault>`       how far the index provably covers the room, and its scan fault
//! `cov` is the byte offset scanned through; a room that grew past it is caught up by scanning only the
//! tail. A mark from another (dev, ino) generation is ignored, so a rewritten room simply indexes anew.
//!
//! WHAT A SCAN IS. `scan_span` is `rows::parse`'s contract without building every row: the same lossy
//! text, the same accept set (`RowId` reads each object through serde, materializing only its `"id"`
//! member), non-empty lines that are not JSON objects are torn ("torn-rows"), and strict UTF-8 first
//! ("undecodable"). A row whose id is not a string is `suspect`: the caller reads the room whole,
//! exactly as before the index, and `build` may still index it through `py_str` — the same rendering
//! locate itself uses.

use crate::rows::Checked;
use crate::store::{atomic_write, slug, ChatStore};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const IDX_FAMILY: &str = "rowindex";

fn idx_path(store: &ChatStore, room: &str) -> PathBuf {
    store.state_path(IDX_FAMILY, &format!("{}.idx", slug(room)))
}

/// What `scan_room` answers for one lane.
pub enum RoomScan {
    /// The lane's matching rows without a whole-lane JSON parse: (asked id, row id, exact) hits and
    /// the lane's scan fault, exactly what `locate` reads off `read_checked`.
    Covered { found: Vec<(String, String, bool)>, fault: Option<String> },
    /// A row the index cannot name safely (a non-string id): the caller reads the lane
    /// whole, as it always did, and `build` may index what that read found.
    Suspect,
}

fn covered(found: Vec<(String, String, bool)>, fault: Option<String>) -> RoomScan {
    RoomScan::Covered { found, fault }
}

/// (rid, dev, ino, off, end) rows and (dev, ino, cov, fault) marks read from an idx file; None when it
/// is absent or any line is not the format (a torn write reads as no index, never as a wrong one).
type IdxEntries = Vec<(String, u64, u64, u64, u64)>;
type IdxMarks = Vec<(u64, u64, u64, String)>;

/// One idx file as parsed so far: its identity, the offset past its last whole line, and what those lines hold.
struct HeldIdx {
    dev: u64,
    ino: u64,
    off: u64,
    entries: IdxEntries,
    marks: IdxMarks,
}

type IdxHold = std::sync::Mutex<(std::collections::HashMap<PathBuf, HeldIdx>, u64)>;

fn last_newline_end(data: &[u8]) -> usize {
    data.iter().rposition(|&b| b == b'\n').map_or(0, |at| at + 1)
}

fn format_idx(dev: u64, ino: u64, cov: u64, fault: Option<&str>, entries: &[(String, u64, u64)]) -> Option<String> {
    let mut out = String::new();
    for (rid, off, end) in entries {
        if rid.contains('\t') || rid.contains('\n') {
            return None;
        }
        let _ = writeln!(out, "r\t{rid}\t{dev}\t{ino}\t{off}\t{end}");
    }
    let _ = writeln!(out, "m\t{dev}\t{ino}\t{cov}\t{}", fault.unwrap_or(""));
    Some(out)
}

fn write_idx_atomic(path: &Path, body: &str) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = atomic_write(path, body.as_bytes());
}

fn idx_hold() -> &'static IdxHold {
    static HOLD: std::sync::OnceLock<IdxHold> = std::sync::OnceLock::new();
    HOLD.get_or_init(Default::default)
}

/// `f` over an idx file's (entries, marks), or None when it is absent or any line is not the format.
///
/// O(WHAT WAS APPENDED): each idx file's parse is held with the offset it was read to, and a call on the same file
/// (device, inode, no shorter) parses only the lines appended since; a rebuild replaces the file, so it reads whole
/// again. 12-07: every `fleet chat read --id` re-read every lane's idx whole (476 files, 4.4 MB). Past
/// `chat.rowindex_hold_bytes` of idx files held, every held parse is dropped and read again.
fn with_idx<T>(store: &ChatStore, path: &Path, f: impl FnOnce(&IdxEntries, &IdxMarks) -> T) -> Option<T> {
    // fail-open-allow: the index is a cache — an unreadable one is no index, and the lane falls back to the whole read
    let mut fh = std::fs::File::open(path).ok()?;
    let meta = fh.metadata().ok()?;
    let mut hold = idx_hold().lock().unwrap_or_else(|e| e.into_inner());
    let (held, total) = &mut *hold;
    // The held parse leaves the total whether it is kept or replaced: a replaced file's bytes leave with it.
    let old = held.remove(path);
    *total = total.saturating_sub(old.as_ref().map_or(0, |h| h.off));
    let mut h = old
        .filter(|h| (h.dev, h.ino) == (meta.dev(), meta.ino()) && h.off <= meta.len())
        .unwrap_or(HeldIdx { dev: meta.dev(), ino: meta.ino(), off: 0, entries: Vec::new(), marks: Vec::new() });
    let mut data = Vec::new();
    fh.seek(SeekFrom::Start(h.off)).ok()?;
    fh.read_to_end(&mut data).ok()?;
    let whole = last_newline_end(&data);
    parse_idx(&data[..whole], &mut h.entries, &mut h.marks)?;
    h.off += whole as u64;
    // A last line with no newline is still being written: read with this call, never held.
    let (mut entries, mut marks) = (Vec::new(), Vec::new());
    parse_idx(&data[whole..], &mut entries, &mut marks)?;
    let out = if entries.is_empty() && marks.is_empty() {
        f(&h.entries, &h.marks)
    } else {
        let (mut e, mut m) = (h.entries.clone(), h.marks.clone());
        e.extend(entries);
        m.extend(marks);
        f(&e, &m)
    };
    if *total + h.off > store.settings().usize("chat.rowindex_hold_bytes") as u64 {
        held.clear();
        *total = 0;
    }
    *total += h.off;
    held.insert(path.to_path_buf(), h);
    Some(out)
}

fn parse_idx(data: &[u8], entries: &mut IdxEntries, marks: &mut IdxMarks) -> Option<()> {
    for line in data.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let text = std::str::from_utf8(line).ok()?;
        let f: Vec<&str> = text.split('\t').collect();
        match f.as_slice() {
            ["r", rid, dev, ino, off, end] if !rid.is_empty() => {
                entries.push((rid.to_string(), dev.parse().ok()?, ino.parse().ok()?, off.parse().ok()?, end.parse().ok()?));
            }
            ["m", dev, ino, cov, fault] => {
                marks.push((dev.parse().ok()?, ino.parse().ok()?, cov.parse().ok()?, fault.to_string()));
            }
            _ => return None,
        }
    }
    Some(())
}

fn merge_fault(a: Option<String>, b: Option<&str>) -> Option<String> {
    let b = b.filter(|s| !s.is_empty());
    if a.as_deref() == Some("undecodable") || b == Some("undecodable") {
        return Some("undecodable".into());
    }
    if a.is_some() && b.is_some() {
        return Some("torn-rows".into());
    }
    a.or_else(|| b.map(str::to_string))
}

/// The scan's answer for one object's `"id"` member.
enum Id {
    None,
    One(String),
    /// Not a string id: the room stays on the whole-read path, where `py_str` names it as locate does.
    Suspect,
}

/// One JSON-object line's `"id"`, read by serde itself — the same accept set and the same last-one-wins
/// as `rows::parse`'s `Value` (its map keeps the last duplicate key), without building every row's tree.
/// Only the `"id"` member's value is materialized; every other member is skipped as `IgnoredAny`.
struct RowId(Id);

impl<'de> serde::Deserialize<'de> for RowId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct IdVisitor;
        impl<'de> serde::de::Visitor<'de> for IdVisitor {
            type Value = Id;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Id, A::Error> {
                let mut last: Option<Result<String, ()>> = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "id" {
                        last = Some(match map.next_value::<serde_json::Value>()? {
                            serde_json::Value::String(s) => Ok(s),
                            _ => Err(()),
                        });
                    } else {
                        map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(match last {
                    None => Id::None,
                    Some(Ok(s)) => Id::One(s),
                    Some(Err(())) => Id::Suspect,
                })
            }
        }
        deserializer.deserialize_any(IdVisitor).map(RowId)
    }
}

/// What one span of room bytes scans to.
pub struct SpanScan {
    /// Every object row's (rid, absolute start, absolute end), including rows past `cov`.
    pub entries: Vec<(String, u64, u64)>,
    /// The absolute offset the index may claim coverage through (a line boundary, or `base`).
    pub cov: u64,
    /// The scan fault of the covered prefix: "undecodable" or "torn-rows".
    pub fault: Option<&'static str>,
    /// A row whose id is not a string: the room stays on the whole-read path.
    pub suspect: bool,
}

/// `rows::parse`'s contract without building every row: the same lossy text and accept set, strict
/// UTF-8 first, non-empty lines that are not JSON objects are torn, and each object's id is taken by
/// `RowId`. When the bytes are not UTF-8, coverage stops at the last line boundary before the bad
/// sequence — those bytes are rescanned once the file grows past them — while rows and the
/// "undecodable" fault are still reported, as `parse` reports them (lossy).
pub fn scan_span(data: &[u8], base: u64) -> SpanScan {
    let (scan_len, undecodable) = match std::str::from_utf8(data) {
        Ok(_) => (data.len(), false),
        Err(e) => (last_newline_end(&data[..e.valid_up_to()]), true),
    };
    let (mut entries, mut raw, mut objects, mut suspect, mut pos) = (Vec::new(), 0usize, 0usize, false, 0u64);
    let pieces: Vec<&[u8]> = data.split(|&b| b == b'\n').collect();
    let last = pieces.len().saturating_sub(1);
    for (n, chunk) in pieces.iter().enumerate() {
        let end = pos + chunk.len() as u64 + u64::from(n < last);
        let counted = pos < scan_len as u64;
        if !chunk.is_empty() {
            raw += usize::from(counted);
            let k = chunk.iter().position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n')).unwrap_or(chunk.len());
            if chunk.get(k) == Some(&b'{') {
                // RowId reads the same lossy text `rows::parse` feeds `Value`, so it accepts exactly
                // the object lines parse counts — including rows past an undecodable byte.
                if let Ok(row) = serde_json::from_str::<RowId>(&String::from_utf8_lossy(chunk)) {
                    objects += usize::from(counted);
                    match row.0 {
                        Id::One(id) => entries.push((id, base + pos, base + end)),
                        Id::None => {}
                        Id::Suspect => suspect = true,
                    }
                }
            }
        }
        pos = end;
    }
    let fault = if undecodable { Some("undecodable") } else if raw != objects { Some("torn-rows") } else { None };
    // Coverage ends at the last newline inside the scanned bytes: a final unterminated line is
    // reported (parse counts it too) but not covered, so the tail that completes it is rescanned —
    // a duplicate entry names the same row and locate dedups by id.
    SpanScan { entries, cov: base + last_newline_end(&data[..scan_len]) as u64, fault, suspect }
}

/// Append the rows and mark one tail scan found to the room's idx file, best-effort: a failed write
/// leaves the index behind, and the next read catches up again (duplicate entries are harmless —
/// `locate` resolves by id, and the same span names the same row).
fn append_idx(path: &Path, dev: u64, ino: u64, cov: u64, fault: Option<&str>, entries: &[(String, u64, u64)]) {
    let Some(line) = format_idx(dev, ino, cov, fault, entries) else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // fail-open-allow: a cache append that fails leaves the index behind; the next read catches up again
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Scan `from..` of the room file; None sends the caller to the whole-file path (replaced, unreadable, or suspect).
fn read_tail(path: &Path, dev: u64, ino: u64, from: u64) -> Option<SpanScan> {
    // fail-open-allow: a tail that will not open or was replaced sends the caller to the whole-file path
    let mut f = std::fs::File::open(path).ok()?;
    let meta = f.metadata().ok()?;
    if (meta.dev(), meta.ino()) != (dev, ino) {
        return None;
    }
    f.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let scan = scan_span(&buf, from);
    (!scan.suspect).then_some(scan)
}

fn catch_up(path: &Path, ip: &Path, dev: u64, ino: u64, from: u64, entries: &mut Vec<(String, u64, u64)>, fault: &mut Option<String>) -> bool {
    let Some(scan) = read_tail(path, dev, ino, from) else { return false };
    let merged = merge_fault(fault.take(), scan.fault);
    append_idx(ip, dev, ino, scan.cov, merged.as_deref(), &scan.entries);
    entries.extend(scan.entries);
    *fault = merged;
    true
}

/// The whole-file path: read the lane once, scan it, and (re)write its index from what was found.
enum Whole {
    Covered { dev: u64, ino: u64, entries: Vec<(String, u64, u64)>, cov: u64, fault: Option<&'static str> },
    Suspect,
    Empty,
    Unreadable,
}

fn scan_whole(path: &Path) -> Whole {
    // fail-open-allow: a lane that will not open is "unreadable", exactly what read_checked reports
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Whole::Empty,
        Err(_) => return Whole::Unreadable,
    };
    let mut buf = Vec::new();
    let Ok(meta) = f.read_to_end(&mut buf).and_then(|_| f.metadata()) else {
        return Whole::Unreadable;
    };
    let scan = scan_span(&buf, 0);
    if scan.suspect {
        Whole::Suspect
    } else {
        Whole::Covered { dev: meta.dev(), ino: meta.ino(), entries: scan.entries, cov: scan.cov, fault: scan.fault }
    }
}

/// Write a room's whole index from a `read_checked` the caller already paid for (the suspect path):
/// the same rids `locate` computes, through `py_str`, so even a row the scan cannot name is
/// indexed once the whole read has named it. A rid the TSV cannot hold keeps the room unindexed.
pub fn build(store: &ChatStore, room: &str, checked: &Checked) {
    let Some((dev, ino, size)) = checked.identity else { return };
    let entries: Vec<(String, u64, u64)> = checked
        .rows
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            let rid = m.get("id").map(crate::render::py_str).filter(|s| !s.is_empty() && s != "None")?;
            Some((rid, if i == 0 { 0 } else { checked.ends[i - 1] }, checked.ends[i]))
        })
        .collect();
    if let Some(out) = format_idx(dev, ino, size, checked.fault.as_deref(), &entries) {
        write_idx_atomic(&idx_path(store, room), &out);
    }
}

/// Whether a row id answers an asked id exactly or by one of the asked prefixes.
fn wanted(rid: &str, tids: &BTreeSet<String>, prefixes: &[String]) -> bool {
    tids.contains(rid) || prefixes.iter().any(|t| rid != t && rid.starts_with(t.as_str()))
}

/// The lane's rows matching `tids` (exact) and `prefixes`, from its index when it covers the file and
/// from one fast scan when it does not — never from a per-row JSON build unless a row is `suspect`.
pub fn scan_room(store: &ChatStore, room: &str, tids: &BTreeSet<String>, prefixes: &[String]) -> RoomScan {
    let path = store.room_path(room);
    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return covered(Vec::new(), None),
        Err(_) => return covered(Vec::new(), Some("unreadable".into())),
    };
    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
    let ip = idx_path(store, room);
    let (mut entries, mut fault, mut have) = (Vec::new(), None, false);
    // The held index answers the asked ids itself; only a lane it does not cover reads past it.
    let held = with_idx(store, &ip, |ents, marks| {
        let (_, _, mcov, mfault) = marks.iter().rev().find(|m| m.0 == dev && m.1 == ino).filter(|m| m.2 <= size)?;
        let hits: Vec<(String, u64, u64)> = ents
            .iter()
            .filter(|e| e.1 == dev && e.2 == ino && wanted(&e.0, tids, prefixes))
            .map(|e| (e.0.clone(), e.3, e.4))
            .collect();
        Some((hits, *mcov, (!mfault.is_empty()).then(|| mfault.clone())))
    })
    .flatten();
    if let Some((hits, mcov, mfault)) = held {
        entries = hits;
        fault = mfault;
        have = mcov >= size || catch_up(&path, &ip, dev, ino, mcov, &mut entries, &mut fault);
    }
    if !have {
        match scan_whole(&path) {
            Whole::Covered { dev, ino, entries: es, cov, fault: f } => {
                let Some(lines) = format_idx(dev, ino, cov, f, &es) else { return RoomScan::Suspect };
                write_idx_atomic(&ip, &lines);
                entries = es;
                fault = f.map(str::to_string);
            }
            Whole::Suspect => return RoomScan::Suspect,
            Whole::Empty => return covered(Vec::new(), None),
            Whole::Unreadable => return covered(Vec::new(), Some("unreadable".into())),
        }
    }
    let mut found = Vec::new();
    for (rid, _, _) in &entries {
        if tids.contains(rid.as_str()) {
            found.push((rid.clone(), rid.clone(), true));
        }
        for t in prefixes {
            if rid != t && rid.starts_with(t.as_str()) {
                found.push((t.clone(), rid.clone(), false));
            }
        }
    }
    covered(found, fault)
}

fleetd_infra::heap_size!(HeldIdx; entries, marks);

/// The held idx parses, dropped whole past `chat.rowindex_hold_bytes` of idx file bytes (file bytes, not heap).
pub(crate) fn census(store: &ChatStore) -> Vec<fleetd_infra::heap::Reading> {
    let budget = store.settings().usize("chat.rowindex_hold_bytes") as u64;
    vec![fleetd_infra::heap::Reading::new("chat.rowindex.hold", "rowindex.rs:HOLD", "chat.rowindex_hold_bytes (of idx file bytes)")
        .bound_bytes(budget)
        .read(idx_hold(), |r, (held, _file_bytes)| r.entries(held.values().map(|h| h.entries.len()).sum()).bytes(fleetd_infra::heap::bytes_of(held)))]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_id_reads_the_last_string_id() {
        let line = br#"{"text":"say \"id\":\"fake\"","id":"abc123","n":{"id":"nested"}}"#;
        let text = std::str::from_utf8(line).unwrap();
        match serde_json::from_str::<RowId>(text).map(|r| r.0).unwrap() {
            Id::One(id) => assert_eq!(id, "abc123"),
            _ => panic!("id not found"),
        }
        match serde_json::from_str::<RowId>(r#"{"id":"a","id":"b"}"#).map(|r| r.0).unwrap() {
            Id::One(id) => assert_eq!(id, "b"),
            _ => panic!("last id not kept"),
        }
        match serde_json::from_str::<RowId>(r#"{"id":"a\u0062"}"#).map(|r| r.0).unwrap() {
            Id::One(id) => assert_eq!(id, "ab"),
            _ => panic!("escaped id not decoded"),
        }
        assert!(matches!(
            serde_json::from_str::<RowId>(r#"{"id":123}"#).map(|r| r.0).unwrap(),
            Id::Suspect
        ));
        assert!(matches!(
            serde_json::from_str::<RowId>(r#"{"idx":"x"}"#).map(|r| r.0).unwrap(),
            Id::None
        ));
        assert!(serde_json::from_str::<RowId>(r#"{"id":"a"} trailing"#).is_err());
    }

    /// The held total is the sum of the held parses' offsets: an idx file replaced under its held parse (a rebuild) takes
    /// the old parse's bytes out of the total, or the total over-counts and clears every held parse early.
    #[test]
    fn a_replaced_idx_takes_its_old_bytes_out_of_the_held_total() {
        let dir = std::env::temp_dir().join(format!("gen5-rowindex-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = ChatStore::new(dir.join("chat"), &dir);
        let path = dir.join("lane.idx");
        let invariant = || {
            let hold = idx_hold().lock().unwrap_or_else(|e| e.into_inner());
            let (held, total) = &*hold;
            assert_eq!(*total, held.values().map(|h| h.off).sum::<u64>(), "held total drifted from its parses");
        };
        let line = |rid: &str| format!("r\t{rid}\t1\t2\t0\t10\n");
        std::fs::write(&path, line("aaaa0001").repeat(8)).unwrap();
        assert_eq!(with_idx(&store, &path, |e, _| e.len()), Some(8));
        invariant();
        for round in 0..3 {
            // A rebuild: a new file renamed over the old one, a new inode, a shorter body.
            let next = dir.join("lane.idx.new");
            std::fs::write(&next, line("bbbb0002").repeat(2 + round)).unwrap();
            std::fs::rename(&next, &path).unwrap();
            assert_eq!(with_idx(&store, &path, |e, _| e.len()), Some(2 + round));
            invariant();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_span_names_faults_as_parse_does() {
        let got = scan_span(b"{\"id\":\"a1\"}\nnot json\n", 0);
        assert_eq!(got.fault, Some("torn-rows"));
        assert_eq!(got.entries.len(), 1);
        let got = scan_span(b"{\"id\":\"a1\"}\n", 100);
        assert_eq!(got.cov, 100 + b"{\"id\":\"a1\"}\n".len() as u64);
        assert_eq!(got.entries[0].1, 100);
    }
}
