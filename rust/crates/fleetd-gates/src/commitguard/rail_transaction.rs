//! Apply one rail hook plan, rolling back published artifacts on ordinary failure.
//! The caller holds the installer lock and keeps the hooks directory and its ancestors stable.

use fleetd_infra::fs::{
    capture_no_follow, open_no_follow, replace_atomic, replace_atomic_checked, ReplaceError, ReplaceOptions,
};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub(super) bytes: Vec<u8>,
    pub(super) mode: u32,
}

pub(super) fn snapshot(path: &Path) -> io::Result<Option<Snapshot>> {
    match capture_no_follow(path) {
        Ok((bytes, meta)) => Ok(Some(Snapshot { bytes, mode: meta.permissions().mode() & 0o7777 })),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub(super) struct PlannedWrite<'a> {
    pub(super) path: &'a Path,
    pub(super) expected: Option<&'a Snapshot>,
    pub(super) bytes: &'a [u8],
    pub(super) mode: u32,
}

fn revalidate(write: &PlannedWrite<'_>) -> io::Result<()> {
    if snapshot(write.path)?.as_ref() != write.expected {
        return Err(io::Error::other("artifact bytes or mode changed since plan; plan again"));
    }
    Ok(())
}

fn open_directory(path: &Path) -> io::Result<File> {
    let dir = open_no_follow(path, OpenOptions::new().read(true), true)?;
    if !dir.metadata()?.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a directory"));
    }
    Ok(dir)
}

// writes: <repository>/.git/hooks; asked fleetd commit-guard install --apply
fn set_mode(dir: &File, mode: u32) -> io::Result<()> {
    let current = || Ok::<_, io::Error>(dir.metadata()?.permissions().mode() & 0o7777);
    if current()? != mode {
        dir.set_permissions(Permissions::from_mode(mode))?;
        if current()? != mode {
            return Err(io::Error::other(format!("directory mode did not become {mode:04o}")));
        }
    }
    Ok(())
}

