//! *at(2) operations on one component beneath a held directory descriptor: openat, unlinkat,
//! linkat, renameat, renameat2's exchange and fchown. Callers hold the directory open and own ancestor
//! stability; every name is a single component and is never followed.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;

#[cfg(target_os = "linux")]
const RENAME_EXCHANGE: libc::c_uint = 2;

/// Strictly one plain entry name beneath a directory: non-empty, not `.` or `..`, no `/`, no NUL.
fn c_component(name: &OsStr) -> io::Result<CString> {
    let raw = name.as_bytes();
    if raw.is_empty() || raw == b"." || raw == b".." || raw.contains(&b'/') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    CString::new(raw).map_err(|_| io::ErrorKind::InvalidInput.into())
}

/// Metadata returned by `statx(2)` / `fstat(2)` / `fstatat(2, AT_SYMLINK_NOFOLLOW)` on a pinned descriptor.
#[derive(Clone, Copy, Debug)]
pub struct EntryStat {
    pub dev: u64,
    pub ino: u64,
    pub mode: u32,
    pub uid: u32,
    pub size: u64,
    pub blocks: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
    /// Linux mount ID from `statx(STATX_MNT_ID)` when available; distinguishes same-device bind mounts.
    pub mnt_id: Option<u64>,
    /// Status-change time in ns since the epoch, when the kernel reported it.
    pub ctime_ns: Option<i128>,
}

#[allow(clippy::useless_conversion)]
fn mode_u32(mode: libc::mode_t) -> u32 {
    u32::from(mode)
}

impl EntryStat {
    #[allow(clippy::unnecessary_cast)]
    fn from_libc(st: &libc::stat) -> Self {
        #[cfg(target_os = "macos")]
        let dev = u64::from(st.st_dev as u32);
        #[cfg(not(target_os = "macos"))]
        let dev = st.st_dev as u64;
        Self {
            dev,
            ino: st.st_ino as u64,
            mode: mode_u32(st.st_mode),
            uid: st.st_uid,
            size: u64::try_from(st.st_size).unwrap_or(0),
            blocks: u64::try_from(st.st_blocks).unwrap_or(0),
            mtime: st.st_mtime,
            mtime_nsec: st.st_mtime_nsec,
            mnt_id: None,
            ctime_ns: Some(i128::from(st.st_ctime) * 1_000_000_000 + i128::from(st.st_ctime_nsec)),
        }
    }

    #[cfg(target_os = "linux")]
    fn from_statx(stx: &libc::statx) -> Self {
        Self {
            dev: libc::makedev(stx.stx_dev_major, stx.stx_dev_minor),
            ino: stx.stx_ino,
            mode: u32::from(stx.stx_mode),
            uid: stx.stx_uid,
            size: stx.stx_size,
            blocks: if (stx.stx_mask & libc::STATX_BLOCKS) != 0 { stx.stx_blocks } else { 0 },
            mtime: stx.stx_mtime.tv_sec,
            mtime_nsec: i64::from(stx.stx_mtime.tv_nsec),
            mnt_id: ((stx.stx_mask & libc::STATX_MNT_ID) != 0).then_some(stx.stx_mnt_id),
            ctime_ns: ((stx.stx_mask & libc::STATX_CTIME) != 0)
                .then(|| i128::from(stx.stx_ctime.tv_sec) * 1_000_000_000 + i128::from(stx.stx_ctime.tv_nsec)),
        }
    }

    pub fn dev(&self) -> u64 {
        self.dev
    }

    pub fn mnt_id(&self) -> Option<u64> {
        self.mnt_id
    }

    /// Status-change time in ns since the epoch; None when the kernel did not report it.
    pub fn ctime_ns(&self) -> Option<i128> {
        self.ctime_ns
    }

