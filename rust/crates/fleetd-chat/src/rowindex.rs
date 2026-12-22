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
type IdxEntry = (String, u64, u64, u64, u64);
type IdxMark = (u64, u64, u64, String);
type IdxEntries = Vec<IdxEntry>;
type IdxMarks = Vec<IdxMark>;

/// One idx file as parsed so far: its identity, the offset past its last whole line,
/// what those lines hold, and compact sorted row-id indices (`sorted_rids`) for O(log N) lookup.
struct HeldIdx {
    dev: u64,
    ino: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    off: u64,
    probe: Vec<u8>,
    entries: IdxEntries,
    marks: IdxMarks,
    sorted_rids: Vec<u32>,
}

const RACY_WINDOW_NS: i128 = 2_000_000_000;
const PROBE_BYTES: u64 = 64;

#[cfg(test)]
thread_local! {
    static TEST_NOW_OFFSET_NS: std::cell::Cell<i128> = const { std::cell::Cell::new(0) };
    static TEST_IDX_OPENS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static TEST_IDX_FULL_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static TEST_IDX_READ_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn unix_now_ns() -> Option<i128> {
    let base = fleetd_infra::time::unix_now_ns()?;
    #[cfg(test)]
    {
        Some(base.saturating_add(TEST_NOW_OFFSET_NS.with(std::cell::Cell::get)))
    }
    #[cfg(not(test))]
    {
        Some(base)
    }
}

fn meta_times_ns(meta: &std::fs::Metadata) -> (i128, i128) {
    (
        i128::from(meta.mtime())
            .saturating_mul(1_000_000_000)
            .saturating_add(i128::from(meta.mtime_nsec())),
        i128::from(meta.ctime())
            .saturating_mul(1_000_000_000)
            .saturating_add(i128::from(meta.ctime_nsec())),
    )
}

fn is_settled(mtime_ns: i128, ctime_ns: i128) -> bool {
    let Some(now) = unix_now_ns() else {
        return false;
    };
    let latest = mtime_ns.max(ctime_ns);
    latest <= now && now.saturating_sub(latest) >= RACY_WINDOW_NS
}

/// Head/tail bytes sampled on an open descriptor to detect same-inode in-place rewrites
/// without re-reading the entire idx file.
fn probe_idx(file: &std::fs::File, len: u64) -> Option<Vec<u8>> {
    if len == 0 {
        return Some(Vec::new());
    }
    let take = PROBE_BYTES.min(len) as usize;
    let mut head = vec![0u8; take];
    file.read_exact_at(&mut head, 0).ok()?;
    let mut tail = vec![0u8; take];
    file.read_exact_at(&mut tail, len - take as u64).ok()?;
    head.push(0);
    head.extend(tail);
    Some(head)
}

impl HeldIdx {
    fn index_new_entries(&mut self, prev_len: usize) {
        if self.entries.len() > u32::MAX as usize {
            self.sorted_rids.clear();
            return;
        }
        let added = self.entries.len().saturating_sub(prev_len);
        if added == 0 {
            return;
        }
        if prev_len == 0 || self.sorted_rids.len() != prev_len || added > 32 {
            self.sorted_rids.clear();
            self.sorted_rids.reserve(self.entries.len());
            for i in 0..self.entries.len() {
                self.sorted_rids.push(i as u32);
            }
            self.sorted_rids
                .sort_unstable_by(|&a, &b| self.entries[a as usize].0.cmp(&self.entries[b as usize].0));
            return;
        }
        for i in prev_len..self.entries.len() {
            let rid = self.entries[i].0.as_str();
            let pos = self
                .sorted_rids
                .partition_point(|&idx| self.entries[idx as usize].0.as_str() < rid);
            self.sorted_rids.insert(pos, i as u32);
        }
    }

    fn lookup_hits(
        &self,
        dev: u64,
        ino: u64,
        tids: &BTreeSet<String>,
        prefixes: &[String],
    ) -> Vec<(String, u64, u64)> {
        if self.sorted_rids.len() != self.entries.len() {
            return self
                .entries
                .iter()
                .filter(|e| e.1 == dev && e.2 == ino && wanted(&e.0, tids, prefixes))
                .map(|e| (e.0.clone(), e.3, e.4))
                .collect();
        }
        let mut matched = BTreeSet::new();
        for tid in tids {
            let start = self
                .sorted_rids
                .partition_point(|&idx| self.entries[idx as usize].0.as_str() < tid.as_str());
            for &idx in &self.sorted_rids[start..] {
                let i = idx as usize;
                let e = &self.entries[i];
                if e.0.as_str() != tid.as_str() {
                    break;
                }
                if e.1 == dev && e.2 == ino {
                    matched.insert(i);
                }
            }
        }
        for pref in prefixes {
            let start = self
                .sorted_rids
                .partition_point(|&idx| self.entries[idx as usize].0.as_str() < pref.as_str());
            for &idx in &self.sorted_rids[start..] {
                let i = idx as usize;
                let e = &self.entries[i];
                if !e.0.starts_with(pref.as_str()) {
                    break;
                }
                if e.0.as_str() != pref.as_str() && e.1 == dev && e.2 == ino {
                    matched.insert(i);
                }
            }
        }
        matched
            .into_iter()
            .map(|i| {
                let e = &self.entries[i];
                (e.0.clone(), e.3, e.4)
            })
            .collect()
    }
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

/// `f` over an idx file's `(held, tail_entries, tail_marks)`, or None when it is absent or any line
/// is not the format.
///
/// O(WHAT WAS APPENDED) with a zero-open stat fast path when settled: an unchanged idx file past the
/// 2-second racy window is served in place from `idx_hold()` without opening, seeking, reading, or
/// querying settings under the lock. A fresh (racy-window), grown, or replaced file opens via
/// `open_no_follow`, verifies `(dev, ino)`, size/stamps, and the head+tail probe on the open
/// descriptor, and keeps the held parse and append offset when unchanged or appended (re-reading
/// from 0 only on replacement, truncation, stamp mismatch at equal size, or probe mismatch).
fn with_idx_held<T>(
    store: &ChatStore,
    path: &Path,
    f: impl FnOnce(&HeldIdx, &[IdxEntry], &[IdxMark]) -> T,
) -> Option<T> {
    // fail-open-allow: the index is a cache — an unreadable or non-regular one is no index,
    // and the lane falls back to the whole read.
    let smeta = std::fs::symlink_metadata(path).ok()?;
    if !smeta.is_file() {
        return None;
    }
    let (sdev, sino, slen) = (smeta.dev(), smeta.ino(), smeta.len());
    let (smtime, sctime) = meta_times_ns(&smeta);
    if is_settled(smtime, sctime) {
        let hold = idx_hold().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = hold.0.get(path) {
            if (h.dev, h.ino, h.off) == (sdev, sino, slen)
                && (h.mtime_ns, h.ctime_ns) == (smtime, sctime)
            {
                return Some(f(h, &[], &[]));
            }
        }
    }

    // Read settings budget outside the hold mutex so we never nest idx_hold -> settings::HELD.
    let budget = store.settings().usize("chat.rowindex_hold_bytes") as u64;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let mut fh = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        Ok(fh) => fh,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!("fleetd: chat.rowindex: index {} unreadable ({e}); falling back to whole scan", path.display());
            return None;
        }
    };
    #[cfg(test)]
    TEST_IDX_OPENS.with(|c| c.set(c.get() + 1));
    let meta = fh.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
    let (mtime_ns, ctime_ns) = meta_times_ns(&meta);

    let mut hold = idx_hold().lock().unwrap_or_else(|e| e.into_inner());
    let (held, total) = &mut *hold;
    // The held parse leaves the total whether it is kept or replaced: a replaced file's bytes leave with it.
    let old = held.remove(path);
    *total = total.saturating_sub(old.as_ref().map_or(0, |h| h.off));
    let can_reuse = |h: &HeldIdx| {
        (h.dev, h.ino) == (dev, ino)
            && h.off <= size
            && !(h.off == size && (h.mtime_ns, h.ctime_ns) != (mtime_ns, ctime_ns))
            && (h.off == 0 || probe_idx(&fh, h.off).as_ref() == Some(&h.probe))
    };
    let mut h = old.filter(can_reuse).unwrap_or(HeldIdx {
        dev,
        ino,
        mtime_ns,
        ctime_ns,
        off: 0,
        probe: Vec::new(),
        entries: Vec::new(),
        marks: Vec::new(),
        sorted_rids: Vec::new(),
    });
    h.mtime_ns = mtime_ns;
    h.ctime_ns = ctime_ns;
    let mut tail_entries = Vec::new();
    let mut tail_marks = Vec::new();
    if h.off < size {
        #[cfg(test)]
        if h.off == 0 {
            TEST_IDX_FULL_READS.with(|c| c.set(c.get() + 1));
        }
        let mut data = Vec::new();
        fh.seek(SeekFrom::Start(h.off)).ok()?;
        fh.read_to_end(&mut data).ok()?;
        #[cfg(test)]
        TEST_IDX_READ_BYTES.with(|c| c.set(c.get() + data.len() as u64));
        let whole = last_newline_end(&data);
        let prev_len = h.entries.len();
        parse_idx(&data[..whole], &mut h.entries, &mut h.marks)?;
        h.index_new_entries(prev_len);
        h.off += whole as u64;
        if whole > 0 {
            h.probe = probe_idx(&fh, h.off).unwrap_or_default();
        }
        // A last line with no newline is still being written: read with this call, never held.
        parse_idx(&data[whole..], &mut tail_entries, &mut tail_marks)?;
    }
    let out = f(&h, &tail_entries, &tail_marks);
    if *total + h.off > budget {
        held.clear();
        *total = 0;
    }
    *total += h.off;
    held.insert(path.to_path_buf(), h);
    Some(out)
}

