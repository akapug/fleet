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
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};

const IDX_FAMILY: &str = "rowindex";

fn idx_path(store: &ChatStore, room: &str) -> PathBuf {
    store.state_path(IDX_FAMILY, &format!("{}.idx", slug(room)))
}

/// What `scan_room` answers for one lane.
pub enum RoomScan {
    /// The lane's matching rows without a whole-lane JSON parse: (asked id, row id, exact) hits and
    /// the lane's scan fault, exactly what `locate` reads off `read_checked_render`.
    Covered { found: Vec<(String, String, bool)>, fault: Option<String> },
    /// A row the index cannot name safely (a non-string id): the caller reads the lane
    /// whole, as it always did, and `build` may index what that read found.
    Suspect,
}

fn covered(found: Vec<(String, String, bool)>, fault: Option<String>) -> RoomScan {
    RoomScan::Covered { found, fault }
}

/// What a room's idx file holds of the room file it was asked about: the wanted rows' spans in the order they stand there,
/// how far it covers the file, and the scan fault up to there.
struct Indexed {
    hits: Vec<(String, u64, u64)>,
    cov: u64,
    fault: Option<String>,
}

/// The idx file, read whole each time (it lies in tmpfs), for the room file `(dev, ino)` of `size` bytes. None when there is
/// none, any line is not the format (a torn write reads as no index, never as a wrong one), or no mark covers that file.
fn read_idx(path: &Path, dev: u64, ino: u64, size: u64, wanted: impl Fn(&str) -> bool) -> Option<Indexed> {
    let data = match fleetd_infra::fs::read_regular(path) {
        Ok(data) => data,
        // fail-open-allow: the index is a cache: without one that reads, the lane falls back to the whole read
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!("fleetd: chat.rowindex: index {} unreadable ({e}); falling back to whole scan", path.display());
            return None;
        }
    };
    let (mut hits, mut mark) = (Vec::new(), None);
    for line in std::str::from_utf8(&data).ok()?.split('\n').filter(|l| !l.is_empty()) {
        let mut f = line.split('\t');
        let (kind, rid) = (f.next()?, f.next()?);
        let num = |word: Option<&str>| word?.parse::<u64>().ok();
        match kind {
            "r" if !rid.is_empty() => {
                let (of, off, end) = ((num(f.next())?, num(f.next())?), num(f.next())?, num(f.next())?);
                if of == (dev, ino) && wanted(rid) { hits.push((rid.to_owned(), off, end)); }
            }
            "m" => {
                let (of, cov, fault) = ((num(Some(rid))?, num(f.next())?), num(f.next())?, f.next()?);
                if of == (dev, ino) { mark = Some((cov, fault)); }
            }
            _ => return None,
        }
        if f.next().is_some() { return None; }
    }
    let (cov, fault) = mark.filter(|(cov, _)| *cov <= size)?;
    Some(Indexed { hits, cov, fault: (!fault.is_empty()).then(|| fault.to_owned()) })
}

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
    if let Ok(mut f) = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().create(true).append(true), true) {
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
    // fail-open-allow: a lane that will not open is "unreadable", exactly what read_checked_render reports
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

/// Write a room's whole index from a `read_checked_render` the caller already paid for (the suspect path):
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

/// Validate clean index coverage `[0..mcov)` + optional clean tail `[mcov..size)` (capped at 4 MiB,
/// advancing `.idx` for complete appended rows) and return all matching `(rid, off, end)` entries.
fn read_clean_entries(
    store: &ChatStore,
    room: &str,
    file: &std::fs::File,
    dev: u64,
    ino: u64,
    size: u64,
    wanted: impl Fn(&str) -> bool,
) -> Option<Vec<(String, u64, u64)>> {
    const MAX_TAIL_BYTES: u64 = 4 << 20;
    let ip = idx_path(store, room);
    let held = read_idx(&ip, dev, ino, size, &wanted)?;
    if held.fault.is_some() { return None; }
    let mcov = held.cov;
    let mut entries: Vec<(String, u64, u64)> = held
        .hits
        .into_iter()
        .filter(|(_, off, end)| off < end && *end <= mcov)
        .collect();
    if mcov > 0 {
        let mut nl = [0u8; 1];
        if file.read_exact_at(&mut nl, mcov - 1).is_err() || nl[0] != b'\n' {
            return None;
        }
    }
    if mcov < size {
        let tail_len = size - mcov;
        if tail_len > MAX_TAIL_BYTES {
            return None;
        }
        let mut buf = vec![0u8; tail_len as usize];
        file.read_exact_at(&mut buf, mcov).ok()?;
        let scan = scan_span(&buf, mcov);
        if scan.suspect || scan.fault.is_some() {
            return None;
        }
        // Like catch_up, advance coverage after paying for a clean tail. Without this,
        // every post rescans all growth since the last locate. Never persist a partial row.
        if scan.cov > mcov {
            let complete = scan.entries.partition_point(|(_, _, end)| *end <= scan.cov);
            append_idx(&ip, dev, ino, scan.cov, None, &scan.entries[..complete]);
        }
        for (rid, off, end) in scan.entries {
            if wanted(&rid) && off < end && end <= size {
                entries.push((rid, off, end));
            }
        }
    }
    Some(entries)
}

/// Look up all `(off, end)` byte spans of `id` in `room` using its persistent `.idx` file when
/// the index cleanly covers `(dev, ino)` up to `mcov <= size` with no scan fault (`mfault.is_empty()`),
/// scanning only the uncovered tail `[mcov..size)` if `mcov < size` (and bounded to 4 MiB).
/// Returns `None` whenever the index is absent, stale, faulted, or cannot prove boundary parity so
/// callers fail closed to their full-room fallback.
pub(crate) fn lookup_id_spans_if_clean(
    store: &ChatStore,
    room: &str,
    file: &std::fs::File,
    dev: u64,
    ino: u64,
    size: u64,
    id: &str,
) -> Option<Vec<(u64, u64)>> {
    if id.is_empty() {
        return None;
    }
    let mut spans: Vec<(u64, u64)> = read_clean_entries(store, room, file, dev, ino, size, |rid| rid == id)?
        .into_iter()
        .map(|(_, off, end)| (off, end))
        .collect();
    spans.sort_unstable();
    spans.dedup();
    Some(spans)
}

/// Load a single-call `rid -> spans` map for `room` from its persistent `.idx` file once (with the
/// same clean-coverage and tail-verification parity as [`lookup_id_spans_if_clean`]). Callers that
/// check multiple ids against one room hold this map for the loop and drop it on return.
pub(crate) fn load_clean_index(
    store: &ChatStore,
    room: &str,
    file: &std::fs::File,
    dev: u64,
    ino: u64,
    size: u64,
) -> Option<std::collections::HashMap<String, Vec<(u64, u64)>>> {
    let entries = read_clean_entries(store, room, file, dev, ino, size, |_| true)?;
    let mut by_id: std::collections::HashMap<String, Vec<(u64, u64)>> = std::collections::HashMap::new();
    for (rid, off, end) in entries {
        by_id.entry(rid).or_default().push((off, end));
    }
    for spans in by_id.values_mut() {
        if spans.len() > 1 {
            spans.sort_unstable();
            spans.dedup();
        }
    }
    Some(by_id)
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
    if let Some(held) = read_idx(&ip, dev, ino, size, |rid| wanted(rid, tids, prefixes)) {
        (entries, fault) = (held.hits, held.fault);
        have = held.cov >= size || catch_up(&path, &ip, dev, ino, held.cov, &mut entries, &mut fault);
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

    #[test]
    fn scan_span_names_faults_as_parse_does() {
        let got = scan_span(b"{\"id\":\"a1\"}\nnot json\n", 0);
        assert_eq!(got.fault, Some("torn-rows"));
        assert_eq!(got.entries.len(), 1);
        let got = scan_span(b"{\"id\":\"a1\"}\n", 100);
        assert_eq!(got.cov, 100 + b"{\"id\":\"a1\"}\n".len() as u64);
        assert_eq!(got.entries[0].1, 100);
    }
    /// Ids and starts of ids are found through the idx file, a row posted since is caught up, and an idx file that is a link
    /// or holds a line out of format is no index: the room file answers.
    #[test]
    fn the_idx_file_names_what_the_room_holds() {
        let dir = std::env::temp_dir().join(format!("fleet-rowindex-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = ChatStore::new(dir.join("chat"), &dir);
        let room = store.room_path("lane");
        std::fs::create_dir_all(room.parent().unwrap()).unwrap();
        std::fs::write(&room, "{\"id\":\"abcd0001\"}\n{\"id\":\"abcd0002\"}\n{\"id\":\"zzzz9999\"}\n").unwrap();
        let ask = || match scan_room(&store, "lane", &BTreeSet::from(["abcd0001".to_owned()]), &["abcd".to_owned()]) {
            RoomScan::Covered { found, fault: None } => found.into_iter().map(|(_, id, whole)| (id, whole)).collect::<Vec<_>>(),
            _ => panic!("covered without a fault"),
        };
        let row = |id: &str, whole| (id.to_owned(), whole);
        let two = vec![row("abcd0001", true), row("abcd0001", false), row("abcd0002", false)];
        assert_eq!(ask(), two, "built");
        assert_eq!(ask(), two, "read");
        std::fs::OpenOptions::new().append(true).open(&room).unwrap().write_all(b"{\"id\":\"abcd0003\"}\n").unwrap();
        let three = [two.clone(), vec![row("abcd0003", false)]].concat();
        assert_eq!(ask(), three, "caught up");
        let idx = idx_path(&store, "lane");
        let whole = std::fs::read_to_string(&idx).unwrap();
        std::fs::write(&idx, whole.replacen('\n', "", 1)).unwrap();
        assert_eq!(ask(), three, "two lines run together");
        std::fs::write(dir.join("outside"), whole.replace("abcd0003", "abcd0009")).unwrap();
        std::fs::remove_file(&idx).unwrap();
        std::os::unix::fs::symlink(dir.join("outside"), &idx).unwrap();
        assert_eq!(ask(), three, "a link");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
