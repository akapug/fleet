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
//! Only a roll-up takes `fabd-compact.lock`. The graph step alone also takes the source writer's ingest lock;
//! if an upload is writing, the graph waits for a later roll-up. Neither lock is waited on by the roll-up.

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

const PACK_REFS: &[&str] = &["pack-refs", "--all"];

/// A store can have few packs but thousands of loose tips from before the roll-up packed refs.
/// Nobody writes the old namespace now, so its first such pass is also its last. Bound the look
/// in the current namespace: a put of an already held commit can add a ref without adding a pack.
fn refs_due(bare: &Path, limit: usize) -> bool {
    fs::read_dir(bare.join("refs/fabd/tips")).is_ok_and(|mut entries| matches!(entries.next(), Some(Ok(_))))
        || fs::read_dir(bare.join("refs/fab-tips")).is_ok_and(|mut entries| matches!(entries.nth(limit), Some(Ok(_))))
}

pub fn compact_due(bare: &Path, max_packs: usize) -> bool {
    pack_count(bare) > max_packs || refs_due(bare, max_packs)
}

/// Recheck after the handoff: another upload may have rolled the store up already.
/// Below the pack bound skip the object repack, not the graph: choosing 32 tips still reads every commit date.
pub fn compact_store(bare: &Path, git_exe: &str, max_packs: usize, timeout: Duration, graph_timeout: Duration) -> io::Result<Option<usize>> {
    let packs = pack_count(bare) > max_packs;
    if !packs && !refs_due(bare, max_packs) { return Ok(None); }
    roll(bare, git_exe, timeout, packs, Some(graph_timeout))
}

/// For a land store whose own measure says a repack is owed. No source refs or ingest lock here.
pub fn roll_up(bare: &Path, git_exe: &str, timeout: Duration) -> io::Result<Option<usize>> {
    roll(bare, git_exe, timeout, true, None)
}

const REPACK: &[&str] = &["-c", "pack.threads=1", "repack", "-d", "-q", "-n", "--geometric=2"];
// Its own fsync, since a torn graph is a store whose every read fails.
const GRAPH: &[&str] = &["-c", "core.fsync=commit-graph", "commit-graph", "write", "--reachable", "--split", "--no-progress"];

fn roll(bare: &Path, git_exe: &str, timeout: Duration, packs: bool, source_graph: Option<Duration>) -> io::Result<Option<usize>> {
    let Ok(lock) = LockGuard::try_exclusive(&bare.join("fabd-compact.lock")) else {
        return Ok(None);
    };
    let run = |step: &[&str], bound| {
        let got = run_git_bounded(Command::new(git_exe).arg("--git-dir").arg(bare).args(step), bound)?;
        if !got.ok() {
            return Err(io::Error::other(format!("git {} failed: {}", step.join(" "), got.err_text().trim())));
        }
        Ok(())
    };
    if packs { run(REPACK, timeout)?; }
    if let Some(bound) = source_graph {
        run(PACK_REFS, timeout)?;
        // Only the short Git bound under the writer lock, never the longer object repack timeout.
        match LockGuard::try_exclusive(&bare.join("fabd-ingest.lock")) {
            Ok(_ingest) => run(GRAPH, bound)?,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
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
        assert_eq!(compact_store(&dir, "git", 0, Duration::from_secs(5), Duration::from_secs(5)).unwrap(), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_roll_up_writes_no_info_refs_nor_objects_info_packs() {
        let dir = std::env::temp_dir().join(format!("gitstore-no-server-info-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let git = |cwd: &Path, args: &[&str]| {
            let out = Command::new("git").current_dir(cwd).env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().expect("git runs");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        // A source repo, then one bundle per tip: unbundling each writes a pack of its own.
        let src = dir.join("src");
        fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-q", "-b", "main"]);
        let mut bundles = Vec::new();
        for i in 1..=3 {
            fs::write(src.join(format!("f{i}.txt")), format!("c{i}\n")).unwrap();
            git(&src, &["add", "."]);
            git(&src, &["commit", "-q", "-m", &format!("c{i}")]);
            let bundle = dir.join(format!("b{i}.bundle"));
            git(&src, &["bundle", "create", &bundle.to_string_lossy(), "main"]);
            bundles.push(bundle);
        }
        let bare = dir.join("bare.git");
        git(&dir, &["init", "-q", "--bare", bare.to_string_lossy().as_ref()]);
        let bare_arg = bare.to_string_lossy().to_string();
        for bundle in &bundles {
            git(&dir, &["--git-dir", &bare_arg, "bundle", "unbundle", &bundle.to_string_lossy()]);
        }
        // A ref, so update-server-info has every ref to list.
        let tip = git(&src, &["rev-parse", "main"]);
        git(&dir, &["--git-dir", &bare_arg, "update-ref", "refs/heads/main", &tip]);
        assert!(pack_count(&bare) > 0, "the toy store holds no pack, so the roll-up would not repack");
        assert!(!bare.join("info/refs").exists(), "info/refs stands before the roll-up");
        // The roll-up: more packs than the bound (0), so the object repack runs.
        let packs = compact_store(&bare, "git", 0, Duration::from_secs(30), Duration::from_secs(30)).unwrap();
        assert!(packs.is_some(), "the roll-up did not run");
        assert!(!bare.join("info/refs").exists(), "the roll-up wrote info/refs");
        assert!(!bare.join("objects/info/packs").exists(), "the roll-up wrote objects/info/packs");
        // Nothing dropped: the ref and its commit survive the roll-up.
        git(&dir, &["--git-dir", &bare_arg, "cat-file", "-e", &format!("{tip}^{{commit}}")]);
        let _ = fs::remove_dir_all(&dir);
    }
}