#[cfg(test)]
fn with_idx<T>(store: &ChatStore, path: &Path, f: impl FnOnce(&IdxEntries, &IdxMarks) -> T) -> Option<T> {
    with_idx_held(store, path, |h, tail_e, tail_m| {
        if tail_e.is_empty() && tail_m.is_empty() {
            f(&h.entries, &h.marks)
        } else {
            let (mut e, mut m) = (h.entries.clone(), h.marks.clone());
            e.extend(tail_e.iter().cloned());
            m.extend(tail_m.iter().cloned());
            f(&e, &m)
        }
    })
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
    const MAX_TAIL_BYTES: u64 = 4 << 20;
    if id.is_empty() {
        return None;
    }
    let ip = idx_path(store, room);
    let wanted_set = BTreeSet::from([id.to_owned()]);
    let (mcov, mut spans) = with_idx_held(store, &ip, |h, tail_e, tail_m| {
        let (_, _, mcov, mfault) = tail_m
            .iter()
            .rev()
            .chain(h.marks.iter().rev())
            .find(|m| m.0 == dev && m.1 == ino)
            .filter(|m| m.2 <= size)?;
        if !mfault.is_empty() {
            return None;
        }
        let mut out: Vec<(u64, u64)> = h
            .lookup_hits(dev, ino, &wanted_set, &[])
            .into_iter()
            .filter(|(rid, off, end)| rid == id && *off < *end && *end <= *mcov)
            .map(|(_, off, end)| (off, end))
            .collect();
        for e in tail_e {
            if e.0 == id && e.1 == dev && e.2 == ino && e.3 < e.4 && e.4 <= *mcov {
                out.push((e.3, e.4));
            }
        }
        Some((*mcov, out))
    })??;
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
            if rid == id && off < end && end <= size {
                spans.push((off, end));
            }
        }
    }
    spans.sort_unstable();
    spans.dedup();
    Some(spans)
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
    // The held index answers the asked ids itself in O(log N) via `sorted_rids`;
    // only a lane it does not cover reads past it.
    let held = with_idx_held(store, &ip, |h, tail_e, tail_m| {
        let (_, _, mcov, mfault) = tail_m
            .iter()
            .rev()
            .chain(h.marks.iter().rev())
            .find(|m| m.0 == dev && m.1 == ino)
            .filter(|m| m.2 <= size)?;
        let mut hits = h.lookup_hits(dev, ino, tids, prefixes);
        for e in tail_e {
            if e.1 == dev && e.2 == ino && wanted(&e.0, tids, prefixes) {
                hits.push((e.0.clone(), e.3, e.4));
            }
        }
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

fleetd_infra::heap_size!(HeldIdx; probe, entries, marks, sorted_rids);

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
        let dir = std::env::temp_dir().join(format!("fleetd-rowindex-hold-{}", std::process::id()));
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

    #[test]
    fn settled_idx_hits_in_place_without_reopen_and_binary_search_matches_linear_parity() {
        let dir = std::env::temp_dir().join(format!("fleet-rowindex-fast-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = ChatStore::new(dir.join("chat"), &dir);
        let room_path = store.room_path("fastroom");
        if let Some(p) = room_path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(
            &room_path,
            b"{\"id\":\"abcd0001\",\"text\":\"one\"}\n{\"id\":\"abcd0002\",\"text\":\"two\"}\n{\"id\":\"zzzz9999\",\"text\":\"three\"}\n",
        )
        .unwrap();

        let prev = TEST_NOW_OFFSET_NS.with(|c| {
            let old = c.get();
            c.set(old.saturating_add(5_000_000_000));
            old
        });
        struct ResetOffset(i128);
        impl Drop for ResetOffset {
            fn drop(&mut self) {
                TEST_NOW_OFFSET_NS.with(|c| c.set(self.0));
            }
        }
        let _reset = ResetOffset(prev);

        let tids: BTreeSet<String> = ["abcd0001".to_string()].into_iter().collect();
        let prefixes = vec!["abcd".to_string()];

        // First scan builds the .idx file.
        match scan_room(&store, "fastroom", &tids, &prefixes) {
            RoomScan::Covered { found, fault } => {
                assert_eq!(fault, None);
                assert!(found.contains(&("abcd0001".to_string(), "abcd0001".to_string(), true)));
                assert!(found.contains(&("abcd".to_string(), "abcd0001".to_string(), false)));
                assert!(found.contains(&("abcd".to_string(), "abcd0002".to_string(), false)));
                assert_eq!(found.len(), 3);
            }
            RoomScan::Suspect => panic!("expected covered"),
        }

        // Second scan populates HeldIdx (1 open).
        let opens_before_populate = TEST_IDX_OPENS.with(std::cell::Cell::get);
        let _ = scan_room(&store, "fastroom", &tids, &prefixes);
        let opens_after_populate = TEST_IDX_OPENS.with(std::cell::Cell::get);
        assert_eq!(opens_after_populate, opens_before_populate + 1);

        // Third scan hits the settled in-place fast path with ZERO file opens and exact parity.
        match scan_room(&store, "fastroom", &tids, &prefixes) {
            RoomScan::Covered { found, fault } => {
                assert_eq!(fault, None);
                assert_eq!(found.len(), 3);
            }
            RoomScan::Suspect => panic!("expected covered"),
        }
        assert_eq!(
            TEST_IDX_OPENS.with(std::cell::Cell::get),
            opens_after_populate,
            "settled unchanged idx must not reopen file on warm scan"
        );

        // Live append to room catches up and finds the new row immediately.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&room_path).unwrap();
            f.write_all(b"{\"id\":\"abcd0003\",\"text\":\"four\"}\n").unwrap();
        }
        match scan_room(&store, "fastroom", &tids, &prefixes) {
            RoomScan::Covered { found, fault } => {
                assert_eq!(fault, None);
                assert!(found.contains(&("abcd".to_string(), "abcd0003".to_string(), false)));
                assert_eq!(found.len(), 4);
            }
            RoomScan::Suspect => panic!("expected covered"),
        }

        // Symlinked idx file is refused safely by open_no_follow / symlink_metadata and falls back cleanly.
        let ip = idx_path(&store, "fastroom");
        let outside = dir.join("outside.idx");
        std::fs::write(&outside, b"r\tfake\t1\t1\t0\t1\n").unwrap();
        let _ = std::fs::remove_file(&ip);
        std::os::unix::fs::symlink(&outside, &ip).unwrap();
        assert!(with_idx(&store, &ip, |e, _| e.len()).is_none(), "symlinked idx must be refused");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fresh_idx_warm_read_and_append_keep_offset_without_rereading_from_zero() {
        let dir = std::env::temp_dir().join(format!("fleet-rowindex-fresh-warm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = ChatStore::new(dir.join("chat"), &dir);
        let path = dir.join("lane.idx");

        let mut initial = String::new();
        for i in 0..20 {
            let _ = writeln!(initial, "r\taaaa{i:04}\t1\t2\t{}\t{}", i * 10, (i + 1) * 10);
        }
        std::fs::write(&path, &initial).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let (mtime_ns, ctime_ns) = meta_times_ns(&meta);
        assert!(!is_settled(mtime_ns, ctime_ns), "freshly written idx must sit inside the racy window");

        // Cold read parses whole file from offset 0.
        let opens_0 = TEST_IDX_OPENS.with(std::cell::Cell::get);
        let full_0 = TEST_IDX_FULL_READS.with(std::cell::Cell::get);
        let bytes_0 = TEST_IDX_READ_BYTES.with(std::cell::Cell::get);
        assert_eq!(with_idx(&store, &path, |e, _| e.len()), Some(20));
        assert_eq!(TEST_IDX_OPENS.with(std::cell::Cell::get), opens_0 + 1);
        assert_eq!(TEST_IDX_FULL_READS.with(std::cell::Cell::get), full_0 + 1);
        assert_eq!(TEST_IDX_READ_BYTES.with(std::cell::Cell::get), bytes_0 + initial.len() as u64);

        // Immediate warm read at equal size within the 2s window opens and checks the descriptor,
        // keeps the held parse at offset == size, and reads 0 bytes from offset 0.
        let opens_1 = TEST_IDX_OPENS.with(std::cell::Cell::get);
        let full_1 = TEST_IDX_FULL_READS.with(std::cell::Cell::get);
        let bytes_1 = TEST_IDX_READ_BYTES.with(std::cell::Cell::get);
        assert_eq!(with_idx(&store, &path, |e, _| e.len()), Some(20));
        assert_eq!(TEST_IDX_OPENS.with(std::cell::Cell::get), opens_1 + 1);
        assert_eq!(TEST_IDX_FULL_READS.with(std::cell::Cell::get), full_1);
        assert_eq!(TEST_IDX_READ_BYTES.with(std::cell::Cell::get), bytes_1);

        // Immediate append within the 2s window keeps the append offset and reads ONLY the delta.
        let tail = "r\tbbbb0020\t1\t2\t200\t210\nr\tbbbb0021\t1\t2\t210\t220\n";
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(tail.as_bytes()).unwrap();
        }
        let opens_2 = TEST_IDX_OPENS.with(std::cell::Cell::get);
        let full_2 = TEST_IDX_FULL_READS.with(std::cell::Cell::get);
        let bytes_2 = TEST_IDX_READ_BYTES.with(std::cell::Cell::get);
        let got = with_idx(&store, &path, |e, _| (e.len(), e.last().map(|r| r.0.clone()))).unwrap();
        assert_eq!(got, (22, Some("bbbb0021".to_string())));
        assert_eq!(TEST_IDX_OPENS.with(std::cell::Cell::get), opens_2 + 1);
        assert_eq!(TEST_IDX_FULL_READS.with(std::cell::Cell::get), full_2);
        assert_eq!(TEST_IDX_READ_BYTES.with(std::cell::Cell::get), bytes_2 + tail.len() as u64);

        // Second immediate warm read after append again keeps offset without re-reading.
        let full_3 = TEST_IDX_FULL_READS.with(std::cell::Cell::get);
        let bytes_3 = TEST_IDX_READ_BYTES.with(std::cell::Cell::get);
        assert_eq!(with_idx(&store, &path, |e, _| e.len()), Some(22));
        assert_eq!(TEST_IDX_FULL_READS.with(std::cell::Cell::get), full_3);
        assert_eq!(TEST_IDX_READ_BYTES.with(std::cell::Cell::get), bytes_3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fresh_idx_detects_rename_replacement_and_same_size_inplace_rewrite() {
        let dir = std::env::temp_dir().join(format!("fleet-rowindex-fresh-rewrite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = ChatStore::new(dir.join("chat"), &dir);
        let path = dir.join("lane.idx");

        let make_body = |prefix: &str, count: usize| -> String {
            let mut out = String::new();
            for i in 0..count {
                let _ = writeln!(out, "r\t{prefix}{i:04}\t1\t2\t{}\t{}", i * 10, (i + 1) * 10);
            }
            out
        };

        let body_a = make_body("aaaa", 12);
        std::fs::write(&path, &body_a).unwrap();
        let got_a = with_idx(&store, &path, |e, _| (e.len(), e[0].0.clone(), e[11].0.clone())).unwrap();
        assert_eq!(got_a, (12, "aaaa0000".to_string(), "aaaa0011".to_string()));

        // 1. Same-size atomic rename replacement within the 2s window reloads from offset 0.
        let body_b = make_body("bbbb", 12);
        assert_eq!(body_a.len(), body_b.len());
        let next = dir.join("lane.idx.next");
        std::fs::write(&next, &body_b).unwrap();
        std::fs::rename(&next, &path).unwrap();
        let full_before = TEST_IDX_FULL_READS.with(std::cell::Cell::get);
        let got_b = with_idx(&store, &path, |e, _| (e.len(), e[0].0.clone(), e[11].0.clone())).unwrap();
        assert_eq!(got_b, (12, "bbbb0000".to_string(), "bbbb0011".to_string()));
        assert_eq!(TEST_IDX_FULL_READS.with(std::cell::Cell::get), full_before + 1);

        // 2. Same-inode, same-size in-place rewrite changing only the tail (past the 64-byte head)
        //    within the 2s window is detected by the open-descriptor probe/stamp check and reloaded.
        let before_meta = std::fs::metadata(&path).unwrap();
        let mut body_tail_rewrite = make_body("bbbb", 11);
        let _ = writeln!(body_tail_rewrite, "r\tzzzz0011\t1\t2\t110\t120");
        assert_eq!(body_tail_rewrite.len(), body_b.len());
        std::fs::write(&path, &body_tail_rewrite).unwrap();
        let after_meta = std::fs::metadata(&path).unwrap();
        assert_eq!((before_meta.dev(), before_meta.ino()), (after_meta.dev(), after_meta.ino()));
        let full_before = TEST_IDX_FULL_READS.with(std::cell::Cell::get);
        let got_tail = with_idx(&store, &path, |e, _| (e.len(), e[0].0.clone(), e[11].0.clone())).unwrap();
        assert_eq!(got_tail, (12, "bbbb0000".to_string(), "zzzz0011".to_string()));
        assert_eq!(TEST_IDX_FULL_READS.with(std::cell::Cell::get), full_before + 1);

        // 3. Same-inode in-place rewrite that grows larger than the old offset is also caught by probe_idx.
        let body_c = make_body("cccc", 15);
        assert!(body_c.len() > body_tail_rewrite.len());
        std::fs::write(&path, &body_c).unwrap();
        let full_before = TEST_IDX_FULL_READS.with(std::cell::Cell::get);
        let got_c = with_idx(&store, &path, |e, _| (e.len(), e[0].0.clone(), e[14].0.clone())).unwrap();
        assert_eq!(got_c, (15, "cccc0000".to_string(), "cccc0014".to_string()));
        assert_eq!(TEST_IDX_FULL_READS.with(std::cell::Cell::get), full_before + 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
