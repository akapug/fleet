//! A landed room idle past 3 days (`DIRTY_RESCUE_IDLE_S`), with no occupant, lease, lock, seat home,
//! pane, or systemd unit hold, previously stayed on disk forever because it held uncommitted work.
//! Under `work.gc_rescue_dirty`:
//! - `"off"`: disabled.
//! - `"report"` (default): runs [`inspect`] only and reports each candidate as `eligible` or `keep`
//!   without writing any commit, pin, or moving any room.
//! - `"on"`: saves uncommitted edits via a throwaway index into a local commit pinned under
//!   `refs/rescue/dirty/<safe_room>/<oid>` using [`crate::retire::rescue_pin`], verifies byte-for-byte
//!   read-back against both the git tree and the live working tree (catching mid-save modifications),
//!   and only then lets `workgc_step` move the room into the 48h trash. Never pushes.

use crate::gitread::oid;
use crate::settings::Settings;
use crate::workgc::GcGit;
use fleetd_infra::regex::{secret_patterns_default, Regex};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// Minimum idle time (3 days = 259,200 s) before a landed dirty room is eligible for dirty rescue.
pub(crate) const DIRTY_RESCUE_IDLE_S: i64 = 3 * 86_400;

/// Ref namespace prefix for dirty-rescued commits (below `refs/rescue/`).
pub(crate) const RESCUE_DIRTY_PREFIX: &str = "refs/rescue/dirty";

