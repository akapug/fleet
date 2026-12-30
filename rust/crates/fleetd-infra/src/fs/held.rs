//! [`HeldDirectory`]: a directory reached without following any symlink and held open for operations
//! on its direct children — live `..` custody against a pinned `(dev, ino, mnt_id)`, child opens,
//! creates and verified renames, and atomic replacement beneath the held descriptor.

use super::at;
use super::{
    bad_input, check_child_name, open_child, open_directory, parent_dir, require_dir_identity,
    require_dir_mount, require_write_custody, EntryStat, HeldReadDir, InPlaceError, ReplaceError,
    ReplaceOptions,
};
#[cfg(not(target_os = "linux"))]
use super::{open_in_place_at, replace_in_open_dir, write_in_place};
#[cfg(target_os = "linux")]
use super::{replace_atomic, replace_in_place};
use std::fs::{self, File};
#[cfg(target_os = "linux")]
use std::fs::Permissions;
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// A directory reached without following any symlink and held open for operations on its direct children.
/// Replacing its pathname does not redirect operations through the descriptor.
pub struct HeldDirectory(File);

impl HeldDirectory {
    /// Walk an absolute path from `/`, holding each parent across the next open, no component followed.
    pub fn open(path: &Path) -> io::Result<Self> {
        use std::path::Component;
        if !path.is_absolute() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        #[cfg(target_os = "linux")]
        let step_flags = libc::O_PATH | libc::O_DIRECTORY;
        #[cfg(not(target_os = "linux"))]
        let step_flags = libc::O_RDONLY | libc::O_DIRECTORY;
        let mut dir = open_directory(Path::new("/"))?;
        for part in path.components() {
            match part {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(name) => dir = open_child(&dir, name, step_flags)?,
                _ => return Err(io::ErrorKind::InvalidInput.into()),
            }
        }
        Ok(Self(dir))
    }

    /// Open `path`'s holding parent directory via [`Self::open`], returning `(parent, entry_name, parent_path)`.
    pub fn open_parent_of(path: &Path) -> io::Result<(Self, std::ffi::OsString, std::path::PathBuf)> {
        let name = path.file_name().ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?.to_os_string();
        let parent_path = parent_dir(path).to_path_buf();
        Ok((Self::open(&parent_path)?, name, parent_path))
    }

    pub fn metadata(&self) -> io::Result<fs::Metadata> {
        self.0.metadata()
    }

    /// Open one direct child for reading: a symlink is refused and a FIFO cannot block the open.
    pub fn open_read(&self, name: &std::ffi::OsStr) -> io::Result<File> {
        open_child(&self.0, name, libc::O_RDONLY | libc::O_NONBLOCK)
    }

    /// `statx(2)` / `fstat(2)` on this held directory descriptor.
    pub fn stat(&self) -> io::Result<EntryStat> {
        at::fstat(&self.0)
    }

    /// `statx(2)` / `fstatat(2, AT_SYMLINK_NOFOLLOW)` on one plain child component beneath this held directory.
    pub fn stat_child(&self, name: &std::ffi::OsStr) -> io::Result<EntryStat> {
        at::fstatat_no_follow(&self.0, name)
    }

    /// Open one plain child directory with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`.
    pub fn open_dir_child(&self, name: &std::ffi::OsStr) -> io::Result<Self> {
        open_child(&self.0, name, libc::O_RDONLY | libc::O_DIRECTORY).map(Self)
    }

    #[cfg(target_os = "linux")]
    fn descriptor_path(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(format!("/proc/self/fd/{}", self.0.as_raw_fd()))
    }

    /// Enumerate this held inode, not the path it was opened from. Callers should open each returned name relative to `self`.
    pub fn read_dir(&self) -> io::Result<HeldReadDir> {
        at::read_dir(&self.0)
    }

    /// Durably replace one plain child on this held inode. On Linux this routes through the
    /// kernel's descriptor link so it also works when `self` was opened with `O_PATH`; on macOS
    /// it stages and renames directly under `&self.0` without `/proc`.
    pub fn replace_atomic(&self, name: &std::ffi::OsStr, data: &[u8], options: ReplaceOptions) -> Result<(), ReplaceError> {
        check_child_name(name).map_err(ReplaceError::NotPublished)?;
        #[cfg(target_os = "linux")]
        {
            replace_atomic(&self.descriptor_path().join(name), data, options)
        }
        #[cfg(not(target_os = "linux"))]
        {
            replace_in_open_dir(&self.0, name, data, options)
        }
    }

    pub fn replace_in_place(&self, name: &std::ffi::OsStr, data: &[u8], options: ReplaceOptions) -> Result<(), InPlaceError> {
        check_child_name(name).map_err(InPlaceError::Write)?;
        #[cfg(target_os = "linux")]
        {
            replace_in_place(&self.descriptor_path().join(name), data, options)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let (file, created) = open_in_place_at(&self.0, name).map_err(InPlaceError::Write)?;
            write_in_place(&file, data, options)?;
            if created {
                self.0.sync_all().map_err(InPlaceError::Sync)?;
            }
            Ok(())
        }
    }

