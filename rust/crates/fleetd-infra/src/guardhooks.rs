//! Which repositories carry the native commit guard, and which release each one's hooks run.
//!
//! A guard hook names the programs of the release that wrote it (`<estate>/releases/<sha>/bin/fleetd`), so three readers
//! need one answer: the installer (fleetd-gates commitguard install.rs), which records a repository here before it writes a
//! hook into it; the release follower, which moves the hooks with a flip or a take-back; and the release gc, which keeps a
//! release that a hook still names.
//!
//! THE RECORD is `<estate>/guarded/<id>`, one link to each guarded repository's top. A registry project is not the whole of it:
//! `fab work clone` arms clones no registry names. A link is made whole or not at all, and two installers never share a file.
//!
//! WHAT IT WROTE is `<estate>/guarded-text/<id>`: the digest of each hook the installer left there. The digest a hook carries is a
//! sum of its own text, which whoever edits the hook can write anew; this one is not in the hook. A hook whose text it does not
//! name is put to the installer, which compares it with what its release writes and puts that back. So a look at an unchanged
//! repository costs a read, and never a render.

use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// The marker a leak-profile guard carries in its first eight lines.
pub const MARK: &str = "# native leak guard v2 (fleetd)";
/// The marker a rail-profile guard carries there.
pub const RAIL_MARK: &str = "# native rail guard v1 (fleetd)";
/// The record's folder in the estate.
pub const GUARDED: &str = "guarded";
/// The folder of what the installer wrote. Not in [`GUARDED`], where every reader takes each entry for a link.
const WRITTEN: &str = "guarded-text";
/// The ending of the copy the installer keeps of a hook that named its own release and was not its text.
pub const REPLACED: &str = "replaced";
/// The hooks a guard writes, in either profile.
pub const DOORS: [&str; 5] = ["pre-commit", "pre-merge-commit", "commit-msg", "pre-push", "post-commit"];
/// Where a guard can sit under a repository's common git directory: its own venue, and the one its tracked hooks chain.
pub const VENUES: [&str; 2] = ["hooks", "fab-hooks"];
pub const RAIL_NATIVE: [&str; 21] = [
    "trailer", "commit-message", "lane-discipline", "identity", "in-flight-gate", "retired-word", "extraction-carry",
    "conflict-marker", "private-name", "secret", "seam-declare", "runner-manifest", "change-note", "help-companion",
    "hardcode", "never-track", "shared-history", "push-land", "lease-fence", "push-tests", "hostpath",
];
/// Rungs that run the checks binary and no `fleetd commit-guard` rung, over a commit's or a push's files.
pub const CHECKS_RUNGS: [&str; 2] = ["edit-checks", "push-checks"];
/// Rungs that ride another native rail call (`lease-fence` and `shared-history`, recorded under their own name on refusal).
pub const RAIL_RIDERS: [&str; 3] = ["lane-base", "authorship", "public-trailers"];

/// Every native commit/merge/msg/push rail guard name (the 21 native commit-guard rungs, the 2 checks rungs, and the 3 riders).
pub fn native_rails() -> impl Iterator<Item = &'static str> {
    RAIL_NATIVE.into_iter().chain(CHECKS_RUNGS).chain(RAIL_RIDERS)
}