const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_DIRTY_FILES: usize = 2000;
const BINARY_SNIFF_BYTES: usize = 8192;
const MAX_IGNORED_NAMES_IN_MSG: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Regular { exec: bool },
    Symlink,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreEntry {
    pub(crate) kind: EntryKind,
    pub(crate) bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreFlight {
    pub(crate) head_oid: String,
    pub(crate) entries: BTreeMap<String, PreEntry>,
    pub(crate) deleted: BTreeSet<String>,
    pub(crate) ignored: Vec<String>,
}

#[derive(Clone, Debug)]
pub(crate) enum Inspect {
    Eligible(PreFlight),
    Keep(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rescued {
    pub(crate) commit: String,
    pub(crate) pin: String,
    pub(crate) restore: String,
}

fn secret_patterns() -> &'static [(String, Regex)] {
    static PATTERNS: OnceLock<Vec<(String, Regex)>> = OnceLock::new();
    PATTERNS.get_or_init(secret_patterns_default)
}

/// Case-insensitive check for secret-looking filenames or path components.
pub(crate) fn is_secret_looking_path(rel: &str) -> bool {
    let path = Path::new(rel);
    let mut basename_lower = String::new();
    for comp in path.components() {
        let Component::Normal(os) = comp else { continue };
        let lower = os.to_string_lossy().to_ascii_lowercase();
        if matches!(lower.as_str(), ".env" | ".netrc" | ".npmrc" | ".pypirc" | ".local") {
            return true;
        }
        if lower.contains("secret") || lower.contains("credential") {
            return true;
        }
        basename_lower = lower;
    }
    if basename_lower.is_empty() {
        return false;
    }
    if basename_lower.starts_with(".env.")
        || basename_lower.starts_with("id_rsa")
        || basename_lower.starts_with("id_ed25519")
    {
        return true;
    }
    [".pem", ".key", ".p12", ".pfx", ".jks", ".kdbx"]
        .iter()
        .any(|ext| basename_lower.ends_with(ext))
}

fn has_dot_git_component(rel: &str) -> bool {
    Path::new(rel)
        .components()
        .any(|c| matches!(c, Component::Normal(os) if os == ".git"))
}

fn resolve_git_path(room: &Path, gc: &GcGit, name: &str) -> Result<PathBuf, String> {
    let ran = gc.call(room, &["rev-parse", "--git-path", name], None);
    let raw = ran.out.trim();
    if !ran.ok() || !ran.err.is_empty() || raw.is_empty() {
        return Err(format!("git --git-path {name} did not read"));
    }
    let p = PathBuf::from(raw);
    Ok(if p.is_absolute() { p } else { room.join(p) })
}

fn read_regular_no_follow(path: &Path, max_bytes: u64) -> Result<(bool, Vec<u8>), String> {
    let mut file = fleetd_infra::fs::open_no_follow(path, OpenOptions::new().read(true), true)
        .map_err(|e| format!("{e}"))?;
    let meta = file.metadata().map_err(|e| format!("{e}"))?;
    if !meta.is_file() {
        return Err("not a regular file".to_owned());
    }
    if meta.len() > max_bytes {
        return Err("dirty payload too large".to_owned());
    }
    let mut buf = Vec::with_capacity(meta.len().min(max_bytes) as usize);
    file.by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("{e}"))?;
    if buf.len() as u64 > max_bytes {
        return Err("dirty payload too large".to_owned());
    }
    let exec = (meta.permissions().mode() & 0o100) != 0;
    Ok((exec, buf))
}

/// Pre-flight fail-closed inspection of a landed dirty room. Never writes to the room or store.
pub(crate) fn inspect(room: &Path, gc: &GcGit) -> Inspect {
    // 1. Refuse if .git/index.lock exists or cannot be checked.
    let lock_path = match resolve_git_path(room, gc, "index.lock") {
        Ok(p) => p,
        Err(e) => return Inspect::Keep(e),
    };
    match fs::symlink_metadata(&lock_path) {
        Ok(_) => return Inspect::Keep("git index.lock present".to_owned()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Inspect::Keep(format!("git index.lock unreadable: {e}")),
    }

    // 2. Resolve HEAD commit OID.
    let head = gc.call(room, &["rev-parse", "--verify", "HEAD"], None);
    let head_oid = head.out.trim().to_owned();
    if !head.ok() || !head.err.is_empty() || !oid(&head_oid) {
        return Inspect::Keep("HEAD commit unreadable".to_owned());
    }

    // 3. Parse `git status --porcelain=v1 -z -uall`.
    let (code, status_bytes, err) = gc.call_bytes(room, &["status", "--porcelain=v1", "-z", "-uall"], None);
    if code != 0 || !err.is_empty() {
        return Inspect::Keep("git status did not read".to_owned());
    }

    let mut entries: BTreeMap<String, PreEntry> = BTreeMap::new();
    let mut deleted: BTreeSet<String> = BTreeSet::new();
    let mut total_bytes: u64 = 0;

    let mut iter = status_bytes.split(|&b| b == 0);
    while let Some(rec) = iter.next() {
        if rec.is_empty() {
            continue;
        }
        if rec.len() < 4 || rec[2] != b' ' {
            return Inspect::Keep("malformed git status record".to_owned());
        }
        let (x, y) = (rec[0], rec[1]);
        let path_str = match std::str::from_utf8(&rec[3..]) {
            Ok(s) if !s.is_empty() => s,
            _ => return Inspect::Keep("non-utf8 path in git status".to_owned()),
        };
        let orig_path = if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            match iter.next() {
                Some(orig) if !orig.is_empty() => match std::str::from_utf8(orig) {
                    Ok(s) => Some(s),
                    Err(_) => return Inspect::Keep("non-utf8 path in git status".to_owned()),
                },
                _ => return Inspect::Keep("truncated rename record in git status".to_owned()),
            }
        } else {
            None
        };

        // Unmerged index entries: U*, *U, AA, DD.
        if x == b'U' || y == b'U' || (x == b'A' && y == b'A') || (x == b'D' && y == b'D') {
            return Inspect::Keep("unmerged index".to_owned());
        }

        // Mixed staged + unstaged changes (MM, MD, AM, AD, RM, RD, CM, CD, TM, TD):
        // the staged version differs from both HEAD and the worktree, so `git add -A` would drop it.
        if x != b' ' && x != b'?' && y != b' ' && y != b'?' {
            return Inspect::Keep(format!("mixed staged and unstaged changes on {path_str}"));
        }

        // Nested git repo / submodule path indicators.
        if path_str.ends_with('/')
            || has_dot_git_component(path_str)
            || orig_path.is_some_and(|o| o.ends_with('/') || has_dot_git_component(o))
        {
            return Inspect::Keep("nested git repository".to_owned());
        }

        // Secret-looking filenames/paths.
        if is_secret_looking_path(path_str) {
            return Inspect::Keep(format!("secret-looking file: {path_str}"));
        }
        if let Some(orig) = orig_path {
            if is_secret_looking_path(orig) {
                return Inspect::Keep(format!("secret-looking file: {orig}"));
            }
        }

        let full = room.join(path_str);
        match fs::symlink_metadata(&full) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if x == b'D' || y == b'D' {
                    deleted.insert(path_str.to_owned());
                } else {
                    return Inspect::Keep(format!("failed read: {path_str}"));
                }
            }
            Err(_) => return Inspect::Keep(format!("failed read: {path_str}")),
            Ok(md) => {
                let ft = md.file_type();
                if ft.is_dir() {
                    return Inspect::Keep("nested git repository".to_owned());
                }
                if entries.len() >= MAX_DIRTY_FILES {
                    return Inspect::Keep("dirty payload too large".to_owned());
                }
                if ft.is_symlink() {
                    let target = match fs::read_link(&full) {
                        Ok(t) => t,
                        Err(_) => return Inspect::Keep(format!("failed read: {path_str}")),
                    };
                    let bytes = target.as_os_str().as_bytes().to_vec();
                    total_bytes = total_bytes.saturating_add(bytes.len() as u64);
                    if total_bytes > MAX_TOTAL_BYTES {
                        return Inspect::Keep("dirty payload too large".to_owned());
                    }
                    deleted.remove(path_str);
                    entries.insert(path_str.to_owned(), PreEntry { kind: EntryKind::Symlink, bytes });
                } else if ft.is_file() {
                    let (exec, bytes) = match read_regular_no_follow(&full, MAX_FILE_BYTES) {
                        Ok(pair) => pair,
                        Err(e) if e == "dirty payload too large" => {
                            return Inspect::Keep("dirty payload too large".to_owned());
                        }
                        Err(_) => return Inspect::Keep(format!("failed read: {path_str}")),
                    };
                    total_bytes = total_bytes.saturating_add(bytes.len() as u64);
                    if total_bytes > MAX_TOTAL_BYTES {
                        return Inspect::Keep("dirty payload too large".to_owned());
                    }
                    let is_binary = bytes[..bytes.len().min(BINARY_SNIFF_BYTES)].contains(&0);
                    if !is_binary {
                        let text = String::from_utf8_lossy(&bytes);
                        if secret_patterns().iter().any(|(_, re)| re.is_match(&text)) {
                            return Inspect::Keep(format!("secret-looking content: {path_str}"));
                        }
                    }
                    deleted.remove(path_str);
                    entries.insert(path_str.to_owned(), PreEntry { kind: EntryKind::Regular { exec }, bytes });
                } else {
                    return Inspect::Keep(format!("unsupported special file: {path_str}"));
                }
            }
        }

        if let Some(orig) = orig_path {
            if x == b'R' && matches!(fs::symlink_metadata(room.join(orig)), Err(e) if e.kind() == io::ErrorKind::NotFound) {
                deleted.insert(orig.to_owned());
            }
        }
    }

    if entries.is_empty() && deleted.is_empty() {
        return Inspect::Keep("working tree is clean".to_owned());
    }

    // 4. Collect ignored filenames for commit message documentation only (never staged).
    let (ig_code, ig_bytes, ig_err) =
        gc.call_bytes(room, &["ls-files", "--others", "--ignored", "--exclude-standard", "-z"], None);
    let mut ignored = Vec::new();
    if ig_code == 0 && ig_err.is_empty() {
        for rec in ig_bytes.split(|&b| b == 0) {
            if !rec.is_empty() {
                ignored.push(String::from_utf8_lossy(rec).into_owned());
            }
        }
    }

    Inspect::Eligible(PreFlight { head_oid, entries, deleted, ignored })
}

