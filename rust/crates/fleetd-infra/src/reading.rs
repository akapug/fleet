//! One reading of the file a guard, an alarm or a number decides from: what is there, or why nothing can be said of it.
//!
//! So a decision reads its input here: the answer is the value, or an [`Unread`] that names the path and is one of
//! absent, stale since, or unreadable. It is an `Err`, so the caller has to say something for it: UNKNOWN on a
//! board, a refusal in a gate, never green. The `fail-open-reads` check refuses a caller that collapses it, and a
//! `NotFound` arm that answers green.
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::time::UtcTimestamp;

/// Why a decision's input says nothing.
#[derive(Clone, Debug, PartialEq)]
pub enum Unread {
    /// No file at the path: nothing writes it here, or it is written elsewhere.
    Absent(PathBuf),
    /// The file reads, and its last write is older than its reader takes as current.
    Stale { path: PathBuf, written: f64, age_s: f64, limit_s: f64 },
    /// The file is there and does not read.
    Failed(PathBuf, String),
}

impl std::fmt::Display for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent(path) => write!(f, "absent: no file at {}", path.display()),
            Self::Stale { path, written, age_s, limit_s } => {
                let since = UtcTimestamp::from_unix_parts(*written as i64, 0)
                    .map(UtcTimestamp::format_utc_seconds)
                    .unwrap_or_else(|| format!("epoch {written:.0}"));
                write!(f, "stale since {since}: {} is {:.1}h old, over the {:.1}h it is read for", path.display(), age_s / 3600.0, limit_s / 3600.0)
            }
            Self::Failed(path, why) => write!(f, "unreadable: {} ({why})", path.display()),
        }
    }
}

impl From<Unread> for String {
    fn from(u: Unread) -> String {
        u.to_string()
    }
}

/// The time `path` was last written, as an epoch second; an unread one is named.
pub fn written(path: &Path) -> Result<f64, Unread> {
    let meta = std::fs::metadata(path).map_err(|e| of_error(path, &e))?;
    if !meta.is_file() {
        return Err(Unread::Failed(path.to_path_buf(), "not a regular file".into()));
    }
    let at = meta.modified().map_err(|e| of_error(path, &e))?;
    Ok(epoch(at))
}

/// [`written`] as a reader for [`read`], for a decision that turns on the write time alone.
pub fn written_at(path: &Path) -> io::Result<f64> {
    std::fs::metadata(path)?.modified().map(epoch)
}

/// `path` read by `how`, when it is there and (with `limit_s`) was written within that many seconds of `now`.
pub fn read<T>(path: &Path, now: f64, limit_s: Option<f64>, how: impl FnOnce(&Path) -> io::Result<T>) -> Result<T, Unread> {
    let written = written(path)?;
    if let Some(limit_s) = limit_s {
        let age_s = now - written;
        if age_s > limit_s {
            return Err(Unread::Stale { path: path.to_path_buf(), written, age_s, limit_s });
        }
    }
    how(path).map_err(|e| of_error(path, &e))
}

/// The `Unread` an I/O error on `path` is.
pub fn of_error(path: &Path, e: &io::Error) -> Unread {
    match e.kind() {
        io::ErrorKind::NotFound => Unread::Absent(path.to_path_buf()),
        _ => Unread::Failed(path.to_path_buf(), e.to_string()),
    }
}

fn epoch(at: SystemTime) -> f64 {
    at.duration_since(UNIX_EPOCH).map_or_else(|e| -e.duration().as_secs_f64(), |d| d.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reading_is_the_value_or_says_absent_stale_since_or_unreadable() {
        let dir = std::env::temp_dir().join(format!("g5-reading-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ledger.jsonl");
        let take = |now: f64, limit: Option<f64>| read(&path, now, limit, crate::fs::read_regular);
        let gone = take(0.0, None).unwrap_err();
        assert_eq!(gone, Unread::Absent(path.clone()));
        assert!(gone.to_string().starts_with("absent: no file at "), "{gone}");
        std::fs::write(&path, "row\n").unwrap();
        let at = written(&path).unwrap();
        assert_eq!(take(at + 59.0, Some(60.0)).unwrap(), b"row\n");
        assert_eq!(take(at + 9e9, None).unwrap(), b"row\n", "no limit asks no age");
        let old = take(at + 7200.0, Some(60.0)).unwrap_err().to_string();
        assert!(old.starts_with("stale since 2") && old.contains("2.0h old") && old.contains("ledger.jsonl"), "{old}");
        assert!(matches!(read(&dir, at, None, crate::fs::read_regular), Err(Unread::Failed(..))));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
