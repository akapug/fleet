//! Diagnostics over the kernel's lock table (`LOCK_TABLE`, `/proc/locks`): the rows joined into one
//! answer ([`lock_table`]), who holds a flock ([`flock_holder`]), and the refusal text a caller shows
//! when a lock was not had ([`lock_refusal`]). Also `GONE_ROOM`, the one file a lane's room leaves
//! behind for a day.

use super::read_regular;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The one file of the folder a lane's room leaves behind for a day (fleetd-tasks gone.rs). No room holds it: a claim takes it away.
pub const GONE_ROOM: &str = ".room-gone";

/// The kernel's lock table.
pub const LOCK_TABLE: &str = "/proc/locks";

/// The reads of the lock table one answer joins.
const LOCK_TABLE_READS: usize = 3;

/// The lock table at `path`, read [`LOCK_TABLE_READS`] times. The kernel hands it out a page at a time and finds its place
/// again by counting rows, so a lock any process lets go between two pages hides a row that stands (measured: 1 read in
/// 25000 beside three busy lockers). One read that lacks a lock is no proof nobody holds it. A row's number counts within
/// its own read alone: who matches rows by it asks each read, everyone else asks [`lock_table`].
pub fn lock_table_reads(path: &Path) -> io::Result<Vec<String>> {
    (0..LOCK_TABLE_READS)
        .map(|_| String::from_utf8(read_regular(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)))
        .collect()
}

/// Every row any of [`lock_table_reads`] shows, each once: a lock let go in between still stands here, never the reverse.
pub fn lock_table(path: &Path) -> io::Result<String> {
    let reads = lock_table_reads(path)?;
    let mut seen = std::collections::BTreeSet::new();
    let rows = reads.iter().flat_map(|read| read.lines())
        .filter(|row| seen.insert(row.split_once(' ').map_or(*row, |(_, lock)| lock)));
    Ok(rows.collect::<Vec<_>>().join("\n"))
}

/// The pid /proc/locks names for the flock on `lock`: None when nothing holds it, or the table does not read. The device
/// is left out: btrfs reports another there than stat does.
pub fn flock_holder(lock: &Path) -> Option<u32> {
    let inode = format!(":{}", fs::metadata(lock).ok()?.ino());
    let table = lock_table(Path::new(LOCK_TABLE)).ok()?;
    table.lines().map(|line| line.split_whitespace().collect::<Vec<_>>())
        .find(|cols| cols.len() > 5 && cols[1] == "FLOCK" && cols[5].ends_with(&inode))?[4].parse().ok()
}

/// What to say when the lock on `file` was not had. Another holder (`WouldBlock`, `TimedOut`) is `held`, the caller's own
/// words. Any other fault is no wait: it names the file, the reason and the act, since a retry meets it again.
pub fn lock_refusal(file: &Path, e: &io::Error, held: &str) -> String {
    if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) {
        return held.to_owned();
    }
    // The lock was had, and its ledger refused (chain::lock).
    if e.kind() == io::ErrorKind::InvalidData { return e.to_string(); }
    let at = file.display();
    let act = match fs::symlink_metadata(file) {
        Ok(meta) if meta.is_file() && meta.nlink() > 1 => format!(
            "the file has {} names (hard links) and must have one: find the others with `find {} -xdev -samefile {at}` and remove them",
            meta.nlink(),
            file.parent().unwrap_or(file).display(),
        ),
        _ => "fix that file, then try again".to_owned(),
    };
    format!("the lock {at} could not be had ({e}); waiting and retrying will not help: {act}")
}