struct TempIndexGuard(PathBuf);

impl Drop for TempIndexGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        let lock = PathBuf::from(format!("{}.lock", self.0.display()));
        let _ = fs::remove_file(lock);
    }
}

fn sanitize_room_name(room: &Path) -> String {
    let raw = room
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "room".to_owned());
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    while out.contains("..") {
        out = out.replace("..", "_");
    }
    let trimmed = out.trim_matches('.');
    if trimmed.is_empty() || trimmed.ends_with(".lock") {
        "room".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn parse_ls_tree_z(raw: &[u8]) -> Result<BTreeMap<String, (String, String)>, String> {
    let mut map = BTreeMap::new();
    for rec in raw.split(|&b| b == 0) {
        if rec.is_empty() {
            continue;
        }
        let Some(tab) = rec.iter().position(|&b| b == b'\t') else {
            return Err("malformed ls-tree record (no tab)".to_owned());
        };
        let meta = std::str::from_utf8(&rec[..tab]).map_err(|_| "non-utf8 ls-tree metadata".to_owned())?;
        let path = std::str::from_utf8(&rec[tab + 1..]).map_err(|_| "non-utf8 ls-tree path".to_owned())?;
        let mut parts = meta.split(' ');
        let (Some(mode), Some(_kind), Some(blob_oid), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("malformed ls-tree header".to_owned());
        };
        map.insert(path.to_owned(), (mode.to_owned(), blob_oid.to_owned()));
    }
    Ok(map)
}

/// The exact path set the rescued tree must hold: HEAD's paths minus `pre.deleted`, union the
/// inspected dirty paths. `pre.entries` keys are the post-change names, so a rename's origin already
/// sits in `pre.deleted`; anything else in the written tree is an unverified extra.
fn expected_tree_paths(head: &BTreeMap<String, (String, String)>, pre: &PreFlight) -> BTreeSet<String> {
    let mut paths: BTreeSet<String> = head.keys().cloned().collect();
    for del in &pre.deleted {
        paths.remove(del);
    }
    paths.extend(pre.entries.keys().cloned());
    paths
}

fn expected_git_mode(kind: &EntryKind) -> &'static str {
    match kind {
        EntryKind::Regular { exec: true } => "100755",
        EntryKind::Regular { exec: false } => "100644",
        EntryKind::Symlink => "120000",
    }
}

fn build_commit_message(branch: &str, room: &Path, now_s: i64, ignored: &[String]) -> String {
    let stamp = crate::clock::iso(now_s as f64);
    let mut msg = format!(
        "fleet work-gc dirty rescue: {branch}\n\nlane: {branch}\nroom: {}\nsaved_at: {stamp}\n",
        room.display()
    );
    if !ignored.is_empty() {
        msg.push_str("\nignored files (not committed):\n");
        for name in ignored.iter().take(MAX_IGNORED_NAMES_IN_MSG) {
            msg.push_str("  - ");
            msg.push_str(name);
            msg.push('\n');
        }
        if ignored.len() > MAX_IGNORED_NAMES_IN_MSG {
            msg.push_str(&format!("  ... and {} more\n", ignored.len() - MAX_IGNORED_NAMES_IN_MSG));
        }
    }
    msg
}