/// Record `repo` as guarded, before a hook that names a release is written into it.
pub fn record(estate: &Path, repo: &Path) -> io::Result<()> {
    let dir = estate.join(GUARDED);
    crate::fs::create_private_dirs(&dir)?;
    match std::os::unix::fs::symlink(repo, dir.join(id(repo))) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

/// Remove `repo`'s guard record (`<estate>/guarded/<id>` and `<estate>/guarded-text/<id>`), plus any
/// link in `<estate>/guarded` whose target resolves to `repo`. Missing records are a clean no-op.
pub fn unrecord(estate: &Path, repo: &Path) -> io::Result<bool> {
    let mut removed = false;
    let mut ids = std::collections::BTreeSet::new();
    ids.insert(id(repo));
    match std::fs::read_dir(estate.join(GUARDED)) {
        Ok(rows) => {
            for row in rows {
                let row = row?;
                let target = match std::fs::read_link(row.path()) {
                    Ok(t) => t,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                };
                if target == repo || std::fs::canonicalize(&target).ok().as_deref() == Some(repo) {
                    if let Some(name) = row.file_name().to_str() {
                        ids.insert(name.to_owned());
                    }
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    for key in ids {
        for sub in [GUARDED, WRITTEN] {
            match std::fs::remove_file(estate.join(sub).join(&key)) {
                Ok(()) => removed = true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(removed)
}

fn id(repo: &Path) -> String { crate::crypto::sha256_hex(repo.as_os_str().as_bytes())[..16].to_owned() }

/// Record the hooks just installed in `repo`, each by its door and its text.
/// No sync, one per repository and file and folder at every release flip: a record a power cut leaves short names no hook, and
/// the installer is asked again ([`as_written`]).
pub fn wrote(estate: &Path, repo: &Path, hooks: &[(&'static str, String)]) -> io::Result<()> {
    let dir = estate.join(WRITTEN);
    crate::fs::create_private_dirs(&dir)?;
    let lines: String = hooks.iter().map(|(door, text)| format!("{door} {}\n", crate::crypto::sha256_hex(text.as_bytes()))).collect();
    crate::fs::replace_unsynced(&dir.join(id(repo)), lines.as_bytes(), crate::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| io::Error::other(e.to_string()))
}

/// Whether each of `guards` is a hook the installer wrote in `repo`, unchanged. No record, or one that does not read, is no.
pub fn as_written(estate: &Path, repo: &Path, guards: &[Guard]) -> bool {
    let raw = crate::fs::read_regular(&estate.join(WRITTEN).join(id(repo))).unwrap_or_default();
    let lines = String::from_utf8_lossy(&raw);
    guards.iter().all(|g| lines.lines().any(|l| l.split_once(' ') == Some((g.door, g.digest.as_str()))))
}

/// Every recorded repository, sorted.
pub fn recorded(estate: &Path) -> io::Result<Vec<PathBuf>> {
    let rows = match std::fs::read_dir(estate.join(GUARDED)) {
        Ok(rows) => rows,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = rows.map(|row| std::fs::read_link(row?.path())).collect::<io::Result<Vec<_>>>()?;
    out.sort();
    Ok(out)
}

/// The registered checkouts: every non-retired project path in the fleet registry (`<global>/registry.json`) and fab's
/// authored registry (`<fab home>/_global/registry-authored.json`), sorted, each once.
pub fn registered(global: &Path, fab_home: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = std::collections::BTreeSet::new();
    for file in [global.join("registry.json"), fab_home.join("_global").join("registry-authored.json")] {
        let raw = match crate::fs::read_regular(&file) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("registry {} unreadable: {e}", file.display())),
        };
        let doc: serde_json::Value = serde_json::from_slice(&raw).map_err(|e| format!("registry {} invalid JSON: {e}", file.display()))?;
        for rec in doc.get("projects").and_then(serde_json::Value::as_object).into_iter().flat_map(|m| m.values()) {
            let retired = rec.get("retired").is_some_and(|r| !r.is_null() && r != &serde_json::Value::Bool(false));
            if let (Some(path), false) = (rec.get("path").and_then(serde_json::Value::as_str), retired) {
                out.insert(PathBuf::from(path));
            }
        }
    }
    Ok(out.into_iter().collect())
}

/// Whether `path` holds no repository: neither a HEAD nor an object store in its `.git` (or in itself, for a bare one).
/// The guard record keeps a link for every clone ever armed, scratch ones too, and nobody can commit or push in a folder
/// that is gone or whose `.git` was emptied, though its frozen hooks folder outlives an `rm`. A worktree's `.git` file is
/// another read error than "not found".
pub fn no_repository(path: &Path) -> bool {
    [".git/HEAD", ".git/objects", "HEAD"].iter()
        .all(|name| matches!(std::fs::metadata(path.join(name)), Err(e) if e.kind() == io::ErrorKind::NotFound))
}

/// The folders a guard of the checkout at `top` can sit in: under `<top>/.git`, or under the folder a `.git` file names. A
/// linked worktree's own git directory holds no hooks, so its answer is folders that are not there.
pub fn venues(top: &Path) -> io::Result<Vec<PathBuf>> {
    let dot = top.join(".git");
    let common = match std::fs::metadata(&dot) {
        Ok(m) if m.is_dir() => dot,
        Ok(_) => {
            let raw = crate::fs::read_regular(&dot)?;
            let Some(named) = raw.strip_prefix(b"gitdir: ") else { return Ok(Vec::new()) };
            top.join(OsStr::from_bytes(named.trim_ascii_end()))
        }
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(VENUES.iter().map(|v| common.join(v)).collect())
}

/// One guard hook: its door, its profile, the fleetd it runs and the digest of its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guard {
    pub door: &'static str,
    pub digest: String,
    pub rail: bool,
    pub fleetd: PathBuf,
}

/// Every guard hook the checkout at `top` carries, in each venue: one that names a release says nothing for the others. A hook
/// of another kind is no guard.
pub fn armed(top: &Path) -> io::Result<Vec<Guard>> {
    let mut out = Vec::new();
    for (door, path) in venues(top)?.iter().flat_map(|venue| DOORS.map(|door| (door, venue.join(door)))) {
        let raw = match crate::fs::read_regular(&path) {
            Ok(raw) => raw,
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => continue,
            Err(e) => return Err(e),
        };
        let text = String::from_utf8_lossy(&raw);
        let head: Vec<&str> = text.lines().take(8).collect();
        let rail = head.contains(&RAIL_MARK);
        if let (true, Some(named)) = (rail || head.contains(&MARK), head.iter().find_map(|l| l.strip_prefix("native_fleetd="))) {
            out.push(Guard { door, digest: crate::crypto::sha256_hex(&raw), rail, fleetd: PathBuf::from(named.trim_matches('\'')) });
        }
    }
    Ok(out)
}
