//! Safe JSONL event ledger mutation contract (`fabd/eventledger.py`).
//!
//! Gen3 source: `fabd/eventledger.py` at `4eb323f0e9` (394 lines).
//! Retains sibling `LockGuard`, planted-symlink refusal below `fab_home`'s parent, private 0600
//! regular files, fsynced append + new-file parent-dir fsync, and torn-tail/short-write recovery.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use fleetd_infra::fs::{sync_dir, LockGuard};
use serde_json::Value;

pub const MAX_EVENT_BYTES: usize = 64 * 1024;
pub const DEFAULT_LOCK_WAIT_S: f64 = 30.0;

pub fn oversize_reason(nbytes: usize) -> String {
    format!("the event is {nbytes} bytes and one ledger event may be at most {MAX_EVENT_BYTES} bytes (eventledger.MAX_EVENT_BYTES)")
}

/// Exact UTF-8 JSONL bytes (with trailing `\n`) an append writes for `row`, plus optional refusal reason.
pub fn encode(row: &Value) -> (Option<Vec<u8>>, Option<String>) {
    let mut bytes = match serde_json::to_vec(row) {
        Ok(b) => b,
        Err(e) => return (None, Some(format!("the event cannot be encoded as UTF-8 JSON ({e})"))),
    };
    bytes.push(b'\n');
    let why = (bytes.len() > MAX_EVENT_BYTES).then(|| oversize_reason(bytes.len()));
    (Some(bytes), why)
}

fn lex_abs(path: &Path) -> PathBuf {
    let base = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(path) };
    let mut out = PathBuf::new();
    for c in base.components() {
        match c { Component::CurDir => {} Component::ParentDir => { out.pop(); } other => out.push(other.as_os_str()) }
    }
    out
}

fn is_proper_under(path: &Path, root: &Path) -> bool { path != root && path.starts_with(root) }

/// Boundary above which platform symlinks (e.g. `/var -> /private/var`) are trusted and at/below
/// which any symlink is a planted link (`fabd/eventledger.py:_trusted_root`).
pub fn trusted_root(path: &Path, fab_home: Option<&Path>) -> Option<PathBuf> {
    let root = lex_abs(fab_home?).parent()?.to_path_buf();
    let abs = lex_abs(path);
    if is_proper_under(&abs, &root) { Some(root) } else if abs == root || is_proper_under(&root, &abs) { Some(abs) } else { None }
}

/// First symlink component of `path` that fab is entitled to judge, or `None`.
pub fn planted_link(path: &Path, fab_home: Option<&Path>) -> Option<PathBuf> {
    let abs = lex_abs(path);
    let mut head = trusted_root(&abs, fab_home).unwrap_or_else(|| PathBuf::from("/"));
    for comp in abs.strip_prefix(&head).ok()?.components() {
        if let Component::Normal(part) = comp {
            head.push(part);
            if fs::symlink_metadata(&head).is_ok_and(|m| m.file_type().is_symlink()) { return Some(head); }
        }
    }
    None
}

fn mkdirs_safe(path: &Path, fab_home: Option<&Path>) -> Result<(), String> {
    let (mut missing, mut anc) = (Vec::new(), path.to_path_buf());
    while fs::symlink_metadata(&anc).is_err() {
        missing.push(anc.clone());
        match anc.parent() { Some(p) if p != anc => anc = p.to_path_buf(), _ => break }
    }
    if planted_link(&anc, fab_home).is_some() { return Err("ledger parent contains a symlink".into()); }
    for child in missing.into_iter().rev() {
        match fs::create_dir(&child) {
            Ok(()) => { let _ = fs::set_permissions(&child, fs::Permissions::from_mode(0o700)); }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if !fs::symlink_metadata(&child).map_err(|err| err.to_string())?.file_type().is_dir() {
                    return Err("raced ledger parent is unsafe".into());
                }
            }
            Err(e) => return Err(e.to_string()),
        }
        if let Some(parent) = child.parent() { sync_dir(parent).map_err(|e| e.to_string())?; }
    }
    Ok(())
}

