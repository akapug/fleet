//! A bare git store's packs, rolled up before they grow without end.
//!
//! `--geometric=2` merges the small packs into the big one and keeps every object (no -a, no prune), so a reader
//! that found an object before still finds it, and a pack a writer makes meanwhile is not one it was asked to
//! merge. Loose objects go into a pack of their own the same way (measured: `count-objects` count 50 -> 0, packs
//! 1 -> 2).
//!
//! Whatever reads every ref (an upload's haves, the connectivity check after each unbundle, each push to a node)
//! then opened 75,050 files and inflated as many commits: 1.7 to 2.1 CPU-seconds a call, more than one core of the
//! hub day and night. Packed and with a graph: 0.16.
//!
//! The one lock is the store's own `fabd-compact.lock`, taken once and never waited on: a second roll-up finds it
//! held and goes away, and no reader or writer of the store (a fetch, a merge, a cat-file) ever takes it.

use crate::child;
use crate::fs::LockGuard;
use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

pub const MAX_PACKS: usize = 32;

/// The most a git answer may print before it is cut.
const GIT_MAX_BYTES: usize = 16 << 20;

/// The packs a bare store holds.
pub fn pack_count(bare: &Path) -> usize {
    fs::read_dir(bare.join("objects").join("pack"))
        .map(|dir| dir.filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().ends_with(".pack")).count())
        .unwrap_or(0)
}

/// The loose objects a bare store holds, estimated by one fan-out folder: `objects/17`'s entries times the 256
/// folders a full count would read (they spread evenly; a full `count-objects` walks them all). ~, not exact.
pub fn loose_objects(bare: &Path) -> usize {
    fs::read_dir(bare.join("objects").join("17"))
        .map(|dir| dir.flatten().count().saturating_mul(256))
        .unwrap_or(0)
}

/// Rolls a source store's packs, refs and commit graph up when it holds more packs than `max_packs`. -> Some(packs after), or None when none was
/// owed or another roll-up holds the store's fabd-compact.lock.
pub fn compact_store(bare: &Path, git_exe: &str, max_packs: usize, timeout: Duration) -> io::Result<Option<usize>> {
    if pack_count(bare) <= max_packs {
        return Ok(None);
    }
    // The refs before the graph: the graph names every commit a ref reaches. Its own fsync, since a torn graph is a store
    // whose every read fails.
    let refs: [&[&str]; 2] = [
        &["pack-refs", "--all"],
        &["-c", "core.fsync=commit-graph", "commit-graph", "write", "--reachable", "--split", "--no-progress"],
    ];
    roll(bare, git_exe, timeout, &[&[REPACK], &refs[..]].concat())
}

/// The roll-up itself, for a caller whose own measure says one is owed (packs, or loose objects a repack packs away
/// the same way). -> Some(packs after), or None while another roll-up holds the store's fabd-compact.lock.
pub fn roll_up(bare: &Path, git_exe: &str, timeout: Duration) -> io::Result<Option<usize>> {
    roll(bare, git_exe, timeout, &[REPACK])
}

const REPACK: &[&str] = &["-c", "pack.threads=1", "repack", "-d", "-q", "--geometric=2"];

fn roll(bare: &Path, git_exe: &str, timeout: Duration, steps: &[&[&str]]) -> io::Result<Option<usize>> {
    let Ok(lock) = LockGuard::try_exclusive(&bare.join("fabd-compact.lock")) else {
        return Ok(None);
    };
    for step in steps {
        let got = run_git_bounded(Command::new(git_exe).arg("--git-dir").arg(bare).args(*step), timeout)?;
        if !got.ok() {
            return Err(io::Error::other(format!("git {} failed: {}", step.join(" "), got.err_text().trim())));
        }
    }
    drop(lock);
    Ok(Some(pack_count(bare)))
}

fn run_git_bounded(cmd: &mut Command, timeout: Duration) -> io::Result<child::Bounded> {
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0");
    let got = child::capped(cmd, None, timeout, GIT_MAX_BYTES)?;
    if !got.finished() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, format!("git timed out after {}s", timeout.as_secs())));
    }
    Ok(got)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store at or under the pack bound is left alone (moved from fleetd-fab's source_compact_tests with the
    /// function it tested).
    #[test]
    fn a_store_at_or_under_the_pack_bound_is_left_alone() {
        let dir = std::env::temp_dir().join(format!("gitstore-compact-under-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("objects").join("pack")).unwrap();
        assert_eq!(compact_store(&dir, "git", 0, Duration::from_secs(5)).unwrap(), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