    /// True iff both `(dev, mnt_id)` pairs name the same mount.
    /// On Linux, fails closed whenever `mnt_id` is `None` on either side so a missing
    /// `STATX_MNT_ID` can never silently bypass same-device bind-mount detection.
    pub fn same_mount(dev_a: u64, mnt_a: Option<u64>, dev_b: u64, mnt_b: Option<u64>) -> bool {
        #[cfg(target_os = "linux")]
        {
            dev_a == dev_b && matches!((mnt_a, mnt_b), (Some(a), Some(b)) if a == b)
        }
        #[cfg(not(target_os = "linux"))]
        {
            dev_a == dev_b && mnt_a.zip(mnt_b).is_none_or(|(a, b)| a == b)
        }
    }

    /// True iff `self` shares `(expected_dev, expected_mnt_id)` (fail-closed on `None` on Linux).
    pub fn matches_mount(&self, expected_dev: u64, expected_mnt_id: Option<u64>) -> bool {
        Self::same_mount(self.dev, self.mnt_id, expected_dev, expected_mnt_id)
    }

    /// True iff `self` is a directory owned by `expected_uid` and not world-writable (`mode & 0o002 == 0`).
    pub fn has_write_custody(&self, expected_uid: u32) -> bool {
        self.is_dir() && self.uid == expected_uid && (self.mode & 0o002) == 0
    }

    pub fn is_dir(&self) -> bool {
        (self.mode & mode_u32(libc::S_IFMT)) == mode_u32(libc::S_IFDIR)
    }

    #[allow(clippy::unnecessary_cast)]
    pub fn kind(&self) -> &'static str {
        const IFMT: u32 = libc::S_IFMT as u32;
        const IFLNK: u32 = libc::S_IFLNK as u32;
        const IFDIR: u32 = libc::S_IFDIR as u32;
        const IFREG: u32 = libc::S_IFREG as u32;
        const IFIFO: u32 = libc::S_IFIFO as u32;
        const IFSOCK: u32 = libc::S_IFSOCK as u32;
        const IFCHR: u32 = libc::S_IFCHR as u32;
        const IFBLK: u32 = libc::S_IFBLK as u32;
        match self.mode & IFMT {
            IFLNK => "symlink",
            IFDIR => "directory",
            IFREG => "regular file",
            IFIFO => "fifo",
            IFSOCK => "socket",
            IFCHR | IFBLK => "device",
            _ => "unknown",
        }
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)] // reason: statx(2) atomically reads basic stats and STATX_MNT_ID without following symlinks
fn try_statx(dirfd: libc::c_int, path: *const libc::c_char, flags: libc::c_int) -> io::Result<Option<EntryStat>> {
    const REQUIRED: libc::c_uint = libc::STATX_TYPE
        | libc::STATX_MODE
        | libc::STATX_UID
        | libc::STATX_INO
        | libc::STATX_SIZE
        | libc::STATX_MTIME;
    // SAFETY: libc::statx is plain old data; zeroed is valid before statx initializes it.
    let mut stx: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: caller guarantees dirfd is live and path is a valid NUL-terminated C string.
    let rc = unsafe {
        libc::statx(
            dirfd,
            path,
            flags | libc::AT_NO_AUTOMOUNT,
            libc::STATX_BASIC_STATS | libc::STATX_MNT_ID,
            &mut stx,
        )
    };
    if rc == 0 {
        return Ok(((stx.stx_mask & REQUIRED) == REQUIRED).then(|| EntryStat::from_statx(&stx)));
    }
    let err = io::Error::last_os_error();
    if matches!(err.raw_os_error(), Some(libc::ENOSYS | libc::EPERM | libc::EINVAL)) {
        return Ok(None);
    }
    Err(err)
}