fn prepare_ledger(path: &Path, create: bool, fab_home: Option<&Path>) -> Result<PathBuf, String> {
    let abs = lex_abs(path);
    let parent = abs.parent().ok_or_else(|| "ledger path has no parent".to_string())?;
    if create { mkdirs_safe(parent, fab_home)?; }
    if planted_link(parent, fab_home).is_some() { return Err("ledger parent contains a symlink".into()); }
    if !fs::symlink_metadata(parent).map_err(|e| e.to_string())?.file_type().is_dir() {
        return Err("ledger parent is not a directory".into());
    }
    match fs::symlink_metadata(&abs) {
        Ok(md) if md.file_type().is_symlink() => return Err("ledger path is a symlink".into()),
        Ok(md) if !md.file_type().is_file() => return Err("ledger path is not a regular file".into()),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    Ok(abs)
}

fn unterminated_tail(file: &File, size: u64) -> Result<bool, std::io::Error> {
    if size == 0 { return Ok(false); }
    let mut b = [0u8; 1];
    file.read_exact_at(&mut b, size - 1)?;
    Ok(b[0] != b'\n')
}

fn trim_torn_tail(file: &File, size: u64) -> Result<u64, std::io::Error> {
    if !unterminated_tail(file, size)? { return Ok(size); }
    let (mut end, mut buf) = (size, [0u8; 8192]);
    while end > 0 {
        let start = end.saturating_sub(8192);
        let len = (end - start) as usize;
        file.read_exact_at(&mut buf[..len], start)?;
        if let Some(pos) = buf[..len].iter().rposition(|&c| c == b'\n') { return Ok(start + pos as u64 + 1); }
        end = start;
    }
    Ok(0)
}

#[derive(Clone, Copy, Debug)]
pub struct AppendOptions { pub repair_tail: bool, pub cooperating_writers: bool }
impl Default for AppendOptions { fn default() -> Self { Self { repair_tail: true, cooperating_writers: true } } }

fn os_err(e: impl std::fmt::Display) -> String { format!("OSError: {e}") }
fn res_pair(r: Result<(), String>) -> (bool, Option<String>) { match r { Ok(()) => (true, None), Err(e) => (false, Some(e)) } }

fn append_unlocked_inner(path: &Path, row: &Value, opts: AppendOptions, fab_home: Option<&Path>) -> Result<(), String> {
    let repair_tail = opts.repair_tail && opts.cooperating_writers;
    let (payload_opt, reason) = encode(row);
    if let Some(why) = reason { return Err(why); }
    let payload = payload_opt.ok_or_else(|| "empty encoded payload".to_string())?;
    let abs = prepare_ledger(path, true, fab_home)?;
    let new_file = !abs.exists();
    let mut file = OpenOptions::new().read(true).append(true).create(true).mode(0o600).custom_flags(0o400000)
        // fail-open-allow: private 0600 O_NOFOLLOW append handle for JSONL event ledger mutation
        .open(&abs).map_err(os_err)?;
    let md = file.metadata().map_err(os_err)?;
    if !md.file_type().is_file() || md.nlink() != 1 { return Err("OSError: ledger is not a private regular file".into()); }
    let size = md.len();
    if !repair_tail && unterminated_tail(&file, size).map_err(os_err)? {
        return Err("the ledger has an unterminated trailing event; no bytes were appended".into());
    }
    let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    let before = if repair_tail { trim_torn_tail(&file, size).map_err(os_err)? } else { size };
    if before != size { file.set_len(before).and_then(|_| file.sync_all()).map_err(os_err)?; }
    if let Err(e) = file.write_all(&payload) {
        if !opts.cooperating_writers { return Err(format!("OSError: {e}; append outcome UNKNOWN; bytes retained without rollback")); }
        let rolled = if file.set_len(before).and_then(|_| file.sync_all()).is_ok() { "; the append was rolled back" } else { "; the rollback ALSO failed" };
        return Err(format!("OSError: {e}{rolled}"));
    }
    if let Err(e) = file.sync_all() {
        if opts.cooperating_writers { let _ = file.set_len(before).and_then(|_| file.sync_all()); }
        return Err(os_err(e));
    }
    if let Some(parent) = abs.parent().filter(|_| new_file) { sync_dir(parent).map_err(os_err)?; }
    Ok(())
}

/// Append one JSONL event while caller holds sibling lock, returning `(appended, refusal_reason)`.
pub fn append_unlocked_checked(path: &Path, row: &Value, opts: AppendOptions, fab_home: Option<&Path>) -> (bool, Option<String>) {
    res_pair(append_unlocked_inner(path, row, opts, fab_home))
}

fn append_checked_inner(path: &Path, row: &Value, opts: AppendOptions, fab_home: Option<&Path>) -> Result<(), String> {
    let abs = prepare_ledger(path, true, fab_home)?;
    let lock_path = PathBuf::from(format!("{}.lock", abs.display()));
    // gen3 `locked()` polls flock for up to DEFAULT_LOCK_WAIT_S (30 s) before yielding False;
    // a single try would refuse every append that merely overlaps a peer's write.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(DEFAULT_LOCK_WAIT_S); // duration-secs-f64-allow: compile-time constant DEFAULT_LOCK_WAIT_S
    let _guard = LockGuard::exclusive_until(&lock_path, deadline, std::time::Duration::from_millis(10))
        .map_err(|e| format!("lock busy or unavailable: {e}"))?;
    append_unlocked_inner(&abs, row, opts, fab_home)
}

/// Acquire sibling `<path>.lock` via `fleetd_infra::fs::LockGuard` and append `row`.
pub fn append_checked(path: &Path, row: &Value, opts: AppendOptions, fab_home: Option<&Path>) -> (bool, Option<String>) {
    res_pair(append_checked_inner(path, row, opts, fab_home))
}
