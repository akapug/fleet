//! Gen5 Duty 13 port of Gen3 `fleetd/sharedff.py` stale `index.lock` healing (`5f82b2f1fa65`).
//!
//! `lock_holder` checks `/proc/<pid>/fd` links to prove whether any process holds an `index.lock`
//! open before stale-lock recovery moves it aside into `.git/fleet-stale-locks/`.
//!
//! Non-dumpable processes (e.g. `(sd-pam)`, `ssh-agent`, sandboxed renderers) have their
//! `/proc/<pid>/fd` directory owned by another uid (root) so `read_dir` fails with `EACCES`.
//! Git never drops dumpability and opens its lock `O_CLOEXEC`, so a non-dumpable process whose
//! fd dir belongs to another uid cannot hold `index.lock` and must not block stale-lock healing.

use fleetd_infra::time::UtcTimestamp;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const STALE_LOCK_KEY: &str = "shared_ff.stale_lock_s";
pub const ASIDE_DIR: &str = "fleet-stale-locks";
pub const RECORD_NAME: &str = "fleet-shared-ff.UNKNOWN.json";

/// Why a process may hold the file at `path` open, else `None` (exact port of gen3 `sharedff.py:lock_holder`).
///
/// A lock's writer creates it, so it runs as the file's owner:
/// - A process of that uid whose `fd` dir is also owned by that uid and cannot be listed may be
///   the holder, keeping the lock where it is.
/// - A process of another uid, or a non-dumpable process whose `/proc/<pid>/fd` dir the kernel
///   handed to another uid (root), cannot hold a git `index.lock` and is ignored.
pub fn lock_holder(path: &Path, proc: &Path) -> Option<String> {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let uid = match fs::metadata(path) {
        Ok(md) => md.uid(),
        Err(e) => return Some(format!("the process table could not be read: {e}")),
    };
    let entries = match fs::read_dir(proc) {
        Ok(rd) => rd,
        Err(e) => return Some(format!("the process table could not be read: {e}")),
    };
    let mut pids: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    pids.sort();

    for pid in pids {
        let pid_dir = proc.join(&pid);
        let fds = pid_dir.join("fd");
        let rd = match fs::read_dir(&fds) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(_) => {
                if let (Ok(pid_md), Ok(fd_md)) = (fs::metadata(&pid_dir), fs::metadata(&fds)) {
                    if pid_md.uid() == uid && fd_md.uid() == uid {
                        return Some(format!(
                            "pid {pid} runs as the lock's owner and its fds cannot be read"
                        ));
                    }
                }
                continue;
            }
        };
        for entry in rd.flatten() {
            if let Ok(target) = fs::read_link(entry.path()) {
                if target == real {
                    return Some(format!("pid {pid} holds it open"));
                }
            }
        }
    }
    None
}

fn utc_stamp(now_s: f64) -> String {
    UtcTimestamp::from_unix_parts(now_s.floor() as i64, 0)
        .map(|ts| {
            let s = ts.format_utc_seconds(); // YYYY-MM-DDTHH:MM:SSZ
            s.replace(['-', ':'], "")
        })
        .unwrap_or_else(|| "19700101T000000Z".to_string())
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Inspect and optionally move a stale unheld `.git/index.lock` aside into `.git/fleet-stale-locks/`.
///
/// Returns `None` when no `index.lock` exists, or `Some((moved, evidence))`. Never treats an
/// unknown holder as absent.
pub fn heal_stale_lock(
    root: &Path,
    max_age_s: f64,
    now_s: f64,
    proc: &Path,
    apply: bool,
) -> Option<(bool, String)> {
    let gitdir = root.join(".git");
    let path = gitdir.join("index.lock");
    let kept = |why: &str| Some((false, format!("kept {}'s index.lock: {why}", root.display())));

    let st = match fs::symlink_metadata(&path) {
        Ok(md) => md,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return None;
        }
        Err(e) => return kept(&format!("could not read it: {e}")),
    };
    if !st.file_type().is_file() {
        return kept("not a regular file");
    }
    let mtime_s = st.mtime() as f64 + (st.mtime_nsec() as f64 / 1e9);
    let age = now_s - mtime_s;
    if age < max_age_s {
        return kept(&format!(
            "younger than the {} s recovery threshold",
            max_age_s as i64
        ));
    }
    let gitdir_md = match fs::symlink_metadata(&gitdir) {
        Ok(md) if md.file_type().is_dir() => md,
        _ => return kept("not the checkout's physical .git directory"),
    };
    let _ = gitdir_md;
    if fs::canonicalize(&gitdir).ok().as_deref() != Some(gitdir.as_path())
        || !gitdir.join("HEAD").is_file()
    {
        return kept("not the checkout's physical .git directory");
    }
    if fs::symlink_metadata(gitdir.join(RECORD_NAME)).is_ok() {
        return kept("a previous shared-ff pass left an in-flight record");
    }
    if let Some(why) = lock_holder(&path, proc) {
        return kept(&why);
    }
    if !apply {
        return Some((
            false,
            format!(
                "would move {}'s index.lock aside: {} min old, {} bytes, no process held it open",
                root.display(),
                (age / 60.0).floor() as i64,
                st.len()
            ),
        ));
    }

    let aside = gitdir.join(ASIDE_DIR);
    if let Err(e) = fs::create_dir_all(&aside) {
        return kept(&format!("could not move it aside: {e}"));
    }
    match fs::symlink_metadata(&aside) {
        Ok(md) if md.file_type().is_dir() => {}
        _ => return kept("quarantine is not a physical directory"),
    }
    let stamp = utc_stamp(now_s);
    let dest = aside.join(format!("index.lock.{stamp}.{}", unix_nanos()));
    let fresh = match fs::symlink_metadata(&path) {
        Ok(md) => md,
        Err(e) => return kept(&format!("could not move it aside: {e}")),
    };
    if (fresh.dev(), fresh.ino(), fresh.ctime(), fresh.ctime_nsec())
        != (st.dev(), st.ino(), st.ctime(), st.ctime_nsec())
    {
        return kept("the lock changed during the holder check");
    }
    if let Err(e) = fs::rename(&path, &dest) {
        return kept(&format!("could not move it aside: {e}"));
    }
    Some((
        true,
        format!(
            "moved {}'s index.lock aside: {} min old, {} bytes, no process held it open; kept at {}",
            root.display(),
            (age / 60.0).floor() as i64,
            st.len(),
            dest.display()
        ),
    ))
}
