//! The release follower's own fetched build outputs: `<scratch>/.fab-artifacts/<job>`, one folder a build
//! (release_follower_build.rs fetches it, a stage copies from it once). After a tick settles, and still under its
//! follow.lock, the oldest go, at most `release.follow.drop_outputs_per_tick` a tick; the newest
//! `release.follow.keep_outputs` stay, and so do the jobs the follow state names. A job whose folder went is
//! fetched again when its build is replayed.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;

/// `release.follow.keep_outputs` and `release.follow.drop_outputs_per_tick`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputsSettings {
    /// The newest folders that stay whatever else holds.
    pub keep: usize,
    /// The most folders one tick removes; 0 removes none and reads none.
    pub per_tick: usize,
}

impl OutputsSettings {
    pub const DEFAULT_KEEP: u64 = 3;
    pub fn off() -> Self { Self { keep: Self::DEFAULT_KEEP as usize, per_tick: 0 } }
}

/// Is `name` a job's folder, as the fetch names it?
fn is_job(name: &str) -> bool {
    name.strip_prefix("job_").is_some_and(|h| !h.is_empty() && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// The bytes `dir` holds on disk, no link followed. An entry that does not read, or one on another filesystem, is an error.
fn tree_bytes(dir: &Path, dev: u64) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let (mut bytes, mut stack) = (0u64, vec![dir.to_path_buf()]);
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d)? {
            let path = entry?.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.dev() != dev { return Err(std::io::Error::other("another filesystem is mounted in it")); }
            bytes = bytes.saturating_add(meta.blocks().saturating_mul(512));
            if meta.is_dir() { stack.push(path); }
        }
    }
    Ok(bytes)
}

/// Removes the oldest folders past the newest `keep` and the `held` jobs, at most `per_tick` of them. Only a plain directory
/// under a job's name is ever judged, and one that does not read whole stays. The caller holds follow.lock.
/// -> the tick's words on it; empty when nothing went and nothing failed.
pub(crate) fn prune(s: &OutputsSettings, scratch: &Path, held: &BTreeSet<String>) -> String {
    use std::os::unix::fs::MetadataExt;
    if s.per_tick == 0 { return String::new(); }
    let base = scratch.join(crate::release_follower_build::ARTIFACT_BASE);
    let (base_dev, entries) = match (std::fs::symlink_metadata(&base), std::fs::read_dir(&base)) {
        (Ok(meta), Ok(entries)) if meta.is_dir() => (meta.dev(), entries),
        (Err(e), _) if e.kind() == std::io::ErrorKind::NotFound => return String::new(),
        _ => return format!("; build outputs: {} is not a directory that reads, nothing removed", base.display()),
    };
    let mut jobs = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { return format!("; build outputs: {} did not read whole, nothing removed", base.display()) };
        let Some(name) = entry.file_name().to_str().filter(|n| is_job(n)).map(str::to_owned) else { continue };
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
        if meta.is_dir() && meta.dev() == base_dev { jobs.push((meta.mtime(), meta.mtime_nsec(), name)); }
    }
    jobs.sort();
    jobs.truncate(jobs.len().saturating_sub(s.keep.max(1)));
    jobs.retain(|(.., name)| !held.contains(name));
    let old = jobs.len();
    let (mut gone, mut bytes, mut left) = (0usize, 0u64, Vec::new());
    for (.., name) in jobs {
        if gone == s.per_tick { break; }
        let dir = base.join(&name);
        match tree_bytes(&dir, base_dev).and_then(|b| std::fs::remove_dir_all(&dir).map(|()| b)) {
            Ok(b) => { gone += 1; bytes = bytes.saturating_add(b); }
            Err(e) => left.push(format!("{name}: {e}")),
        }
    }
    if gone == 0 && left.is_empty() { return String::new(); }
    let kept = left.first().map(|why| format!(", {} left as they did not read or go ({why})", left.len())).unwrap_or_default();
    format!("; build outputs: removed {gone} of {old} old ones, {bytes} bytes{kept}")
}