/// Recheck every direct child before touching any, then publish in order. `complete` is the final
/// step, after restoring the hooks directory's original mode. It may be a read-back or a single
/// atomic commit outside that directory: it must leave external state unchanged on `Err` and must
/// not mutate this directory. No operation that can fail follows a successful completion.
pub(super) fn apply(
    hooks_dir: &Path,
    writes: &[PlannedWrite<'_>],
    complete: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if writes.is_empty() {
        return complete();
    }
    let dir_error = |e| format!("hooks directory {}: {e}", hooks_dir.display());
    let dir = match open_directory(hooks_dir) {
        Ok(dir) => Some(dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(dir_error(e)),
    };
    let mut names = HashSet::new();
    for write in writes {
        let path = write.path;
        if !path.file_name().is_some_and(|name| {
            // Compare the actual spelling: Path equality can normalize trailing `/.`,
            // which the reader/remover and the atomic writer would not handle alike.
            path.as_os_str() == hooks_dir.join(name).as_os_str() && names.insert(name)
        }) {
            return Err(format!("{} is not a unique direct child of {}", path.display(), hooks_dir.display()));
        }
        // The shared atomic writer cannot publish special mode bits. Refuse before any
        // change rather than accepting a file whose original mode we could not restore.
        if write.mode & !0o777 != 0 || write.expected.is_some_and(|old| old.mode & !0o777 != 0) {
            return Err(format!("{} has a planned or original mode the atomic writer cannot preserve", path.display()));
        }
        revalidate(write).map_err(|e| format!("snapshot {}: {e}", path.display()))?;
    }

    if let Some(dir) = dir {
        return apply_in_directory(hooks_dir, &dir, writes, complete);
    }
    fs::create_dir(hooks_dir).map_err(&dir_error)?;
    let result = open_directory(hooks_dir)
        .map_err(dir_error)
        .and_then(|dir| apply_in_directory(hooks_dir, &dir, writes, complete));
    result.map_err(|cause| match fs::remove_dir(hooks_dir) {
        Ok(()) => cause,
        Err(e) => format!("{cause}; rollback failed: remove created directory {}: {e}", hooks_dir.display()),
    })
}

fn apply_in_directory(
    hooks_dir: &Path,
    dir: &File,
    writes: &[PlannedWrite<'_>],
    complete: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let mode = dir.metadata().map_err(|e| format!("stat {}: {e}", hooks_dir.display()))?.permissions().mode() & 0o7777;
    let writable = mode | 0o200;
    let make_writable = || set_mode(dir, writable).map_err(|e| format!("make {} writable: {e}", hooks_dir.display()));
    let restore_mode =
        || set_mode(dir, mode).map_err(|e| format!("restore directory mode on {}: {e}", hooks_dir.display()));
    let mut published = 0;
    let result = (|| {
        make_writable()?;
        for write in writes {
            let result = replace_atomic_checked(write.path, write.bytes, ReplaceOptions { mode: write.mode }, || {
                revalidate(write)
            });
            // A failed parent sync still leaves the rename visible; roll that file back too.
            if !matches!(&result, Err(ReplaceError::NotPublished(_))) {
                published += 1;
            }
            result.map_err(|e| format!("write {}: {e}", write.path.display()))?;
        }
        restore_mode()?;
        complete().map_err(|e| format!("complete rail install: {e}"))
    })();
    let Err(cause) = result else { return Ok(()) };

    let mut errors = Vec::new();
    if published != 0 {
        errors.extend(make_writable().err());
        restore_artifacts(hooks_dir, dir, &writes[..published], &mut errors);
    }
    errors.extend(restore_mode().err());
    if errors.is_empty() {
        Err(cause)
    } else {
        Err(format!("{cause}; rollback failed: {}", errors.join("; ")))
    }
}

// writes: <repository>/.git/hooks; asked fleetd commit-guard install --apply
fn restore_artifacts(hooks_dir: &Path, dir: &File, writes: &[PlannedWrite<'_>], errors: &mut Vec<String>) {
    let mut removed = false;
    for write in writes.iter().rev() {
        let path = write.path;
        if let Some(old) = write.expected {
            if let Err(e) = replace_atomic(path, &old.bytes, ReplaceOptions { mode: old.mode }) {
                errors.push(format!("restore {}: {e}", path.display()));
            }
        } else {
            match fs::remove_file(path) {
                Ok(()) => removed = true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => errors.push(format!("remove created artifact {}: {e}", path.display())),
            }
        }
    }
    if removed {
        errors.extend(dir.sync_all().err().map(|e| format!("sync artifact removals in {}: {e}", hooks_dir.display())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::crypto::{hex_encode, random_bytes};
    use std::os::unix::fs::DirBuilderExt;
    use std::path::PathBuf;

    struct Fixture {
        root: PathBuf,
        hooks: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("rail-txn-{}", hex_encode(&random_bytes::<16>().unwrap())));
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            let hooks = root.join("artifacts");
            fs::create_dir(&hooks).unwrap();
            Self { root, hooks }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.hooks, Permissions::from_mode(0o700));
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn old_file(path: &Path) -> Snapshot {
        fs::write(path, b"old artifact\n").unwrap();
        fs::set_permissions(path, Permissions::from_mode(0o640)).unwrap();
        snapshot(path).unwrap().unwrap()
    }

    fn write<'a>(path: &'a Path, expected: Option<&'a Snapshot>) -> PlannedWrite<'a> {
        PlannedWrite { path, expected, bytes: b"new artifact\n", mode: 0o600 }
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn a_later_staging_io_error_restores_old_bytes_and_mode_and_removes_new_artifacts() {
        let fx = Fixture::new();
        let door = fx.hooks.join("existing");
        let companion = fx.hooks.join("new");
        let old = old_file(&door);
        fs::set_permissions(&fx.hooks, Permissions::from_mode(0o550)).unwrap();
        // The basename fits on Linux's 255-byte-name fixture filesystems; the atomic writer's
        // staging suffix does not. The failure is real file I/O, after two successful renames.
        let too_long_to_stage = fx.hooks.join("x".repeat(255));
        let writes = [write(&companion, None), write(&door, Some(&old)), write(&too_long_to_stage, None)];
        let error = apply(&fx.hooks, &writes, || panic!("completion after failed write")).unwrap_err();
        assert!(error.starts_with(&format!("write {}: not published:", too_long_to_stage.display())), "{error}");
        assert!(error.contains("File name too long"), "{error}");
        assert_eq!(snapshot(&door).unwrap(), Some(old));
        assert_eq!(snapshot(&companion).unwrap(), None);
        assert_eq!(fs::read_dir(&fx.hooks).unwrap().count(), 1);
        assert_eq!(mode(&fx.hooks), 0o550);
    }

    #[test]
    fn failed_completion_rolls_back_after_directory_permissions_were_restored() {
        let fx = Fixture::new();
        let door = fx.hooks.join("existing");
        let companion = fx.hooks.join("new");
        let old = old_file(&door);
        fs::set_permissions(&fx.hooks, Permissions::from_mode(0o550)).unwrap();
        let writes = [write(&door, Some(&old)), write(&companion, None)];
        let error = apply(&fx.hooks, &writes, || {
            assert_eq!(mode(&fx.hooks), 0o550);
            for write in &writes {
                assert_eq!(
                    snapshot(write.path).unwrap(),
                    Some(Snapshot { bytes: write.bytes.to_vec(), mode: write.mode })
                );
            }
            Err("read-back fixture failed".into())
        })
        .unwrap_err();
        assert_eq!(error, "complete rail install: read-back fixture failed");
        assert_eq!(snapshot(&door).unwrap(), Some(old));
        assert_eq!(snapshot(&companion).unwrap(), None);
        assert_eq!(mode(&fx.hooks), 0o550);
    }

    #[test]
    fn a_stale_mode_refuses_before_the_first_write() {
        let fx = Fixture::new();
        let door = fx.hooks.join("existing");
        let companion = fx.hooks.join("new");
        let old = old_file(&door);
        fs::set_permissions(&door, Permissions::from_mode(0o600)).unwrap();
        let error = apply(&fx.hooks, &[write(&companion, None), write(&door, Some(&old))], || {
            panic!("completion with stale plan")
        })
        .unwrap_err();
        assert!(error.contains("changed since plan"), "{error}");
        assert_eq!(fs::read(&door).unwrap(), old.bytes);
        assert_eq!(mode(&door), 0o600);
        assert_eq!(snapshot(&companion).unwrap(), None);
    }

    #[test]
    fn restores_other_artifacts_when_one_restore_fails() {
        let fx = Fixture::new();
        let created = fx.hooks.join("new");
        let blocked = fx.hooks.join("blocked");
        fs::write(&created, b"published").unwrap();
        fs::create_dir(&blocked).unwrap();
        let old = Snapshot { bytes: b"old".to_vec(), mode: 0o640 };
        let dir = open_directory(&fx.hooks).unwrap();
        let mut errors = Vec::new();
        restore_artifacts(&fx.hooks, &dir, &[write(&created, None), write(&blocked, Some(&old))], &mut errors);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with(&format!("restore {}: not published:", blocked.display())), "{errors:?}");
        assert_eq!(snapshot(&created).unwrap(), None);
    }

    #[test]
    fn fresh_directory_is_removed_on_failure_and_kept_on_success() {
        let fx = Fixture::new();
        fs::remove_dir(&fx.hooks).unwrap();
        let target = fx.hooks.join("new");
        let writes = [write(&target, None)];
        assert!(apply(&fx.hooks, &writes, || Err("completion fixture failed".into())).is_err());
        assert!(!fx.hooks.exists());
        apply(&fx.hooks, &writes, || Ok(())).unwrap();
        assert_eq!(snapshot(&target).unwrap(), Some(Snapshot { bytes: b"new artifact\n".to_vec(), mode: 0o600 }));
    }
}