    /// Create a fresh plain child directory with `mode` and hold it: an entry already at that name is `AlreadyExists`,
    /// never reused, so the directory held is the one this call made (it is opened without following a link).
    pub fn create_fresh_dir_child(&self, name: &std::ffi::OsStr, mode: u32) -> io::Result<Self> {
        at::mkdirat(&self.0, name, mode)?;
        self.open_dir_child(name)
    }

    /// Move one plain child of this directory to `to_name` in `to`, never replacing an entry there (`AlreadyExists`).
    pub fn rename_child_noreplace(&self, name: &std::ffi::OsStr, to: &HeldDirectory, to_name: &std::ffi::OsStr) -> io::Result<()> {
        at::rename_noreplace(&self.0, name, &to.0, to_name)
    }

    /// Open a plain child directory, creating it if absent. A link at that name is never followed.
    pub fn open_or_create_dir_child(&self, name: &std::ffi::OsStr) -> io::Result<Self> {
        match self.open_dir_child(name) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            opened => return opened,
        }
        match at::mkdirat(&self.0, name, 0o777) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        self.open_dir_child(name)
    }

    /// Create a new file at one plain child name, never following or replacing an existing entry.
    pub fn create_new_file_child(&self, name: &std::ffi::OsStr) -> io::Result<File> {
        check_child_name(name)?;
        at::openat(&self.0, name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o666)
    }

    /// Verify this held directory is owned by `expected_uid`, not world-writable (`mode & 0o002 == 0`),
    /// and carries a valid mount identity on Linux (`STATX_MNT_ID`).
    pub fn verify_write_custody(&self, expected_uid: u32) -> io::Result<EntryStat> {
        let st = self.stat()?;
        require_write_custody(&st, expected_uid, "directory lacks write custody (foreign owner or world-writable)")?;
        if !st.matches_mount(st.dev, st.mnt_id) {
            return Err(bad_input("directory has unknown mount identity"));
        }
        Ok(st)
    }

    /// Verify live `".."` matches `(expected_dev, expected_ino, expected_mnt_id)` and, when `write_uid`
    /// is `Some(uid)`, also satisfies write custody (`uid == expected_uid` and not world-writable).
    pub fn verify_parent_custody(&self, expected_dev: u64, expected_ino: u64, expected_mnt_id: Option<u64>, write_uid: Option<u32>) -> io::Result<()> {
        let st = at::fstatat_dotdot(&self.0)?;
        require_dir_identity(&st, expected_dev, expected_ino, expected_mnt_id, "directory moved outside custody")?;
        if let Some(uid) = write_uid {
            require_write_custody(&st, uid, "parent directory lacks write custody")?;
        }
        Ok(())
    }

    pub(crate) fn open_parent_path(&self) -> io::Result<File> {
        at::open_dotdot_path(&self.0)
    }

    /// Descend strictly component-by-component from `self` using `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`,
    /// verifying `matches_mount(expected_dev, expected_mnt_id)`, live `".."` custody, and (when `write_uid` is `Some`)
    /// write custody (`uid == write_uid`, not world-writable) on `self` and every intermediate directory.
    /// Returns `Ok(None)` when `components` is empty (caller uses `self` directly).
    pub fn open_subpath_custody(
        &self,
        components: &[&std::ffi::OsStr],
        expected_dev: u64,
        expected_mnt_id: Option<u64>,
        write_uid: Option<u32>,
    ) -> io::Result<Option<Self>> {
        if components.is_empty() {
            return Ok(None);
        }
        let root_st = self.stat()?;
        require_dir_mount(&root_st, expected_dev, expected_mnt_id, write_uid, "root directory mount mismatch", "root directory lacks write custody")?;
        let mut prev = (root_st.dev, root_st.ino, root_st.mnt_id);
        let mut cur: Option<Self> = None;
        for &comp in components {
            let next = cur.as_ref().unwrap_or(self).open_dir_child(comp)?;
            let st = next.stat()?;
            require_dir_mount(&st, expected_dev, expected_mnt_id, write_uid, "intermediate directory crossed mount boundary", "intermediate directory lacks write custody")?;
            next.verify_parent_custody(prev.0, prev.1, prev.2, write_uid)?;
            prev = (st.dev, st.ino, st.mnt_id);
            cur = Some(next);
        }
        Ok(cur)
    }

    /// Open one plain child directory pinned to `(expected_dev, expected_ino, expected_mnt_id)`, restoring `u+rwx`
    /// without following symlinks when owned by `euid` and read-only (`fchmod` when readable, else
    /// `O_PATH | O_DIRECTORY | O_NOFOLLOW` + `(dev, ino, mnt_id)` verify + `/proc/self/fd/<fd>` chmod +
    /// verified reopen). Refuses directories that fail write custody (`uid != euid` or world-writable).
    pub fn open_dir_child_restore_mode(
        &self,
        name: &std::ffi::OsStr,
        expected_dev: u64,
        expected_ino: u64,
        expected_mnt_id: Option<u64>,
        euid: u32,
    ) -> io::Result<Self> {
        let self_st = at::fstat(&self.0)?;
        require_write_custody(&self_st, euid, "parent directory lacks write custody")?;
        let verify_opened = |file: File| -> io::Result<(Self, EntryStat)> {
            let st = at::fstat(&file)?;
            require_dir_identity(&st, expected_dev, expected_ino, expected_mnt_id, "changed before it could be opened")?;
            require_write_custody(&st, euid, "directory lacks write custody")?;
            let child = Self(file);
            child.verify_parent_custody(self_st.dev, self_st.ino, self_st.mnt_id, Some(euid))?;
            Ok((child, st))
        };
        match open_child(&self.0, name, libc::O_RDONLY | libc::O_DIRECTORY) {
            Ok(file) => {
                let (child, st) = verify_opened(file)?;
                if (st.mode & 0o700) != 0o700 {
                    at::fchmod(&child.0, (st.mode & 0o7777) | 0o700)?;
                }
                Ok(child)
            }
            Err(err) if matches!(err.raw_os_error(), Some(libc::EACCES | libc::EPERM)) => {
                #[cfg(target_os = "linux")]
                {
                    let pinned = open_child(&self.0, name, libc::O_PATH | libc::O_DIRECTORY)?;
                    let st = at::fstat(&pinned)?;
                    require_dir_identity(&st, expected_dev, expected_ino, expected_mnt_id, "changed before its mode could be restored")?;
                    require_write_custody(&st, euid, "directory lacks write custody")?;
                    // A 0o000 dir has no +x so fstatat(pinned, "..") returns EACCES until mode is restored;
                    // verify `self/name` still pins the exact `(dev, ino, mnt_id)` right before restoring u+rwx.
                    require_dir_identity(&at::fstatat_no_follow(&self.0, name)?, expected_dev, expected_ino, expected_mnt_id, "directory moved outside custody")?;
                    let restored = (st.mode & 0o7777) | 0o700;
                    fs::set_permissions(format!("/proc/self/fd/{}", pinned.as_raw_fd()), Permissions::from_mode(restored))?;
                    let file = open_child(&self.0, name, libc::O_RDONLY | libc::O_DIRECTORY)?;
                    Ok(verify_opened(file)?.0)
                }
                #[cfg(target_os = "macos")]
                {
                    // XNU returns `EBADF` for `fchmod` on `O_EVTONLY` descriptors; verify `self/name`'s
                    // `(dev, ino)` and write custody via `fstatat(AT_SYMLINK_NOFOLLOW)`, then restore
                    // `u+rwx` through the held parent fd via `fchmodat(AT_SYMLINK_NOFOLLOW)` before reopen.
                    let st = at::fstatat_no_follow(&self.0, name)?;
                    require_dir_identity(&st, expected_dev, expected_ino, expected_mnt_id, "changed before its mode could be restored")?;
                    require_write_custody(&st, euid, "directory lacks write custody")?;
                    let restored = (st.mode & 0o7777) | 0o700;
                    at::fchmodat_no_follow(&self.0, name, restored)?;
                    let file = open_child(&self.0, name, libc::O_RDONLY | libc::O_DIRECTORY)?;
                    Ok(verify_opened(file)?.0)
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                {
                    Err(err)
                }
            }
            Err(err) => Err(err),
        }
    }

    /// List all direct child names (excluding `.` and `..`) from this readable directory descriptor.
    pub fn list_names(&self) -> io::Result<Vec<std::ffi::OsString>> {
        at::readdir_names(&self.0)
    }

    /// `unlinkat(2)` one plain child (`AT_REMOVEDIR` when `is_dir`, else `0`), never following a symlink.
    pub fn unlink_child(&self, name: &std::ffi::OsStr, is_dir: bool) -> io::Result<()> {
        at::unlinkat_flags(&self.0, name, if is_dir { libc::AT_REMOVEDIR } else { 0 })
    }

    /// Reopen an evicted parent directory via `openat(self, "..")` and refuse unless `(dev, ino, mnt_id)` matches.
    pub fn open_parent_verified(&self, expected_dev: u64, expected_ino: u64, expected_mnt_id: Option<u64>) -> io::Result<Self> {
        let parent = at::open_dotdot(&self.0)?;
        require_dir_identity(&at::fstat(&parent)?, expected_dev, expected_ino, expected_mnt_id, "directory moved during traversal")?;
        Ok(Self(parent))
    }
}