/// openat(2) of one component beneath a held directory, never following it; `mode` applies only
/// with `O_CREAT`, which every caller passes exactly then.
#[allow(unsafe_code)] // reason: openat has no std wrapper; one component, the descriptor owned at once
pub(crate) fn openat(dir: &File, name: &OsStr, flags: libc::c_int, mode: u32) -> io::Result<File> {
    let c = c_component(name)?;
    // SAFETY: dir owns a live descriptor, c is one NUL-terminated component, and O_CREAT is the
    // only flag that consumes the mode argument — every caller passes it exactly then.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful openat returned a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// unlinkat(2) of one component beneath a held directory.
#[allow(unsafe_code)] // reason: unlinkat has no std wrapper; one component beneath a held descriptor
pub(crate) fn unlinkat(dir: &File, name: &OsStr) -> io::Result<()> {
    let c = c_component(name)?;
    // SAFETY: dir owns a live descriptor and c is one NUL-terminated component.
    let rc = unsafe { libc::unlinkat(dir.as_raw_fd(), c.as_ptr(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// linkat(2) without following (both names single components beneath held descriptors).
#[allow(unsafe_code)] // reason: linkat has no std wrapper; two components beneath held descriptors
pub(crate) fn linkat(from_dir: &File, from: &OsStr, to_dir: &File, to: &OsStr) -> io::Result<()> {
    let a = c_component(from)?;
    let b = c_component(to)?;
    // SAFETY: both descriptors are live and both names are single NUL-terminated components.
    let rc = unsafe {
        libc::linkat(
            from_dir.as_raw_fd(),
            a.as_ptr(),
            to_dir.as_raw_fd(),
            b.as_ptr(),
            0,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// renameat(dfd, from, dfd, to): `from` replaces `to` in one directory; a link named `to` is itself replaced.
#[allow(unsafe_code)] // reason: renameat has no std wrapper; two components beneath one held descriptor
pub(crate) fn renameat(dir: &File, from: &OsStr, to: &OsStr) -> io::Result<()> {
    let (a, b) = (c_component(from)?, c_component(to)?);
    // SAFETY: dir owns a live descriptor and both names are single NUL-terminated components.
    let rc = unsafe { libc::renameat(dir.as_raw_fd(), a.as_ptr(), dir.as_raw_fd(), b.as_ptr()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// mkdirat(2) of one plain component beneath a held directory (never follows a final symlink).
#[allow(unsafe_code)] // reason: mkdirat has no std wrapper; pins creation to held dir fd without /proc/self/fd
pub(crate) fn mkdirat(dir: &File, name: &OsStr, mode: u32) -> io::Result<()> {
    let c = c_component(name)?;
    // SAFETY: dir owns a live descriptor and c is one NUL-terminated component.
    let rc = unsafe { libc::mkdirat(dir.as_raw_fd(), c.as_ptr(), (mode & 0o7777) as libc::mode_t) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Move one plain name from one held directory to another, never replacing an entry at the target:
/// `renameat2(RENAME_NOREPLACE)` on Linux, `renameatx_np(RENAME_EXCL)` on macOS. A taken target is `AlreadyExists`.
#[allow(unsafe_code)] // reason: a rename that refuses an existing target has no std wrapper
pub(crate) fn rename_noreplace(from_dir: &File, from: &OsStr, to_dir: &File, to: &OsStr) -> io::Result<()> {
    let x = c_component(from)?;
    let y = c_component(to)?;
    #[cfg(target_os = "linux")]
    // SAFETY: both descriptors are live and both names are single NUL-terminated components; the flag is the kernel's
    // RENAME_NOREPLACE.
    let rc = unsafe {
        libc::syscall(libc::SYS_renameat2, from_dir.as_raw_fd(), x.as_ptr(), to_dir.as_raw_fd(), y.as_ptr(), libc::RENAME_NOREPLACE)
    };
    #[cfg(target_os = "macos")]
    // SAFETY: both descriptors are live and both names are single NUL-terminated components; RENAME_EXCL refuses an
    // existing target.
    let rc = unsafe { libc::renameatx_np(from_dir.as_raw_fd(), x.as_ptr(), to_dir.as_raw_fd(), y.as_ptr(), libc::RENAME_EXCL) };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (from_dir, x, to_dir, y);
        return Err(io::Error::from_raw_os_error(libc::ENOSYS));
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Atomically exchange two plain names in one directory: `renameat2(RENAME_EXCHANGE)` on Linux,
/// `renameatx_np(RENAME_SWAP)` on macOS.
#[allow(unsafe_code)] // reason: atomic directory-entry exchange has no std wrapper
pub(crate) fn exchange(dir: &File, a: &OsStr, b: &OsStr) -> io::Result<()> {
    let x = c_component(a)?;
    let y = c_component(b)?;
    #[cfg(target_os = "linux")]
    // SAFETY: dir owns a live descriptor and both names are single NUL-terminated components; the
    // flag is the kernel's RENAME_EXCHANGE, valid for two names in one directory.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            dir.as_raw_fd(),
            x.as_ptr(),
            dir.as_raw_fd(),
            y.as_ptr(),
            RENAME_EXCHANGE,
        )
    };
    #[cfg(target_os = "macos")]
    // SAFETY: dir owns a live descriptor and both names are single NUL-terminated components;
    // RENAME_SWAP atomically exchanges two directory entries in one directory.
    let rc = unsafe {
        libc::renameatx_np(
            dir.as_raw_fd(),
            x.as_ptr(),
            dir.as_raw_fd(),
            y.as_ptr(),
            libc::RENAME_SWAP,
        )
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (dir, x, y);
        return Err(io::Error::from_raw_os_error(libc::ENOSYS));
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// fchown(2) an open file to an owner (uid/gid from the file being replaced, never a literal).
#[allow(unsafe_code)] // reason: fchown has no std wrapper; uid/gid come from the checked file's own stat
pub(crate) fn fchown(file: &File, uid: u32, gid: u32) -> io::Result<()> {
    // SAFETY: file owns a live descriptor; uid and gid are the displaced file's own owner.
    let rc = unsafe { libc::fchown(file.as_raw_fd(), uid, gid) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Stat an already-open descriptor (works on regular/dir and `O_PATH` fds), populating `mnt_id` via `statx` on Linux.
#[allow(unsafe_code)] // reason: fstat/statx returns full EntryStat + STATX_MNT_ID without re-opening or following paths
pub(crate) fn fstat(file: &File) -> io::Result<EntryStat> {
    #[cfg(target_os = "linux")]
    if let Some(st) = try_statx(
        file.as_raw_fd(),
        c"".as_ptr(),
        libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
    )? {
        return Ok(st);
    }
    // SAFETY: libc::stat is plain old data; zeroed is valid before fstat initializes it.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: file owns a live descriptor and st is a valid exclusively borrowed stat buffer.
    let rc = unsafe { libc::fstat(file.as_raw_fd(), &mut st) };
    if rc == 0 {
        Ok(EntryStat::from_libc(&st))
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Stat one plain component beneath a held directory, never following a symlink, populating `mnt_id` via `statx` on Linux.
#[allow(unsafe_code)] // reason: fstatat/statx(AT_SYMLINK_NOFOLLOW) has no std wrapper; pins stat to dir fd
pub(crate) fn fstatat_no_follow(dir: &File, name: &OsStr) -> io::Result<EntryStat> {
    let c = c_component(name)?;
    #[cfg(target_os = "linux")]
    if let Some(st) = try_statx(dir.as_raw_fd(), c.as_ptr(), libc::AT_SYMLINK_NOFOLLOW)? {
        return Ok(st);
    }
    // SAFETY: libc::stat is plain old data; zeroed is valid before fstatat initializes it.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: dir owns a live descriptor, c is one NUL-terminated component, st is exclusively borrowed.
    let rc = unsafe { libc::fstatat(dir.as_raw_fd(), c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc == 0 {
        Ok(EntryStat::from_libc(&st))
    } else {
        Err(io::Error::last_os_error())
    }
}

/// unlinkat(2) of one plain component beneath a held directory with explicit flags (`0` or `AT_REMOVEDIR`).
#[allow(unsafe_code)] // reason: unlinkat(AT_REMOVEDIR) has no std wrapper; one component beneath a held fd
pub(crate) fn unlinkat_flags(dir: &File, name: &OsStr, flags: libc::c_int) -> io::Result<()> {
    let c = c_component(name)?;
    // SAFETY: dir owns a live descriptor and c is one NUL-terminated component.
    let rc = unsafe { libc::unlinkat(dir.as_raw_fd(), c.as_ptr(), flags) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// fchmod(2) on an open descriptor (never follows a symlink).
#[allow(unsafe_code)] // reason: fchmod has no std wrapper on directory fds; avoids path-based chmod races
pub(crate) fn fchmod(file: &File, mode: u32) -> io::Result<()> {
    // SAFETY: file owns a live descriptor; mode is masked to permission + special bits.
    let rc = unsafe { libc::fchmod(file.as_raw_fd(), (mode & 0o7777) as libc::mode_t) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// fchmodat(2) with `AT_SYMLINK_NOFOLLOW` on one plain component beneath a held directory (macOS/BSD).
#[cfg(target_os = "macos")]
#[allow(unsafe_code)] // reason: fchmodat(AT_SYMLINK_NOFOLLOW) has no std wrapper; restores child dir mode via held parent fd where XNU rejects fchmod on O_EVTONLY
pub(crate) fn fchmodat_no_follow(dir: &File, name: &OsStr, mode: u32) -> io::Result<()> {
    let c = c_component(name)?;
    // SAFETY: dir owns a live descriptor, c is one NUL-terminated component, and mode is masked to permission + special bits.
    let rc = unsafe {
        libc::fchmodat(
            dir.as_raw_fd(),
            c.as_ptr(),
            (mode & 0o7777) as libc::mode_t,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// openat(dir, "..", O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC); callers MUST verify `(dev, ino, mnt_id)`!
#[allow(unsafe_code)] // reason: bounded-fd traversal reopens an evicted parent via its child fd, then checks (dev, ino, mnt_id)
pub(crate) fn open_dotdot(dir: &File) -> io::Result<File> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: dir owns a live descriptor; c".." is a static NUL-terminated string; no O_CREAT mode needed.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c"..".as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful openat returned a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// openat(dir, "..", ...) for custody walks without needing directory read permission:
/// `O_PATH` on Linux; `O_RDONLY` on macOS (XNU rejects `O_EVTONLY` descriptors used as `dirfd`).
#[allow(unsafe_code)] // reason: custody verification walks evicted ancestors without needing directory read bits
pub(crate) fn open_dotdot_path(dir: &File) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    let flags = libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: dir owns a live descriptor; c".." is a static NUL-terminated string; no O_CREAT mode needed.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c"..".as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful openat returned a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Stat the live parent directory (`".."`) of an open dir fd without allocating an fd, populating `mnt_id` via `statx`.
#[allow(unsafe_code)] // reason: fstatat/statx("..") has no std wrapper; checks live parent custody before mutation
pub(crate) fn fstatat_dotdot(dir: &File) -> io::Result<EntryStat> {
    #[cfg(target_os = "linux")]
    if let Some(st) = try_statx(dir.as_raw_fd(), c"..".as_ptr(), libc::AT_SYMLINK_NOFOLLOW)? {
        return Ok(st);
    }
    // SAFETY: libc::stat is plain old data; zeroed is valid before fstatat initializes it.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: dir owns a live descriptor, c".." is a static NUL-terminated string, st is exclusively borrowed.
    let rc = unsafe { libc::fstatat(dir.as_raw_fd(), c"..".as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc == 0 {
        Ok(EntryStat::from_libc(&st))
    } else {
        Err(io::Error::last_os_error())
    }
}

#[allow(unsafe_code)] // reason: thread-local errno pointer distinguishes readdir EOF from I/O error
fn errno_ptr() -> *mut libc::c_int {
    #[cfg(target_os = "linux")]
    // SAFETY: __errno_location always returns a valid thread-local errno pointer on Linux.
    unsafe {
        libc::__errno_location()
    }
    #[cfg(target_os = "macos")]
    // SAFETY: __error always returns a valid thread-local errno pointer on macOS.
    unsafe {
        libc::__error()
    }
}

struct DirStream(*mut libc::DIR);

impl Drop for DirStream {
    #[allow(unsafe_code)] // reason: RAII cleanup for fdopendir DIR* handle
    fn drop(&mut self) {
        // SAFETY: self.0 was returned by fdopendir and is closed exactly once on drop.
        unsafe { libc::closedir(self.0) };
    }
}

#[allow(unsafe_code)] // reason: open a DIR* stream from an open directory descriptor with CLOEXEC
fn open_dir_stream(dir: &File, reopen_opath: bool) -> io::Result<DirStream> {
    #[cfg(target_os = "linux")]
    if reopen_opath {
        let path = CString::new(format!("/proc/self/fd/{}", dir.as_raw_fd()))
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: path is NUL-terminated; O_RDONLY | O_DIRECTORY | O_CLOEXEC reopens O_PATH or O_RDONLY
        // directory descriptors as an independent readable open file description.
        let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        if fd >= 0 {
            // SAFETY: fd is exclusively owned here; fdopendir takes ownership on success.
            let raw = unsafe { libc::fdopendir(fd) };
            if raw.is_null() {
                let err = io::Error::last_os_error();
                // SAFETY: fdopendir failed, so fd is still owned by us.
                unsafe { libc::close(fd) };
                return Err(err);
            }
            return Ok(DirStream(raw));
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ENOENT) {
            return Err(err);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = reopen_opath;

    // SAFETY: dir owns a live descriptor; F_DUPFD_CLOEXEC duplicates it atomically with FD_CLOEXEC.
    let dup_fd = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: dup_fd is a freshly duplicated open descriptor exclusively owned here; fdopendir takes ownership on success.
    let raw = unsafe { libc::fdopendir(dup_fd) };
    if raw.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: fdopendir failed, so dup_fd is still owned by us and must be closed.
        unsafe { libc::close(dup_fd) };
        return Err(err);
    }
    let stream = DirStream(raw);
    // SAFETY: stream.0 is a live DIR* handle; rewinddir resets the shared directory offset to the start.
    unsafe { libc::rewinddir(stream.0) };
    Ok(stream)
}

/// File type for an entry returned by [`HeldDirectory::read_dir`](super::HeldDirectory::read_dir).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HeldFileType(u8);

impl HeldFileType {
    #[allow(clippy::unnecessary_cast)]
    fn from_mode(mode: u32) -> Self {
        const IFMT: u32 = libc::S_IFMT as u32;
        const IFDIR: u32 = libc::S_IFDIR as u32;
        const IFREG: u32 = libc::S_IFREG as u32;
        const IFLNK: u32 = libc::S_IFLNK as u32;
        const IFIFO: u32 = libc::S_IFIFO as u32;
        const IFSOCK: u32 = libc::S_IFSOCK as u32;
        const IFCHR: u32 = libc::S_IFCHR as u32;
        const IFBLK: u32 = libc::S_IFBLK as u32;
        let dt = match mode & IFMT {
            IFDIR => libc::DT_DIR,
            IFREG => libc::DT_REG,
            IFLNK => libc::DT_LNK,
            IFIFO => libc::DT_FIFO,
            IFSOCK => libc::DT_SOCK,
            IFCHR => libc::DT_CHR,
            IFBLK => libc::DT_BLK,
            _ => libc::DT_UNKNOWN,
        };
        Self(dt)
    }

    pub fn is_dir(&self) -> bool {
        self.0 == libc::DT_DIR
    }

    pub fn is_file(&self) -> bool {
        self.0 == libc::DT_REG
    }

    pub fn is_symlink(&self) -> bool {
        self.0 == libc::DT_LNK
    }
}

/// One directory entry yielded by [`HeldReadDir`], carrying its plain filename and file type.
#[derive(Debug)]
pub struct HeldDirEntry {
    name: OsString,
    file_type: Result<HeldFileType, i32>,
}

impl HeldDirEntry {
    pub fn file_name(&self) -> OsString {
        self.name.clone()
    }

    pub fn file_type(&self) -> io::Result<HeldFileType> {
        self.file_type.map_err(io::Error::from_raw_os_error)
    }
}

/// Iterator over entries in a [`HeldDirectory`](super::HeldDirectory), backed by `fdopendir`/`readdir`
/// with an RAII `closedir` drop guard and zero `/proc` dependency on macOS.
pub struct HeldReadDir {
    stream: DirStream,
    done: bool,
}

pub(crate) fn read_dir(dir: &File) -> io::Result<HeldReadDir> {
    Ok(HeldReadDir {
        stream: open_dir_stream(dir, true)?,
        done: false,
    })
}

impl Iterator for HeldReadDir {
    type Item = io::Result<HeldDirEntry>;

    #[allow(unsafe_code)] // reason: readdir(3) iterates directory entries on the held DIR* stream
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        loop {
            let errp = errno_ptr();
            // SAFETY: errp is this thread's errno pointer; clearing distinguishes EOF from error.
            unsafe { *errp = 0 };
            // SAFETY: self.stream.0 is a live DIR* handle owned exclusively by self.
            let ent = unsafe { libc::readdir(self.stream.0) };
            if ent.is_null() {
                // SAFETY: errp is this thread's errno pointer.
                let errno = unsafe { *errp };
                self.done = true;
                if errno != 0 {
                    return Some(Err(io::Error::from_raw_os_error(errno)));
                }
                return None;
            }
            // SAFETY: non-null ent points to a valid dirent whose d_name is NUL-terminated until next readdir/closedir.
            let name_ptr = unsafe { (*ent).d_name.as_ptr() };
            // SAFETY: name_ptr is a valid NUL-terminated string within the dirent buffer.
            let bytes = unsafe { CStr::from_ptr(name_ptr).to_bytes() };
            if bytes == b"." || bytes == b".." {
                continue;
            }
            // SAFETY: ent is a valid dirent pointer.
            let d_type = unsafe { (*ent).d_type };
            let file_type = if d_type != libc::DT_UNKNOWN {
                Ok(HeldFileType(d_type))
            } else {
                // SAFETY: self.stream.0 is a live DIR* handle; dirfd returns its underlying fd.
                let dfd = unsafe { libc::dirfd(self.stream.0) };
                // SAFETY: libc::stat is plain old data; zeroed is valid before fstatat initializes it.
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                // SAFETY: dfd is live, name_ptr is NUL-terminated, st is exclusively borrowed.
                let rc = unsafe { libc::fstatat(dfd, name_ptr, &mut st, libc::AT_SYMLINK_NOFOLLOW) };
                if rc == 0 {
                    Ok(HeldFileType::from_mode(mode_u32(st.st_mode)))
                } else {
                    Err(io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO))
                }
            };
            return Some(Ok(HeldDirEntry {
                name: OsStr::from_bytes(bytes).to_os_string(),
                file_type,
            }));
        }
    }
}

/// Read all entry names (excluding `.` and `..`) directly from an open directory descriptor (`O_RDONLY | O_DIRECTORY`).
#[allow(unsafe_code)] // reason: fdopendir/readdir has no std wrapper; pins listing to the held dir fd
pub(crate) fn readdir_names(dir: &File) -> io::Result<Vec<OsString>> {
    let stream = open_dir_stream(dir, false)?;
    let mut names = Vec::new();
    let errp = errno_ptr();
    loop {
        // SAFETY: errp is this thread's errno pointer; clearing distinguishes EOF from error.
        unsafe { *errp = 0 };
        // SAFETY: stream.0 is a live DIR* handle owned exclusively by this function.
        let ent = unsafe { libc::readdir(stream.0) };
        if ent.is_null() {
            // SAFETY: errp is this thread's errno pointer.
            let errno = unsafe { *errp };
            if errno != 0 {
                return Err(io::Error::from_raw_os_error(errno));
            }
            break;
        }
        // SAFETY: non-null ent points to a valid dirent whose d_name is NUL-terminated until next readdir/closedir.
        let bytes = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()).to_bytes() };
        if bytes != b"." && bytes != b".." {
            names.push(OsStr::from_bytes(bytes).to_os_string());
        }
    }
    Ok(names)
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use crate::crypto::{hex_encode, random_bytes};
    use std::fs::{self, OpenOptions};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::PathBuf;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let suffix = hex_encode(&random_bytes::<16>().unwrap());
            let dir = std::env::temp_dir().join(format!("fleet-infra-w3-at-{suffix}"));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn at_wrappers_reject_traversal_absolute_and_non_plain_names() {
        let scratch = Scratch::new();
        let outside = scratch.0.join("outside");
        let sub = scratch.0.join("sub");
        fs::write(&outside, b"keep").unwrap();
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("inside"), b"in").unwrap();
        fs::write(sub.join("other"), b"ot").unwrap();
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&sub)
            .unwrap();
        let bad_names = [
            OsStr::new(""),
            OsStr::new("."),
            OsStr::new(".."),
            OsStr::new("../outside"),
            OsStr::new("a/b"),
            outside.as_os_str(),
        ];
        for bad in bad_names {
            assert_eq!(
                openat(&dir, bad, libc::O_RDONLY, 0).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "openat {bad:?}"
            );
            assert_eq!(
                unlinkat(&dir, bad).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "unlinkat {bad:?}"
            );
            assert_eq!(
                linkat(&dir, OsStr::new("inside"), &dir, bad).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "linkat dst {bad:?}"
            );
            assert_eq!(
                linkat(&dir, bad, &dir, OsStr::new("link_dst")).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "linkat src {bad:?}"
            );
            assert_eq!(
                renameat(&dir, OsStr::new("inside"), bad).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "renameat dst {bad:?}"
            );
            assert_eq!(
                renameat(&dir, bad, OsStr::new("inside")).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "renameat src {bad:?}"
            );
            assert_eq!(
                exchange(&dir, OsStr::new("inside"), bad).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "exchange rhs {bad:?}"
            );
            assert_eq!(
                exchange(&dir, bad, OsStr::new("other")).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "exchange lhs {bad:?}"
            );
        }
        assert_eq!(fs::read(&outside).unwrap(), b"keep");
        assert_eq!(fs::read(sub.join("inside")).unwrap(), b"in");
    }

    #[test]
    fn mkdirat_and_exchange_operate_strictly_beneath_held_dir() {
        let scratch = Scratch::new();
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&scratch.0)
            .unwrap();
        mkdirat(&dir, OsStr::new("child"), 0o755).unwrap();
        assert!(scratch.0.join("child").is_dir());
        assert_eq!(
            mkdirat(&dir, OsStr::new("child"), 0o755).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        for bad in [OsStr::new(""), OsStr::new("."), OsStr::new(".."), OsStr::new("a/b")] {
            assert_eq!(
                mkdirat(&dir, bad, 0o755).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }

        fs::write(scratch.0.join("left"), b"L").unwrap();
        fs::write(scratch.0.join("right"), b"R").unwrap();
        exchange(&dir, OsStr::new("left"), OsStr::new("right")).unwrap();
        assert_eq!(fs::read(scratch.0.join("left")).unwrap(), b"R");
        assert_eq!(fs::read(scratch.0.join("right")).unwrap(), b"L");
    }
}