/// Save uncommitted edits in `room` via a throwaway index, verify every dirty/deleted path
/// byte-for-byte against both the written tree and the live working tree, commit on top of
/// `pre.head_oid`, and pin via [`crate::retire::rescue_pin`] under `refs/rescue/dirty/<room>/<oid>`.
/// Never pushes and never modifies the live index or working tree.
#[allow(clippy::too_many_arguments)]
pub(crate) fn save_and_pin(
    room: &Path,
    repo: &Path,
    common: &Path,
    branch: &str,
    now_s: i64,
    pre: &PreFlight,
    gc: &GcGit,
    settings: &Settings,
    before_verify: Option<&dyn Fn()>,
) -> Result<Rescued, String> {
    // 1. Allocate throwaway temp index and copy the room's live index into it.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_idx = std::env::temp_dir().join(format!(
        "fleet-gc-rescue-idx-{}-{nanos}.tmp",
        std::process::id()
    ));
    let _guard = TempIndexGuard(tmp_idx.clone());

    let live_idx = resolve_git_path(room, gc, "index")?;
    match fs::symlink_metadata(&live_idx) {
        Ok(md) if md.is_file() => {
            fs::copy(&live_idx, &tmp_idx).map_err(|e| format!("failed to copy live index: {e}"))?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => return Err("live git index is not a regular file".to_owned()),
        Err(e) => return Err(format!("live git index unreadable: {e}")),
    }

    // 2. Stage all working-tree changes into the throwaway index and write the tree object.
    let added = gc.call_with_index(room, &tmp_idx, &["add", "-A"], None);
    if !added.ok() {
        return Err(format!("git add -A failed: {}", added.err.trim()));
    }
    let tree = gc.call_with_index(room, &tmp_idx, &["write-tree"], None);
    let tree_oid = tree.out.trim().to_owned();
    if !tree.ok() || !oid(&tree_oid) {
        return Err(format!("git write-tree failed: {}", tree.err.trim()));
    }

    // Optional test seam to simulate a concurrent edit mid-save.
    if let Some(hook) = before_verify {
        hook();
    }

    // Re-run full pre-flight inspection to catch any new file, new lock, new secret, changed HEAD,
    // or changed bytes/mode that arrived after the initial inspect.
    match inspect(room, gc) {
        Inspect::Eligible(post) if post == *pre => {}
        Inspect::Eligible(_) => {
            return Err("working tree or HEAD changed during rescue save".to_owned());
        }
        Inspect::Keep(why) => {
            return Err(format!("working tree failed pre-flight during rescue save: {why}"));
        }
    }

    // 3. Byte-for-byte read-back & concurrent-edit verification.
    let (ls_code, ls_bytes, ls_err) = gc.call_bytes(room, &["ls-tree", "-r", "-z", &tree_oid], None);
    if ls_code != 0 || !ls_err.is_empty() {
        return Err(format!("git ls-tree failed: {ls_err}"));
    }
    let tree_map = parse_ls_tree_z(&ls_bytes)?;

    let (head_code, head_bytes, head_err) =
        gc.call_bytes(room, &["ls-tree", "-r", "-z", &pre.head_oid], None);
    if head_code != 0 || !head_err.is_empty() {
        return Err(format!("git ls-tree of the pre-flight HEAD failed: {head_err}"));
    }
    let head_map = parse_ls_tree_z(&head_bytes)?;
    let expected = expected_tree_paths(&head_map, pre);
    let stray = tree_map
        .keys()
        .find(|p| !expected.contains(*p))
        .or_else(|| expected.iter().find(|p| !tree_map.contains_key(*p)));
    if let Some(path) = stray {
        return Err(format!("rescued tree path set differs from the inspected set at {path}"));
    }

    for del in &pre.deleted {
        if tree_map.contains_key(del) {
            return Err(format!("deleted path still present in rescued tree: {del}"));
        }
        match fs::symlink_metadata(room.join(del)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(format!("deleted path reappeared during rescue save: {del}")),
        }
    }

    for (rel, want) in &pre.entries {
        let full = room.join(rel);
        // Re-read from disk right now to catch any edit that raced with `git add -A`.
        match &want.kind {
            EntryKind::Regular { exec } => {
                let (now_exec, now_bytes) = read_regular_no_follow(&full, MAX_FILE_BYTES)
                    .map_err(|e| format!("working tree changed during rescue save ({rel}): {e}"))?;
                if now_exec != *exec || now_bytes != want.bytes {
                    return Err(format!("working tree changed during rescue save: {rel}"));
                }
            }
            EntryKind::Symlink => {
                let md = fs::symlink_metadata(&full)
                    .map_err(|e| format!("working tree changed during rescue save ({rel}): {e}"))?;
                if !md.file_type().is_symlink() {
                    return Err(format!("working tree changed during rescue save: {rel}"));
                }
                let target = fs::read_link(&full)
                    .map_err(|e| format!("working tree changed during rescue save ({rel}): {e}"))?;
                if target.as_os_str().as_bytes() != want.bytes.as_slice() {
                    return Err(format!("working tree changed during rescue save: {rel}"));
                }
            }
        }

        // Verify the saved git tree entry mode and blob bytes match `want` byte-for-byte.
        let Some((git_mode, blob_oid)) = tree_map.get(rel) else {
            return Err(format!("path missing from rescued tree: {rel}"));
        };
        let want_mode = expected_git_mode(&want.kind);
        if git_mode != want_mode {
            return Err(format!(
                "git mode mismatch for {rel}: expected {want_mode}, got {git_mode}"
            ));
        }
        let (cat_code, blob_bytes, cat_err) = gc.call_bytes(room, &["cat-file", "blob", blob_oid], None);
        if cat_code != 0 || !cat_err.is_empty() {
            return Err(format!("git cat-file blob failed for {rel}: {cat_err}"));
        }
        if blob_bytes != want.bytes {
            return Err(format!("byte-for-byte verification failed for {rel}"));
        }
    }

    // 4. Create the local rescue commit on top of HEAD.
    let msg = build_commit_message(branch, room, now_s, &pre.ignored);
    let committed = gc.call_with_index(
        room,
        &tmp_idx,
        &["commit-tree", &tree_oid, "-p", &pre.head_oid],
        Some(msg.as_bytes()),
    );
    let commit_oid = committed.out.trim().to_owned();
    if !committed.ok() || !oid(&commit_oid) {
        return Err(format!("git commit-tree failed: {}", committed.err.trim()));
    }

    // 5. Pin locally via `retire::rescue_pin` under `refs/rescue/dirty/<safe_room>/<commit_oid>`.
    let safe_room = sanitize_room_name(room);
    let prefix = format!("{RESCUE_DIRTY_PREFIX}/{safe_room}/");
    let refname = format!("{prefix}{commit_oid}");
    let look = crate::retire::Look {
        git: gc.git,
        common,
        dir: repo,
        env: &[],
        bound: Some(settings.retire.output_bytes as usize),
    };
    crate::retire::rescue_pin(&look, &prefix, &[(refname.clone(), commit_oid.clone())])
        .map_err(|k| format!("rescue_pin failed: {}", k.why()))?;

    // 6. Verify the pin resolves to `commit_oid`.
    let verified = gc.call(repo, &["rev-parse", "--verify", &refname], None);
    if !verified.ok() || verified.out.trim() != commit_oid {
        return Err(format!("rescue pin did not verify: {refname}"));
    }

    let short = &commit_oid[..commit_oid.len().min(8)];
    let restore = format!(
        "git -C {} show {} (or: git -C {} checkout -b rescue-{} {})",
        repo.display(),
        refname,
        repo.display(),
        short,
        refname
    );
    Ok(Rescued { commit: commit_oid, pin: refname, restore })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Git;
    use crate::workgc::pass_at;
    use std::fs::{File, FileTimes};
    use std::process::Command;
    use std::time::{Duration, UNIX_EPOCH};

    const NOW_S: i64 = 1_800_000_000;
    const OLD_S: i64 = NOW_S - DIRTY_RESCUE_IDLE_S - 600;

    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git").args(args).current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn git_bytes(cwd: &Path, args: &[&str]) -> Vec<u8> {
        let out = Command::new("git").args(args).current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1")
            .output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    }

    fn age_room(room: &Path, at: i64) {
        let gp = |n: &str| {
            let p = PathBuf::from(git(room, &["rev-parse", "--git-path", n]));
            if p.is_absolute() { p } else { room.join(p) }
        };
        let log = gp("logs/HEAD");
        if let Ok(bytes) = fs::read(&log) {
            let out: String = String::from_utf8_lossy(&bytes).lines().map(|line| {
                let (h, m) = line.split_once('\t').map_or((line, ""), |(h, m)| (h, m));
                let p: Vec<&str> = h.rsplitn(3, ' ').collect();
                let nh = if p.len() == 3 { format!("{} {} {}", p[2], at, p[0]) } else { h.to_owned() };
                if m.is_empty() { format!("{nh}\n") } else { format!("{nh}\t{m}\n") }
            }).collect();
            let _ = fs::write(&log, out);
        }
        let times = FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(at as u64));
        let _ = File::open(room).and_then(|f| f.set_times(times));
        for n in ["HEAD", "ORIG_HEAD", "FETCH_HEAD", "COMMIT_EDITMSG", "locked", "index", "logs/HEAD"] {
            let path = gp(n);
            if path.exists() { let _ = File::open(&path).and_then(|f| f.set_times(times)); }
        }
    }

    struct Fixture { base: PathBuf, remote: PathBuf, repo: PathBuf, room: PathBuf, state: PathBuf, trash: PathBuf }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            let base = std::env::temp_dir().join(format!("g5-workgc-rescue-{tag}-{}-{nanos}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            let (remote, repo, wt_root, state, trash) = (
                base.join("origin.git"), base.join("repo"), base.join("repo-wt"), base.join("state"), base.join("trash"),
            );
            let room = wt_root.join("dirty-lane");
            for d in [&remote, &repo, &wt_root, &state, &trash] { fs::create_dir_all(d).unwrap(); }
            git(&remote, &["init", "--bare", "-b", "main"]);
            git(&repo, &["init", "-b", "main"]);
            git(&repo, &["remote", "add", "origin", &remote.to_string_lossy()]);
            fs::write(repo.join(".gitignore"), "*.ignored\n").unwrap();
            fs::write(repo.join("unstaged.txt"), "orig unstaged\n").unwrap();
            fs::write(repo.join("deleted.txt"), "to be deleted\n").unwrap();
            fs::write(repo.join("script.sh"), "#!/bin/sh\necho hi\n").unwrap();
            git(&repo, &["add", "."]);
            git(&repo, &["commit", "-m", "init"]);
            git(&repo, &["push", "-u", "origin", "main"]);
            git(&repo, &["worktree", "add", "-b", "lane/dirty-lane", &room.to_string_lossy(), "main"]);
            Self { base, remote, repo, room, state, trash }
        }

        fn settings(&self, mode: &str) -> Settings {
            let mut s = Settings::from_values(&serde_json::Map::new()).unwrap();
            s.gc_trash_dir = self.trash.to_string_lossy().into_owned();
            s.gc_land_record = String::new();
            s.gc_rescue_dirty = mode.to_owned();
            s.gc_landed_idle_s = 3600;
            s.gc_idle_s = DIRTY_RESCUE_IDLE_S;
            s
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.base); }
    }

    /// danger: lost-data: without this test, dirty rescue drops the staged version when a file has both staged and unstaged edits.
    #[test]
    fn mixed_stage_must_keep_both_versions_or_keep_room() {
        let fx = Fixture::new("mixed-stage");
        let path = fx.room.join("unstaged.txt");
        fs::write(&path, "only staged version\n").unwrap();
        git(&fx.room, &["add", "unstaged.txt"]);
        fs::write(&path, "different working version\n").unwrap();
        age_room(&fx.room, OLD_S);
        let got = pass_at(&fx.state, &fx.repo, &fx.settings("on"), true, NOW_S).unwrap();
        if !fx.room.join(".git").exists() {
            let pin = got["dirty_rescue"]["rescued"][0]["pin"].as_str().unwrap();
            let log = git(&fx.repo, &["log", "-p", pin, "--", "unstaged.txt"]);
            assert!(log.contains("different working version"));
            assert!(log.contains("only staged version"), "room removed; staged version absent from pin history");
        }
    }

    /// danger: lost-data: without this test, a new file arriving during save would be trashed without being in the verified pin.
    #[test]
    fn new_file_while_saving_must_keep_room() {
        let fx = Fixture::new("new-file");
        fs::write(fx.room.join("before.txt"), "one").unwrap();
        let git_runner = Git { timeout: Duration::from_secs(30) };
        let gc = GcGit::new(&git_runner);
        let Inspect::Eligible(pre) = inspect(&fx.room, &gc) else { panic!("expected Eligible") };
        let hook = || fs::write(fx.room.join("after.txt"), "two").unwrap();
        let res = save_and_pin(&fx.room, &fx.repo, &fx.repo.join(".git"), "lane/dirty-lane", NOW_S, &pre, &gc, &fx.settings("on"), Some(&hook));
        assert!(res.is_err(), "a new file arrived outside the saved set, yet the pin passed");
    }

    /// danger: lost-data: without this test, staged-then-deleted (AD/MD) or mid-save HEAD/lock changes would lose edits.
    #[test]
    fn rescue_refuses_staged_then_deleted_and_head_or_lock_change_during_save() {
        let git_runner = Git { timeout: Duration::from_secs(30) };
        let gc = GcGit::new(&git_runner);
        // AD: staged new file then deleted from worktree; MD: staged edit then deleted from worktree.
        for (tag, file, is_new) in [("staged-del-ad", "added.txt", true), ("staged-del-md", "unstaged.txt", false)] {
            let fx = Fixture::new(tag);
            fs::write(fx.room.join(file), if is_new { "staged new\n" } else { "staged edit\n" }).unwrap();
            git(&fx.room, &["add", file]);
            fs::remove_file(fx.room.join(file)).unwrap();
            age_room(&fx.room, OLD_S);
            let got = pass_at(&fx.state, &fx.repo, &fx.settings("on"), true, NOW_S).unwrap();
            assert!(got["dirty_rescue"]["rescued"].as_array().unwrap().is_empty());
            assert!(got["dirty_rescue"]["candidates"][0]["reason"].as_str().unwrap().contains("mixed staged and unstaged"));
            assert!(fx.room.join(".git").exists());
        }
        // HEAD changed during save_and_pin (new commit created while saving) -> refuses, no pin.
        {
            let fx = Fixture::new("head-changed");
            fs::write(fx.room.join("before.txt"), "one\n").unwrap();
            let Inspect::Eligible(pre) = inspect(&fx.room, &gc) else { panic!("expected Eligible") };
            let room_c = fx.room.clone();
            let hook = move || { git(&room_c, &["commit", "--allow-empty", "-m", "concurrent commit"]); };
            let res = save_and_pin(&fx.room, &fx.repo, &fx.repo.join(".git"), "lane/dirty-lane", NOW_S, &pre, &gc, &fx.settings("on"), Some(&hook));
            assert!(res.is_err(), "HEAD change during save must refuse");
            assert!(git(&fx.repo, &["for-each-ref", "refs/rescue/dirty"]).is_empty());
        }
        // index.lock arriving during save_and_pin -> refuses, no pin.
        {
            let fx = Fixture::new("lock-during-save");
            fs::write(fx.room.join("before.txt"), "one\n").unwrap();
            let Inspect::Eligible(pre) = inspect(&fx.room, &gc) else { panic!("expected Eligible") };
            let lock_p = PathBuf::from(git(&fx.room, &["rev-parse", "--git-path", "index.lock"]));
            let lock_path = if lock_p.is_absolute() { lock_p } else { fx.room.join(lock_p) };
            let hook = move || { fs::write(&lock_path, "locked").unwrap(); };
            let res = save_and_pin(&fx.room, &fx.repo, &fx.repo.join(".git"), "lane/dirty-lane", NOW_S, &pre, &gc, &fx.settings("on"), Some(&hook));
            assert!(res.is_err(), "index.lock during save must refuse");
            assert!(git(&fx.repo, &["for-each-ref", "refs/rescue/dirty"]).is_empty());
        }
    }

    /// danger: lost-data: without this test, dirty rescue can drop staged/unstaged/untracked/deleted/chmod+x edits, commit ignored files, or push rescue pins.
    #[test]
    fn rescue_on_saves_all_five_dirty_kinds_byte_for_byte_moves_to_trash_and_never_pushes() {
        let fx = Fixture::new("all-kinds");
        let staged_bytes = b"staged content\nwith\x00binary\xffbytes\n".to_vec();
        fs::write(fx.room.join("staged.bin"), &staged_bytes).unwrap();
        git(&fx.room, &["add", "staged.bin"]);
        let unstaged_bytes = b"modified unstaged content\n".to_vec();
        fs::write(fx.room.join("unstaged.txt"), &unstaged_bytes).unwrap();
        let untracked_bytes = b"brand new untracked file\n".to_vec();
        fs::write(fx.room.join("sub_untracked.txt"), &untracked_bytes).unwrap();
        fs::remove_file(fx.room.join("deleted.txt")).unwrap();
        let script_path = fx.room.join("script.sh");
        let script_bytes = fs::read(&script_path).unwrap();
        let mut perms = fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).unwrap();
        fs::write(fx.room.join("scratch.ignored"), "do not commit me\n").unwrap();
        age_room(&fx.room, OLD_S);

        let got = pass_at(&fx.state, &fx.repo, &fx.settings("on"), true, NOW_S).unwrap();
        let rescued = got["dirty_rescue"]["rescued"].as_array().unwrap();
        assert_eq!(rescued.len(), 1, "expected 1 rescued room, got: {got}");
        let pin = rescued[0]["pin"].as_str().unwrap();
        assert!(pin.starts_with("refs/rescue/dirty/dirty-lane/"));

        let tree = parse_ls_tree_z(&git_bytes(&fx.repo, &["ls-tree", "-r", "-z", pin])).unwrap();
        for (name, want_mode, want_bytes) in [
            ("staged.bin", "100644", &staged_bytes),
            ("unstaged.txt", "100644", &unstaged_bytes),
            ("sub_untracked.txt", "100644", &untracked_bytes),
            ("script.sh", "100755", &script_bytes),
        ] {
            let (mode, oid) = tree.get(name).unwrap_or_else(|| panic!("{name} missing from rescued tree"));
            assert_eq!(mode, want_mode, "mode mismatch for {name}");
            assert_eq!(&git_bytes(&fx.repo, &["cat-file", "blob", oid]), want_bytes, "bytes mismatch for {name}");
        }
        assert!(!tree.contains_key("deleted.txt"));
        assert!(!tree.contains_key("scratch.ignored"));
        assert!(git(&fx.repo, &["log", "-1", "--format=%B", pin]).contains("scratch.ignored"));
        assert!(!fx.room.join(".git").exists());
        assert_eq!(fs::read_dir(&fx.trash).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("dirty-lane-")).count(), 1);
        assert!(!git(&fx.remote, &["for-each-ref", "--format=%(refname)"]).contains("refs/rescue/"));
    }

    /// danger: lost-data: without this test, a concurrent edit during save would be overwritten or lost when the room moves to trash.
    #[test]
    fn rescue_refuses_when_file_modified_during_save() {
        let fx = Fixture::new("mid-save-race");
        let target = fx.room.join("race.txt");
        fs::write(&target, "before save\n").unwrap();
        let git_runner = Git { timeout: Duration::from_secs(30) };
        let gc = GcGit::new(&git_runner);
        let Inspect::Eligible(pre) = inspect(&fx.room, &gc) else { panic!("expected Eligible") };
        let target_clone = target.clone();
        let hook = move || { fs::write(&target_clone, "MODIFIED MID-SAVE!\n").unwrap(); };
        let res = save_and_pin(&fx.room, &fx.repo, &fx.repo.join(".git"), "lane/dirty-lane", NOW_S, &pre, &gc, &fx.settings("on"), Some(&hook));
        assert!(res.is_err(), "mid-save edit must refuse: {res:?}");
        assert!(git(&fx.repo, &["for-each-ref", "refs/rescue/dirty"]).is_empty());
        assert!(fx.room.join(".git").exists());
    }

    /// danger: secret: without this test, dirty rescue could commit .env, SSH keys, or API tokens into git object storage.
    #[test]
    fn rescue_refuses_secret_looking_filenames_and_content() {
        let fake_key = format!("token = {}api03-{}", "sk-ant-", "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789");
        for (tag, file, body, want_reason) in [
            ("secret-env", ".env", "FOO=bar\n", "secret-looking file"),
            ("secret-idrsa", "id_rsa", "not a real key\n", "secret-looking file"),
            ("secret-content", "notes.txt", fake_key.as_str(), "secret-looking content"),
        ] {
            let fx = Fixture::new(tag);
            fs::write(fx.room.join(file), body).unwrap();
            age_room(&fx.room, OLD_S);
            let got = pass_at(&fx.state, &fx.repo, &fx.settings("on"), true, NOW_S).unwrap();
            assert!(got["dirty_rescue"]["rescued"].as_array().unwrap().is_empty());
            let cands = got["dirty_rescue"]["candidates"].as_array().unwrap();
            assert_eq!(cands[0]["status"], "keep");
            assert!(cands[0]["reason"].as_str().unwrap().contains(want_reason));
            assert!(fx.room.join(file).exists());
            assert!(git(&fx.repo, &["for-each-ref", "refs/rescue/dirty"]).is_empty());
        }
    }

    /// danger: secret/lost-data: without the exact-set check, a path `status` cannot see (a global
    /// excludesFile the scrubbed `add -A` does not read, a gitlink, a race) is committed to the pin
    /// unverified — no secret scan, no size bound.
    #[test]
    fn expected_tree_paths_is_head_minus_deleted_union_entries() {
        let head: BTreeMap<String, (String, String)> = [
            ("a.txt", ("100644", "h1")),
            ("dir/b.txt", ("100644", "h2")),
            ("gone.txt", ("100644", "h3")),
            ("old-name.txt", ("100644", "h4")),
        ]
        .into_iter()
        .map(|(p, (m, o))| (p.to_owned(), (m.to_owned(), o.to_owned())))
        .collect();
        let mut entries = BTreeMap::new();
        entries.insert(
            "dir/b.txt".to_owned(),
            PreEntry { kind: EntryKind::Regular { exec: false }, bytes: b"new\n".to_vec() },
        );
        entries.insert(
            "new-name.txt".to_owned(),
            PreEntry { kind: EntryKind::Regular { exec: false }, bytes: b"renamed\n".to_vec() },
        );
        let pre = PreFlight {
            head_oid: "head".to_owned(),
            entries,
            deleted: ["gone.txt".to_owned(), "old-name.txt".to_owned()].into_iter().collect(),
            ignored: Vec::new(),
        };
        // gone.txt is deleted-only, old-name.txt renamed to new-name.txt: the expected set swaps both.
        let want: BTreeSet<String> = ["a.txt", "dir/b.txt", "new-name.txt"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(expected_tree_paths(&head, &pre), want);
    }

    /// danger: lost-data: without this test, dirty rescue could race with an active git index.lock or silently skip unreadable files.
    #[test]
    fn rescue_refuses_on_index_lock_and_unreadable_file() {
        let fx = Fixture::new("index-lock");
        fs::write(fx.room.join("dirty.txt"), "hello\n").unwrap();
        let lock_p = PathBuf::from(git(&fx.room, &["rev-parse", "--git-path", "index.lock"]));
        fs::write(if lock_p.is_absolute() { lock_p } else { fx.room.join(lock_p) }, "locked").unwrap();
        age_room(&fx.room, OLD_S);
        let got = pass_at(&fx.state, &fx.repo, &fx.settings("on"), true, NOW_S).unwrap();
        assert!(got["dirty_rescue"]["rescued"].as_array().unwrap().is_empty());
        assert!(fx.room.join("dirty.txt").exists());
        assert!(git(&fx.repo, &["for-each-ref", "refs/rescue/dirty"]).is_empty());

        let fx2 = Fixture::new("unreadable");
        let bad = fx2.room.join("unreadable.txt");
        fs::write(&bad, "cannot read me\n").unwrap();
        let mut perms = fs::metadata(&bad).unwrap().permissions();
        perms.set_mode(0o000);
        fs::set_permissions(&bad, perms).unwrap();
        age_room(&fx2.room, OLD_S);
        if fs::File::open(&bad).is_err() {
            let got = pass_at(&fx2.state, &fx2.repo, &fx2.settings("on"), true, NOW_S).unwrap();
            assert!(got["dirty_rescue"]["rescued"].as_array().unwrap().is_empty());
            assert!(got["dirty_rescue"]["candidates"][0]["reason"].as_str().unwrap().contains("failed read"));
            assert!(git(&fx2.repo, &["for-each-ref", "refs/rescue/dirty"]).is_empty());
        }
        let mut restore = fs::metadata(&bad).unwrap().permissions();
        restore.set_mode(0o644);
        let _ = fs::set_permissions(&bad, restore);
    }

    /// danger: lost-data: without this test, default report mode could mutate pins or move rooms before operator review.
    #[test]
    fn report_mode_lists_candidates_without_writing_pins_or_moving_rooms() {
        let fx = Fixture::new("report-only");
        fs::write(fx.room.join("untracked.txt"), "report me only\n").unwrap();
        age_room(&fx.room, OLD_S);
        let got = pass_at(&fx.state, &fx.repo, &fx.settings("report"), true, NOW_S).unwrap();
        assert_eq!(got["dirty_rescue"]["mode"], "report");
        assert_eq!(got["dirty_rescue"]["candidates"][0]["status"], "eligible");
        assert!(got["dirty_rescue"]["rescued"].as_array().unwrap().is_empty());
        assert!(fx.room.join(".git").exists() && fx.room.join("untracked.txt").exists());
        assert!(git(&fx.repo, &["for-each-ref", "refs/rescue/dirty"]).is_empty());
    }
}
