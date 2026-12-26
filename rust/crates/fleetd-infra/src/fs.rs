//! Linux file locks and durable replacement. Callers own authorization and must
//! keep the path's parent and ancestors stable for the operation. The final
//! lock path is opened without following a symlink, and a replacement's last
//! component is replaced, never followed; its parent is the directory it names.

use crate::crypto::{hex_encode, random_bytes};
use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

mod at;
pub use at::{EntryStat, HeldDirEntry, HeldFileType, HeldReadDir};
pub mod chain;
pub mod configwrite;
mod walk;
pub use walk::DirStack;

#[derive(Debug)]
#[must_use = "dropping the guard releases the lock"]
pub struct LockGuard {
    _file: File,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = self._file.unlock();
    }
}

impl LockGuard {
    /// Acquire or return `WouldBlock`. Creates a missing lock file with mode 0600
    /// subject to umask, never truncates it, and does not create parents.
    /// `WouldBlock` also covers a lock file its holder unlinked or replaced
    /// after this call opened it: that inode no longer guards the path.
    pub fn try_exclusive(path: &Path) -> io::Result<Self> {
        Self::try_lock_with(path, true)
    }

    pub fn try_existing(path: &Path) -> io::Result<Self> {
        Self::try_lock_with(path, false)
    }

    fn try_lock_with(path: &Path, create: bool) -> io::Result<Self> {
        let file = open_lock_file_with_create(path, create)?;
        try_lock(&file)?;
        Self { _file: file }.if_named(path)?.ok_or_else(lock_replaced)
    }

    /// Metadata for the locked inode itself, not a path that might have been renamed.
    pub fn metadata(&self) -> io::Result<fs::Metadata> {
        self._file.metadata()
    }

    /// Whether `path` still names the inode this guard holds (a name moved or replaced since the lock is `false`).
    pub fn names(&self, path: &Path) -> io::Result<bool> {
        names_inode(path, &self._file)
    }

    /// Take ownership immediately after a successful lock. Any failed name
    /// check, including a metadata error, drops the guard and unlocks it.
    fn if_named(self, path: &Path) -> io::Result<Option<Self>> {
        Ok(names_inode(path, &self._file)?.then_some(self))
    }

    /// Like `try_exclusive`, retrying contention every `poll` until a monotonic
    /// deadline. Each retry is one flock(2) call; a zero `poll` is `InvalidInput`.
    pub fn exclusive_until(path: &Path, deadline: Instant, poll: Duration) -> io::Result<Self> {
        wait_lock(path, open_lock_file, deadline, poll)
    }

    /// Lock the existing directory inode itself, not a file inside it.
    pub fn dir_until(path: &Path, deadline: Instant, poll: Duration) -> io::Result<Self> {
        wait_lock(path, open_directory, deadline, poll)
    }

    /// Verify that the directory we fenced is the same directory a caller will use for its held I/O.
    pub fn matches_directory(&self, directory: &HeldDirectory) -> io::Result<bool> {
        let locked = self._file.metadata()?;
        let held = directory.metadata()?;
        Ok(locked.is_dir() && (locked.dev(), locked.ino()) == (held.dev(), held.ino()))
    }
}

/// Exclusive flock(2) lock that a child spawned through [`InheritedLock::spawn_holding`] keeps held until the last
/// descriptor for its open file description closes: once lent so, dropping this guard never explicitly unlocks a
/// description that child may still hold. A guard that lent it to no child unlocks on drop as [`LockGuard`] does: a
/// sibling thread's fork(2) duplicates every descriptor until its child reaches exec, so a guard that only closed
/// would leave its lock held by a process that never asked for it.
#[derive(Debug)]
#[must_use = "keep the guard alive while the parent needs the lock"]
pub struct InheritedLock(File, std::sync::atomic::AtomicBool);

impl Drop for InheritedLock {
    fn drop(&mut self) {
        if !*self.1.get_mut() {
            let _ = self.0.unlock();
        }
    }
}

impl InheritedLock {
    /// Acquire with the same file and contention rules as [`LockGuard::try_exclusive`]. A lock file its holder
    /// unlinked or replaced while this call took it is [`lock_replaced`]'s `WouldBlock`, told apart from contention.
    pub fn try_exclusive(path: &Path) -> io::Result<Self> {
        let file = open_lock_file(path)?;
        try_lock(&file)?;
        let lock = Self(file, std::sync::atomic::AtomicBool::new(false));
        if !names_inode(path, &lock.0)? {
            return Err(lock_replaced());
        }
        Ok(lock)
    }

    /// Spawn a child with a descriptor for this same open file description. It
    /// survives exec and is inherited by descendants unless they close it or
    /// set close-on-exec. Use only for commands whose entire write lifetime
    /// should fence other lock holders.
    ///
    /// Consumes the command: the parent copy of its duplicate closes before
    /// this returns, including on spawn failure. The guard's own descriptor
    /// stays close-on-exec, as does the duplicate in the parent.
    #[allow(unsafe_code)]
    pub fn spawn_holding(&self, mut cmd: Command) -> io::Result<Child> {
        // From here a child may hold the description: the guard's drop leaves it locked.
        self.1.store(true, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: self keeps the source fd open. Duplicate above stdio, with
        // close-on-exec set atomically so other spawns cannot inherit it past exec.
        let fd = unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fcntl returned a new descriptor owned only here.
        let inherited = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: the closure owns the descriptor and runs only in the forked
        // child. fcntl is async-signal-safe; reporting errno needs no allocation.
        unsafe {
            cmd.pre_exec(move || {
                crate::nofile::restore_current_process_after_fork();
                if libc::fcntl(inherited.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn()
    }
}

fn bad_input(msg: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn parent_dir(path: &Path) -> &Path {
    path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."))
}

fn is_plain_name(raw: &[u8]) -> bool {
    !raw.is_empty() && raw != b"." && raw != b".." && !raw.contains(&b'/') && !raw.contains(&0)
}

fn require_dir_identity(st: &EntryStat, dev: u64, ino: u64, mnt: Option<u64>, msg: &str) -> io::Result<()> {
    if !st.is_dir() || !st.matches_mount(dev, mnt) || st.ino != ino {
        return Err(io::Error::other(msg));
    }
    Ok(())
}

fn require_write_custody(st: &EntryStat, uid: u32, msg: &str) -> io::Result<()> {
    if !st.has_write_custody(uid) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, msg));
    }
    Ok(())
}

fn require_dir_mount(st: &EntryStat, dev: u64, mnt: Option<u64>, write_uid: Option<u32>, mount_msg: &str, custody_msg: &str) -> io::Result<()> {
    if !st.is_dir() || !st.matches_mount(dev, mnt) {
        return Err(bad_input(mount_msg));
    }
    if let Some(uid) = write_uid {
        require_write_custody(st, uid, custody_msg)?;
    }
    Ok(())
}

/// The kernel's lock table.
pub const LOCK_TABLE: &str = "/proc/locks";

/// The reads of the lock table one answer joins.
const LOCK_TABLE_READS: usize = 3;

/// The lock table at `path`, read [`LOCK_TABLE_READS`] times. The kernel hands it out a page at a time and finds its place
/// again by counting rows, so a lock any process lets go between two pages hides a row that stands (measured: 1 read in
/// 25000 beside three busy lockers). One read that lacks a lock is no proof nobody holds it. A row's number counts within
/// its own read alone: who matches rows by it asks each read, everyone else asks [`lock_table`].
pub fn lock_table_reads(path: &Path) -> io::Result<Vec<String>> {
    (0..LOCK_TABLE_READS)
        .map(|_| String::from_utf8(read_regular(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)))
        .collect()
}

/// Every row any of [`lock_table_reads`] shows, each once: a lock let go in between still stands here, never the reverse.
pub fn lock_table(path: &Path) -> io::Result<String> {
    let reads = lock_table_reads(path)?;
    let mut seen = std::collections::BTreeSet::new();
    let rows = reads.iter().flat_map(|read| read.lines())
        .filter(|row| seen.insert(row.split_once(' ').map_or(*row, |(_, lock)| lock)));
    Ok(rows.collect::<Vec<_>>().join("\n"))
}

/// The pid /proc/locks names for the flock on `lock`: None when nothing holds it, or the table does not read. The device
/// is left out: btrfs reports another there than stat does.
pub fn flock_holder(lock: &Path) -> Option<u32> {
    let inode = format!(":{}", fs::metadata(lock).ok()?.ino());
    let table = lock_table(Path::new(LOCK_TABLE)).ok()?;
    table.lines().map(|line| line.split_whitespace().collect::<Vec<_>>())
        .find(|cols| cols.len() > 5 && cols[1] == "FLOCK" && cols[5].ends_with(&inode))?[4].parse().ok()
}

/// What to say when the lock on `file` was not had. Another holder (`WouldBlock`, `TimedOut`) is `held`, the caller's own
/// words. Any other fault is no wait: it names the file, the reason and the act, since a retry meets it again.
pub fn lock_refusal(file: &Path, e: &io::Error, held: &str) -> String {
    if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) {
        return held.to_owned();
    }
    let at = file.display();
    let act = match fs::symlink_metadata(file) {
        Ok(meta) if meta.is_file() && meta.nlink() > 1 => format!(
            "the file has {} names (hard links) and must have one: find the others with `find {} -xdev -samefile {at}` and remove them",
            meta.nlink(),
            file.parent().unwrap_or(file).display(),
        ),
        _ => "fix that file, then try again".to_owned(),
    };
    format!("the lock {at} could not be had ({e}); waiting and retrying will not help: {act}")
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    open_lock_file_with_create(path, true)
}

/// Open the final component without following a symlink. `nonblocking` lets a caller inspect the
/// opened file's metadata without hanging if a FIFO was substituted. This sets the custom flags;
/// the caller supplies access, creation and mode through `options`, and owns ancestor stability.
pub fn open_no_follow(
    path: &Path,
    options: &mut OpenOptions,
    nonblocking: bool,
) -> io::Result<File> {
    let flags = libc::O_NOFOLLOW | if nonblocking { libc::O_NONBLOCK } else { 0 };
    options.custom_flags(flags).open(path)
}

/// A regular file open for reading, no link followed, with what it was when opened; None where there is none. The caller
/// owns its ancestors.
pub fn open_regular(path: &Path) -> io::Result<Option<(File, fs::Metadata)>> {
    let file = match open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() { return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file")); }
    Ok(Some((file, meta)))
}

/// Whether `err` is `ELOOP` (e.g., `O_NOFOLLOW` refusing a symlink without needing unstable `ErrorKind::FilesystemLoop`).
pub fn is_symlink_error(err: &io::Error) -> bool {
    err.raw_os_error() == Some(libc::ELOOP)
}

/// Pin a single path component for metadata inspection without opening its
/// contents (even if it is a device or FIFO) or following a final symlink.
/// The caller owns ancestor stability and must reject unwanted file types.
pub fn pin_no_follow(path: &Path) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    let flags = libc::O_PATH | libc::O_NOFOLLOW;
    #[cfg(target_os = "macos")]
    let flags = libc::O_EVTONLY | libc::O_SYMLINK;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    OpenOptions::new().read(true).custom_flags(flags).open(path)
}

/// A state file's bytes, read through its final component without following a link: a regular file, else
/// `InvalidInput` (a FIFO swapped in cannot hang the read). The caller owns its ancestors.
pub fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    read_no_follow(path, u64::MAX, false).map(|(bytes, _)| bytes)
}

/// FIFO-trim a JSONL state file to its newest whole lines. Keeps the smallest suffix that is at most `max_bytes`
/// AND holds at least `min_lines` complete lines; when even `min_lines` lines would exceed `max_bytes` the floor
/// wins and exactly `min_lines` lines are kept. A file already within the bound, missing, or holding fewer complete
/// lines than the floor is left alone (`Ok(false)`). The kept bytes start on a line boundary, so no reader ever
/// sees half a row; the file's mode is preserved. The rewrite is a temp file renamed over `path` in the same
/// directory ([`replace_atomic`]), never a truncate in place, so a reader's fold sees the new inode whole. The
/// caller owns the path's parent and any writer lock shared with appenders.
// writes: fleet's own
pub fn trim_jsonl_tail(path: &Path, max_bytes: u64, min_lines: usize) -> io::Result<bool> {
    // The common case is an append that stayed under the cap: a stat, not a read.
    if fs::symlink_metadata(path).map(|m| m.is_file() && m.len() <= max_bytes).unwrap_or(true) {
        return Ok(false);
    }
    let data = read_regular(path)?;
    let n = data.len();
    if n as u64 <= max_bytes {
        return Ok(false);
    }
    // floor_start: the earliest offset that still keeps `min_lines` complete lines (a trailing partial line rides
    // along but is not counted). 0 when the file holds fewer complete lines than the floor: keep everything.
    let mut floor_start = 0usize;
    if min_lines > 0 {
        let mut seen = 0usize;
        for (i, b) in data.iter().enumerate().rev() {
            if *b == b'\n' {
                seen += 1;
                if seen == min_lines {
                    floor_start = i + 1;
                    break;
                }
            }
        }
        if seen < min_lines {
            return Ok(false);
        }
    }
    // byte_start: the earliest offset whose suffix fits `max_bytes`, advanced to the next line boundary. It can
    // reach `n` when no line boundary sits inside the last `max_bytes` (one giant tail line): the byte bound is then
    // infeasible and the floor's own start governs.
    let mut byte_start = n.saturating_sub(max_bytes as usize);
    while byte_start > 0 && byte_start < n && data[byte_start - 1] != b'\n' {
        byte_start += 1;
    }
    let start = if min_lines > 0 && !(byte_start < n && byte_start <= floor_start) {
        floor_start
    } else {
        byte_start
    };
    if start == 0 || start >= n {
        return Ok(false);
    }
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let mode = meta.permissions().mode() & 0o777;
    replace_atomic(path, &data[start..], ReplaceOptions { mode })
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(true)
}

/// A link whose name is not there yet names where its writer creates it: `lay_front_state` lays the file links before
/// their writers ever run (a fresh node has a `registry.json` link and no registry), so a dangling chain answers the
/// absent name its last link names, in that link's real directory, and a reader of it reads an absent file. Only the
/// leaf may be missing: a chain through a missing directory stays `NotFound`, and one longer than [`LINK_HOPS`] is
/// `ELOOP`.
pub fn shared_target(path: &Path) -> io::Result<std::path::PathBuf> {
    if !fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Ok(path.to_path_buf());
    }
    match fs::canonicalize(path) {
        Ok(target) => regular_target(path, target),
        Err(e) if e.kind() == io::ErrorKind::NotFound => dangling_target(path, Path::new(".")),
        Err(e) => Err(e),
    }
}

/// The most links [`shared_target`] follows by hand, the kernel's own MAXSYMLINKS.
pub const LINK_HOPS: usize = 40;

fn regular_target(path: &Path, target: std::path::PathBuf) -> io::Result<std::path::PathBuf> {
    if fs::symlink_metadata(&target)?.is_file() {
        Ok(target)
    } else {
        Err(bad_input(format!("{} links to no regular file", path.display())))
    }
}

/// A link chain that canonicalize could not finish: each link read by hand, relative ones against their own directory,
/// until a name that is absent. That name's directory must exist and be a directory; the answer is its real path joined
/// with the absent leaf.
///
/// A relative `path` is named from `base` (the current directory, `.`, in production; a test passes its own directory,
/// never moving the process's): a bare name then has `base` for its parent, never the empty path canonicalize refuses.
fn dangling_target(path: &Path, base: &Path) -> io::Result<std::path::PathBuf> {
    let mut at = base.join(path);
    for _ in 0..LINK_HOPS {
        let to = fs::read_link(&at)?;
        // A target ending in `/`, `/.` or `/..` names a directory: Path's parent/file_name would strip that tail and
        // answer the link itself, or a missing directory as a file.
        if matches!(to.as_os_str().as_bytes().rsplit(|&b| b == b'/').next(), Some(b"" | b"." | b"..")) {
            return Err(bad_input(format!("{} links to a directory name", path.display())));
        }
        let next = at.parent().map_or_else(|| to.clone(), |dir| dir.join(&to));
        match fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => at = next,
            // Made between the canonicalize and this read: judged as a link to it would have been.
            Ok(_) => return regular_target(path, fs::canonicalize(&next)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let (Some(dir), Some(leaf)) = (next.parent(), next.file_name()) else {
                    return Err(bad_input(format!("{} links to no file name", path.display())));
                };
                let dir = fs::canonicalize(dir)?;
                if !fs::metadata(&dir)?.is_dir() {
                    return Err(bad_input(format!("{} links into no directory", path.display())));
                }
                return Ok(dir.join(leaf));
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::from_raw_os_error(libc::ELOOP))
}

/// List regular files directly under `dir` without following symlinks or opening non-regular entries.
pub fn regular_files(dir: &Path) -> io::Result<Vec<std::path::PathBuf>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        // The listing itself says what an entry is, and never follows a link: a folder of 800 costs no 800 stats.
        if entry.file_type().is_ok_and(|t| t.is_file()) {
            out.push(entry.path());
        }
    }
    // By bytes: one folder's paths differ in their names alone, and a path compares part by part.
    out.sort_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    Ok(out)
}

// writes: fleet's own
fn open_lock_file_with_create(path: &Path, create: bool) -> io::Result<File> {
    let file = open_no_follow(path, OpenOptions::new().read(true).write(true).create(create).truncate(false).mode(0o600), true)?;
    if file.metadata()?.is_file() { Ok(file) } else { Err(bad_input("lock target must be a regular file")) }
}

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
    // writes: fleet's own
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

    // writes: fleet's own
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
    // writes: fleet's own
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

/// Purely syntactic extraction of `target`'s relative path components beneath `root` (no filesystem access).
/// Rejects relative/empty/`/` roots, empty relative paths, `.`, `..`, `/`, NUL bytes, or depth > `max_depth`.
pub fn plain_rel_components<'a>(root: &Path, target: &'a Path, max_depth: usize) -> io::Result<Vec<&'a std::ffi::OsStr>> {
    use std::path::Component;
    if !root.is_absolute() || root == Path::new("/") || root.as_os_str().as_bytes().contains(&0) {
        return Err(bad_input("invalid root path"));
    }
    let rel = target.strip_prefix(root).map_err(|_| bad_input("target is not beneath root"))?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(c) if is_plain_name(c.as_bytes()) => parts.push(c),
            Component::Normal(_) => return Err(bad_input("invalid relative component")),
            _ => return Err(bad_input("non-plain relative component")),
        }
    }
    if parts.is_empty() || parts.len() > max_depth {
        return Err(bad_input("relative depth out of bounds"));
    }
    Ok(parts)
}

fn check_child_name(name: &std::ffi::OsStr) -> io::Result<()> {
    if !is_plain_name(name.as_bytes()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(())
}

/// Open one component beneath a held directory, never following it.
fn open_child(dir: &File, name: &std::ffi::OsStr, flags: libc::c_int) -> io::Result<File> {
    check_child_name(name)?;
    at::openat(dir, name, flags, 0)
}

/// Open `dir` with `O_DIRECTORY | O_NOFOLLOW` and `fsync` it so newly created directory entries are durable.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    open_directory(dir)?.sync_all()
}

/// Atomically move one plain child `from` to `to` inside `dir` without following a symlink on `dir`
/// and without replacing an existing entry at `to` (`AlreadyExists`), then `fsync` `dir`.
pub fn rename_in_dir_noreplace(
    dir: &Path,
    from: &std::ffi::OsStr,
    to: &std::ffi::OsStr,
) -> io::Result<()> {
    let dir_file = open_directory(dir)?;
    at::rename_noreplace(&dir_file, from, &dir_file, to)?;
    dir_file.sync_all()
}

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

/// An open file under a shared flock(2). Dropping it unlocks explicitly, as [`LockGuard`] does and for its reason.
#[derive(Debug)]
pub struct SharedLocked(File);

impl std::ops::Deref for SharedLocked {
    type Target = File;
    fn deref(&self) -> &File {
        &self.0
    }
}

impl io::Read for SharedLocked {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Drop for SharedLocked {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Opens an existing file read-only and holds a shared flock(2) lock on it until what is returned is dropped.
pub fn open_shared_locked(path: &Path) -> io::Result<SharedLocked> {
    let file = File::open(path)?;
    file.lock_shared()?;
    Ok(SharedLocked(file))
}

/// Probe an existing file on a newly opened descriptor. Never creates a file
/// or waits; if acquired, release the lock before reporting it was free.
pub fn exclusive_lock_is_held(file: &File) -> io::Result<bool> {
    match try_lock(file) {
        Ok(()) => file.unlock().map(|()| false),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(true),
        Err(err) => Err(err),
    }
}

/// The `WouldBlock` of a lock file that no longer names the inode just locked (its holder unlinked or replaced it),
/// carrying this text so a caller tells it apart from contention (a plain `WouldBlock` with no message).
pub fn lock_replaced() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, "the lock file was unlinked or replaced while it was taken")
}

fn try_lock(file: &File) -> io::Result<()> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => Err(io::ErrorKind::WouldBlock.into()),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// Whether `path` still names the inode `file` holds.
fn names_inode(path: &Path, file: &File) -> io::Result<bool> {
    let held = file.metadata()?;
    match fs::symlink_metadata(path) {
        Ok(named) => Ok(named.dev() == held.dev() && named.ino() == held.ino()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn wait_lock(
    path: &Path,
    open: fn(&Path) -> io::Result<File>,
    deadline: Instant,
    poll: Duration,
) -> io::Result<LockGuard> {
    wait_lock_with(path, open, deadline, poll, || {})
}

fn wait_lock_with(
    path: &Path,
    open: fn(&Path) -> io::Result<File>,
    deadline: Instant,
    poll: Duration,
    mut on_contended: impl FnMut(),
) -> io::Result<LockGuard> {
    if poll.is_zero() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut file = open(path)?;
    // An expired deadline permits one immediate attempt, never a wait. After a
    // sleep the loop always tries again, so a release in the last poll is taken.
    loop {
        let contended = match try_lock(&file) {
            Ok(()) => {
                if let Some(guard) = (LockGuard { _file: file }).if_named(path)? {
                    return Ok(guard);
                }
                file = open(path)?;
                false
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                on_contended();
                true
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => false,
            Err(err) => return Err(err),
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if contended {
            std::thread::sleep(remaining.min(poll));
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ReplaceOptions {
    /// Final permission bits (0o000–0o777); the old file's mode is not inherited.
    pub mode: u32,
}

#[derive(Debug)]
pub enum ReplaceError {
    /// Rename did not happen; the prior destination was not replaced.
    NotPublished(io::Error),
    /// Rename happened; the new value is visible, but parent sync failed.
    PublishedButNotSynced(io::Error),
}

impl std::fmt::Display for ReplaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPublished(err) => write!(f, "not published: {err}"),
            Self::PublishedButNotSynced(err) => {
                write!(f, "published but directory sync failed: {err}")
            }
        }
    }
}

impl std::error::Error for ReplaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotPublished(err) | Self::PublishedButNotSynced(err) => Some(err),
        }
    }
}

/// Why [`replace_in_place`] stopped, told apart the way [`ReplaceError`] tells a rename's two
/// sides apart.
#[derive(Debug)]
pub enum InPlaceError {
    /// The open, chmod, length cut or write failed; `path` may hold part of `data` — a reader that
    /// parses it fails loudly, never silently half-applies.
    Write(io::Error),
    /// Every byte landed; only a durability `fsync` (of the file, or of a just-created name's
    /// parent) failed — the new content is already what every reader sees, and a crash before the
    /// next sync could undo it.
    Sync(io::Error),
}

impl std::fmt::Display for InPlaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Write(err) => write!(f, "in-place write failed: {err}"),
            Self::Sync(err) => write!(f, "in-place sync failed: {err}"),
        }
    }
}

impl std::error::Error for InPlaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Write(err) | Self::Sync(err) => Some(err),
        }
    }
}

pub fn create_private_dirs(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// Write and sync a new inode, rename it over `path`, then sync the parent.
/// The parent must already exist (a link to it is followed); the last component at
/// `path` is replaced, not followed. Writers that need coordination must share
/// a separate lock.
pub fn replace_atomic(
    path: &Path,
    data: &[u8],
    options: ReplaceOptions,
) -> Result<(), ReplaceError> {
    replace_with_sync(path, data, options, true, File::sync_all).map(|_| ())
}

/// Like [`replace_atomic`], returning the published inode (`st_ino`) captured from the staged fd before rename.
pub fn replace_atomic_ino(
    path: &Path,
    data: &[u8],
    options: ReplaceOptions,
) -> Result<u64, ReplaceError> {
    replace_with_sync(path, data, options, true, File::sync_all)
}

/// Like [`replace_atomic`], but revalidate after the staged data is synced and before it is renamed. A refusal
/// leaves the destination untouched. After the caller's check, the named parent must still be the pinned directory;
/// a stable link to that directory is allowed, just as in [`replace_atomic`].
pub fn replace_atomic_checked(
    path: &Path,
    data: &[u8],
    options: ReplaceOptions,
    validate: impl FnOnce() -> io::Result<()>,
) -> Result<(), ReplaceError> {
    let check = |parent: &Path, directory: &File| {
        validate()?;
        let pinned = directory.metadata()?;
        let named = fs::metadata(parent)?;
        if (pinned.dev(), pinned.ino()) != (named.dev(), named.ino()) {
            return Err(io::Error::other("replacement parent changed before publication"));
        }
        Ok(())
    };
    replace_with_validation(path, data, options, true, check, File::sync_all).map(|_| ())
}

/// The replaces this process has synced ([`replace_atomic`]), every writer's: `hook.stats` `synced_replaces`, and how a
/// test reads that a hook's answer path syncs nothing.
pub fn synced_replaces() -> u64 { SYNCED_REPLACES.load(std::sync::atomic::Ordering::Relaxed) }

static SYNCED_REPLACES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// [`replace_atomic`] without its two syncs: one rename still shows a reader the old record or the new one whole, but a crash may keep the old.
pub fn replace_unsynced(path: &Path, data: &[u8], options: ReplaceOptions) -> Result<(), ReplaceError> { replace_with_sync(path, data, options, false, |_| Ok(())).map(|_| ()) }

// writes: fleet's own
pub fn replace_in_place(path: &Path, data: &[u8], options: ReplaceOptions) -> Result<(), InPlaceError> {
    let name = path
        .file_name()
        .ok_or_else(|| InPlaceError::Write(io::Error::from(io::ErrorKind::InvalidInput)))?;
    check_child_name(name).map_err(InPlaceError::Write)?;
    // The parent is opened as a directory (a link to it is followed, as `replace_atomic` follows
    // it); the name beneath it is opened by `openat`, never followed.
    let parent = open_parent_dir(parent_dir(path)).map_err(InPlaceError::Write)?;
    let (file, created) = open_in_place_at(&parent, name).map_err(InPlaceError::Write)?;
    write_in_place(&file, data, options)?;
    if created {
        parent.sync_all().map_err(InPlaceError::Sync)?;
    }
    Ok(())
}

/// `name`'s own inode opened `O_WRONLY` beneath held `dir`, created when absent: the open never
/// follows the final component (`at::openat` adds `O_NOFOLLOW`), a FIFO fails fast on `O_NONBLOCK`,
/// and `AlreadyExists` on the create means a racing opener's file is the one to write — it is
/// opened again, never replaced. Returns the file and whether this call created the name.
fn open_in_place_at(dir: &File, name: &std::ffi::OsStr) -> io::Result<(File, bool)> {
    const FLAGS: libc::c_int = libc::O_WRONLY | libc::O_NONBLOCK;
    match at::openat(dir, name, FLAGS, 0) {
        Ok(file) => Ok((file, false)),
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        Err(_) => match at::openat(dir, name, FLAGS | libc::O_CREAT | libc::O_EXCL, 0o600) {
            Ok(file) => Ok((file, true)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                at::openat(dir, name, FLAGS, 0).map(|file| (file, false))
            }
            Err(err) => Err(err),
        },
    }
}

/// The shared body of both in-place replaces: `file` is the target's own inode. The length is cut
/// to `data`'s FIRST — a shorter write never leaves the old tail standing past the new end as
/// stale lines a parser could resurrect, and a longer one grows on NULs a parser refuses — then
/// every byte lands at offset 0 and the file is synced. Either way a reader mid-write fails
/// loudly, never silently half-applies; that torn window is the price of keeping the inode a
/// watcher holds.
// writes: fleet's own
fn write_in_place(file: &File, data: &[u8], options: ReplaceOptions) -> Result<(), InPlaceError> {
    let write = |result: io::Result<()>| result.map_err(InPlaceError::Write);
    if options.mode & !0o777 != 0 {
        return Err(InPlaceError::Write(io::ErrorKind::InvalidInput.into()));
    }
    let meta = file.metadata().map_err(InPlaceError::Write)?;
    if !meta.is_file() {
        return Err(InPlaceError::Write(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        )));
    }
    write(file.set_permissions(Permissions::from_mode(options.mode)))?;
    write(file.set_len(data.len() as u64))?;
    write(file.write_all_at(data, 0))?;
    file.sync_all().map_err(InPlaceError::Sync)
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn settle_staged_executable(directory: &File, parent: &Path, staged_name: &std::ffi::OsStr, mode: u32) -> io::Result<()> {
    const SETTLE_BUDGET: Duration = Duration::from_millis(500);
    const POLL: Duration = Duration::from_millis(2);
    // On Linux, a sibling thread that calls `fork(2)` while our `O_WRONLY | O_CLOEXEC` staging
    // descriptor is open inherits that writable file description until the child reaches `execve`;
    // `execve` on the inode fails `ETXTBSY` until `inode->i_writecount == 0`. `F_SETLEASE(F_RDLCK)`
    // returns `EAGAIN` iff any writable descriptor remains open on the inode.
    let file = at::openat(directory, staged_name, libc::O_RDONLY, 0)?;
    let fd = file.as_raw_fd();
    let deadline = Instant::now() + SETTLE_BUDGET;
    loop {
        // SAFETY: `fd` is an open read-only descriptor owned by `file` for this call;
        // `F_SETLEASE` takes an integer lease type and reads no pointer.
        let rc = unsafe { libc::fcntl(fd, libc::F_SETLEASE, libc::c_int::from(libc::F_RDLCK)) };
        if rc == 0 {
            // SAFETY: immediately release the read lease on the same open descriptor.
            let _ = unsafe { libc::fcntl(fd, libc::F_SETLEASE, libc::c_int::from(libc::F_UNLCK)) };
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EAGAIN) if Instant::now() < deadline => {
                std::thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
            }
            Some(libc::EAGAIN | libc::EINVAL | libc::EOPNOTSUPP | libc::EACCES | libc::EPERM) => {
                drop(file);
                return republish_staged_via_child_cp(directory, parent, staged_name, mode);
            }
            _ => return Err(err),
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn settle_staged_executable(_directory: &File, _parent: &Path, _staged_name: &std::ffi::OsStr, _mode: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
// writes: fleet's own
fn republish_staged_via_child_cp(directory: &File, parent: &Path, staged_name: &std::ffi::OsStr, mode: u32) -> io::Result<()> {
    let salt = random_bytes::<16>()?;
    let fresh = std::ffi::OsString::from(format!(".fleet-exec-{}", hex_encode(&salt)));
    let (src_path, fresh_path) = (parent.join(staged_name), parent.join(&fresh));
    let mut cleanup = RemoveOnDrop(directory, Some(fresh));
    let out = std::process::Command::new("cp").arg("--").arg(&src_path).arg(&fresh_path).stdin(std::process::Stdio::null()).output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!("cp {} {}: {}", src_path.display(), fresh_path.display(), String::from_utf8_lossy(&out.stderr).trim())));
    }
    fs::set_permissions(&fresh_path, Permissions::from_mode(mode))?;
    if let Some(fresh_name) = cleanup.1.as_ref() {
        at::renameat(directory, fresh_name, staged_name)?;
        cleanup.1 = None;
    }
    Ok(())
}

/// A streaming atomic replacement: writes directly into an `O_CREAT | O_EXCL` temp file beside the
/// target under a held parent directory descriptor, removing the temp file on drop unless committed.
pub struct StagedReplace {
    parent: std::path::PathBuf,
    directory: File,
    target_name: std::ffi::OsString,
    staged_name: Option<std::ffi::OsString>,
    file: Option<File>,
    mode: u32,
}

impl Drop for StagedReplace {
    fn drop(&mut self) {
        self.file.take();
        if let Some(name) = self.staged_name.take() {
            let _ = at::unlinkat(&self.directory, &name);
        }
    }
}

impl StagedReplace {
    /// Open the parent directory and create a fresh `O_CREAT | O_EXCL` staging file beside `path`.
    pub fn create(path: &Path, opts: ReplaceOptions) -> io::Result<Self> {
        let Some(name) = path.file_name().filter(|_| opts.mode & !0o777 == 0) else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let parent = parent_dir(path);
        // The staging file, the rename and the sync are all beneath this one held directory.
        let directory = open_parent_dir(parent)?;
        let staged = random_bytes::<16>()?;
        let mut temporary = name.to_os_string();
        temporary.push(format!(".{}.{}.tmp", std::process::id(), hex_encode(&staged)));
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
        let file = at::openat(&directory, &temporary, flags, 0o600)?;
        Ok(Self {
            parent: parent.to_path_buf(),
            directory,
            target_name: name.to_os_string(),
            staged_name: Some(temporary),
            file: Some(file),
            mode: opts.mode,
        })
    }

    /// The open staging file for streaming writes before [`Self::commit_unsynced`].
    pub fn file_mut(&mut self) -> &mut File {
        self.file.as_mut().expect("staged file is open until commit or drop")
    }

    /// Flush, apply permissions, and rename the staged file over the target without fsyncing.
    pub fn commit_unsynced(mut self) -> io::Result<()> {
        self.file_mut().flush()?;
        self.commit_with(false, |_, _| Ok(()), |_| Ok(()))
            .map(|_| ())
            .map_err(|e| match e {
                ReplaceError::NotPublished(err) | ReplaceError::PublishedButNotSynced(err) => err,
            })
    }

    // writes: fleet's own
    fn commit_with(
        mut self,
        durable: bool,
        validate: impl FnOnce(&Path, &File) -> io::Result<()>,
        sync_directory: impl FnOnce(&File) -> io::Result<()>,
    ) -> Result<u64, ReplaceError> {
        use ReplaceError::{NotPublished, PublishedButNotSynced};
        let file = self.file.take().expect("staged file is open until commit");
        file.set_permissions(Permissions::from_mode(self.mode))
            .map_err(NotPublished)?;
        if durable {
            SYNCED_REPLACES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            file.sync_all().map_err(NotPublished)?;
        }
        let mut ino = file.metadata().map_err(NotPublished)?.ino();
        drop(file);
        let staged_name = self.staged_name.as_ref().expect("the staged name is owned");
        if self.mode & 0o111 != 0 {
            settle_staged_executable(&self.directory, &self.parent, staged_name, self.mode)
                .map_err(NotPublished)?;
            ino = at::fstatat_no_follow(&self.directory, staged_name)
                .map_err(NotPublished)?
                .ino;
        }
        validate(&self.parent, &self.directory).map_err(NotPublished)?;
        at::renameat(&self.directory, staged_name, &self.target_name).map_err(NotPublished)?;
        self.staged_name = None;
        sync_directory(&self.directory).map_err(PublishedButNotSynced)?;
        Ok(ino)
    }
}

fn replace_with_sync(
    path: &Path,
    data: &[u8],
    options: ReplaceOptions,
    durable: bool,
    sync_directory: impl FnOnce(&File) -> io::Result<()>,
) -> Result<u64, ReplaceError> {
    replace_with_validation(path, data, options, durable, |_, _| Ok(()), sync_directory)
}

fn replace_with_validation(
    path: &Path,
    data: &[u8],
    options: ReplaceOptions,
    durable: bool,
    validate: impl FnOnce(&Path, &File) -> io::Result<()>,
    sync_directory: impl FnOnce(&File) -> io::Result<()>,
) -> Result<u64, ReplaceError> {
    let mut staged = StagedReplace::create(path, options).map_err(ReplaceError::NotPublished)?;
    staged.file_mut().write_all(data).map_err(ReplaceError::NotPublished)?;
    staged.commit_with(durable, validate, sync_directory)
}

pub(crate) fn open_parent_dir(dir: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY).open(dir)
}

/// Stage a temporary file directly inside an already-open readable directory descriptor,
/// sync it, atomically rename it over `name`, and sync `dir` — zero `/proc/self/fd` dependency.
#[cfg(any(not(target_os = "linux"), test))]
// writes: fleet's own
fn replace_in_open_dir(
    dir: &File,
    name: &std::ffi::OsStr,
    data: &[u8],
    options: ReplaceOptions,
) -> Result<(), ReplaceError> {
    use ReplaceError::{NotPublished, PublishedButNotSynced};
    check_child_name(name).map_err(NotPublished)?;
    if options.mode & !0o777 != 0 {
        return Err(NotPublished(io::ErrorKind::InvalidInput.into()));
    }
    let staged = random_bytes::<16>().map_err(NotPublished)?;
    let mut temporary = name.to_os_string();
    temporary.push(format!(".{}.{}.tmp", std::process::id(), hex_encode(&staged)));
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
    let mut file = at::openat(dir, &temporary, flags, 0o600).map_err(NotPublished)?;
    let mut cleanup = RemoveOnDrop(dir, Some(temporary));
    file.write_all(data).map_err(NotPublished)?;
    file.set_permissions(Permissions::from_mode(options.mode)).map_err(NotPublished)?;
    SYNCED_REPLACES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    file.sync_all().map_err(NotPublished)?;
    drop(file);
    if let Some(staged_name) = cleanup.1.as_ref() {
        at::renameat(dir, staged_name, name).map_err(NotPublished)?;
        cleanup.1 = None;
    }
    dir.sync_all().map_err(PublishedButNotSynced)?;
    Ok(())
}

/// The staged name beneath its held directory, removed unless it was published.
struct RemoveOnDrop<'a>(&'a File, Option<std::ffi::OsString>);

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(name) = &self.1 {
            let _ = at::unlinkat(self.0, name);
        }
    }
}

/// Whether `pid` still exists (`kill(pid, 0)`): only `ESRCH` proves dead; `EPERM` means a live foreign-uid process.
#[allow(unsafe_code)]
fn pid_exists(pid: u32) -> bool {
    let Ok(raw) = libc::pid_t::try_from(pid) else { return true; };
    if raw <= 0 { return true; }
    // SAFETY: kill(pid, 0) checks process existence without delivering a signal.
    unsafe { libc::kill(raw, 0) == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) }
}

pub fn reap_scratch(path: &Path) -> Vec<String> {
    let Some(base) = path.file_name().and_then(|n| n.to_str()) else { return Vec::new(); };
    let parent = parent_dir(path);
    let Ok(dir) = open_parent_dir(parent) else { return Vec::new(); };
    let Ok(entries) = fs::read_dir(parent) else { return Vec::new(); };
    let (prefix, me, mut gone) = (format!("{base}."), std::process::id(), Vec::new());
    for name in entries.flatten().filter_map(|e| e.file_name().into_string().ok()) {
        if !name.starts_with(&prefix) { continue; }
        let rest = &name[base.len()..];
        let dead = rest == ".tmp" || rest.strip_prefix('.').and_then(|s| s.strip_suffix(".tmp")).is_some_and(|mid| {
            let mut p = mid.split('.');
            matches!((p.next(), p.next(), p.next()), (Some(pid_s), Some(tid_s), None)
                if !pid_s.is_empty() && pid_s.bytes().all(|b| b.is_ascii_digit())
                    && !tid_s.is_empty() && tid_s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    && pid_s.parse::<u32>().ok().is_some_and(|pid| pid > 0 && pid != me && !pid_exists(pid)))
        });
        if dead && at::unlinkat(&dir, std::ffi::OsStr::new(&name)).is_ok() { gone.push(name); }
    }
    gone.sort();
    gone
}

/// `os.path.normpath` on the path's own components: `.` dropped, `..` takes the part before it, and no disk read.
pub fn normalize_lexical(path: &Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `os.path.abspath`: [`normalize_lexical`] after a relative spelling is joined to the working folder.
pub fn abs_path(path: &Path) -> std::path::PathBuf {
    if path.is_absolute() {
        return normalize_lexical(path);
    }
    normalize_lexical(&std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path)))
}

/// Fill `buf` from `offset`, never reading at or past `limit`; answers how many bytes came.
pub fn read_bounded_at(file: &mut File, offset: u64, limit: u64, buf: &mut [u8]) -> std::io::Result<usize> {
    if offset >= limit {
        return Ok(0);
    }
    use std::io::{Read as _, Seek as _};
    file.seek(std::io::SeekFrom::Start(offset))?;
    let want = usize::try_from(limit - offset).unwrap_or(buf.len()).min(buf.len());
    let mut got = 0usize;
    while got < want {
        match file.read(&mut buf[got..want]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

/// Read a regular file's bytes through a no-follow open, fail closed: a symlinked final component, a FIFO, a device or a
/// directory is an error (the open is non-blocking, so a substituted FIFO never hangs the reader), and so is a file over
/// `max_bytes`. With `tail`, a longer file is read from `max_bytes` before its end instead, and the answer says it was
/// cut (the caller drops the first, partial line). The bound is held on the bytes read, not on the size the stat said: a
/// file that grew after the stat, or that states no size (st_size 0, as /proc files do), and reads past the bound is an
/// error too, never a silent prefix. The caller owns ancestor stability.
pub fn read_no_follow(path: &Path, max_bytes: u64, tail: bool) -> io::Result<(Vec<u8>, bool)> {
    read_no_follow_meta(path, max_bytes, tail).map(|(bytes, cut, _)| (bytes, cut))
}

/// Minimum file size (1 MiB) at which cold whole/tail reads advise the kernel to drop clean page-cache pages
/// (`POSIX_FADV_DONTNEED`), keeping large ledgers and transcripts from pinning the daemon cgroup in reclaim.
pub const COLD_FADVISE_BYTES: u64 = 1 << 20;

/// Advise the kernel that clean page-cache pages for the whole open file are no longer needed (`POSIX_FADV_DONTNEED`).
/// Best-effort advisory hint (errors ignored; no-op outside Linux).
#[allow(unsafe_code)]
pub fn fadvise_dontneed(file: &File) {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `file` holds a valid open file descriptor for the duration of the syscall;
        // `posix_fadvise` takes only integer arguments and never dereferences user memory.
        let _ = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    }
    #[cfg(not(target_os = "linux"))]
    let _ = file;
}

/// Advise the kernel that clean page-cache pages in `[offset, offset + len)` of `file` are no longer needed
/// (`POSIX_FADV_DONTNEED`). `len == 0` is a no-op (use [`fadvise_dontneed`] for the whole file).
#[allow(unsafe_code)]
pub fn fadvise_dontneed_range(file: &File, offset: u64, len: u64) {
    if len == 0 {
        return;
    }
    #[cfg(target_os = "linux")]
    {
        if let (Ok(off), Ok(n)) = (libc::off_t::try_from(offset), libc::off_t::try_from(len)) {
            // SAFETY: `file` holds a valid open file descriptor for the duration of the syscall;
            // `posix_fadvise` takes only integer arguments and never dereferences user memory.
            let _ = unsafe { libc::posix_fadvise(file.as_raw_fd(), off, n, libc::POSIX_FADV_DONTNEED) };
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (file, offset, len);
}

/// As `read_no_follow`, with the opened file's metadata (not a second pathname lookup).
/// For atomic publishers this binds the freshness check to the snapshot the caller received.
pub fn read_no_follow_meta(path: &Path, max_bytes: u64, tail: bool) -> io::Result<(Vec<u8>, bool, fs::Metadata)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = open_no_follow(path, OpenOptions::new().read(true), true)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let cut = meta.len() > max_bytes;
    if cut && !tail {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{} bytes, over the {max_bytes}-byte bound", meta.len())));
    }
    let read_start = if cut { meta.len() - max_bytes } else { 0 };
    if cut {
        file.seek(SeekFrom::Start(read_start))?;
    }
    const INITIAL_CAP_MAX: u64 = 4 << 20;
    const ZERO_STAT_CAP: u64 = 4096;
    const CHUNK_CAP: usize = 64 << 10;
    let limit = max_bytes.saturating_add(1);
    let expected = if cut { max_bytes } else { meta.len().min(max_bytes) };
    let initial = if expected == 0 {
        ZERO_STAT_CAP.min(limit)
    } else {
        expected.min(INITIAL_CAP_MAX).saturating_add(1).min(limit)
    };
    let mut out = Vec::with_capacity(usize::try_from(initial).unwrap_or(0));
    while (out.len() as u64) < limit {
        let remain = limit - out.len() as u64;
        let want = usize::try_from(remain.min(INITIAL_CAP_MAX)).unwrap_or(CHUNK_CAP);
        let spare = out.capacity().saturating_sub(out.len());
        let step = if spare > 0 {
            spare.min(want)
        } else {
            let grow = want.clamp(1, CHUNK_CAP);
            out.reserve(grow);
            out.capacity().saturating_sub(out.len()).min(want)
        };
        let old_len = out.len();
        out.resize(old_len + step, 0);
        match file.read(&mut out[old_len..]) {
            Ok(0) => {
                out.truncate(old_len);
                break;
            }
            Ok(n) => out.truncate(old_len + n),
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {
                out.truncate(old_len);
            }
            Err(e) => return Err(e),
        }
    }
    if meta.len() >= COLD_FADVISE_BYTES {
        if cut {
            fadvise_dontneed_range(&file, read_start, out.len() as u64);
        } else {
            fadvise_dontneed(&file);
        }
    }
    if out.len() as u64 > max_bytes {
        let said = if cut { "grew while its tail was read" } else { "read longer than its stat said" };
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{said}: over the {max_bytes}-byte bound")));
    }
    Ok((out, cut, meta))
}

/// Read at most `max_bytes` from the start of a regular file without following a final symlink.
/// Unlike [`read_no_follow`], files larger than `max_bytes` are not rejected: only the leading prefix is read.
pub fn read_head(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut file = open_no_follow(path, OpenOptions::new().read(true), true)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let mut out = Vec::with_capacity(usize::try_from(max_bytes.min(meta.len())).unwrap_or(0));
    Read::by_ref(&mut file).take(max_bytes).read_to_end(&mut out)?;
    Ok(out)
}

pub fn capture_no_follow(path: &Path) -> io::Result<(Vec<u8>, fs::Metadata)> {
    let file = open_no_follow(path, OpenOptions::new().read(true), true)?;
    capture_opened(path, file)
}

fn capture_opened(path: &Path, mut file: File) -> io::Result<(Vec<u8>, fs::Metadata)> {
    use std::io::Read;
    let stamp = |m: &fs::Metadata| (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
    let still_present = |err: io::Error| {
        if err.kind() == io::ErrorKind::NotFound {
            io::Error::new(io::ErrorKind::InvalidData, "the opened file disappeared while it was read")
        } else {
            err
        }
    };
    let before = file.metadata().map_err(still_present)?;
    if !before.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let limit = before.size().saturating_add(1);
    let mut bytes = Vec::with_capacity(usize::try_from(before.size().min(4 << 20)).unwrap_or(0));
    Read::by_ref(&mut file)
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(still_present)?;
    if bytes.len() as u64 > before.size() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "it changed while it was read"));
    }
    let after = file.metadata().map_err(still_present)?;
    let named = fs::symlink_metadata(path).map_err(still_present)?;
    if stamp(&before) != stamp(&after) || stamp(&after) != stamp(&named) || bytes.len() as u64 != after.size() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "it changed while it was read"));
    }
    Ok((bytes, after))
}

/// One filesystem as statvfs(3) reads it: its bytes (Python's `os.statvfs` `f_blocks` and `f_bavail` in units of
/// `f_frsize`, else `f_bsize`) and its inodes (`f_files`, and `f_favail` free to this user).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Space {
    pub total: u64,
    pub avail: u64,
    pub files: u64,
    pub files_avail: u64,
}

fn space_from_statvfs_fields(frsize: u64, bsize: u64, blocks: u64, bavail: u64, files: u64, favail: u64) -> Space {
    let unit = if frsize != 0 { frsize } else if bsize != 0 { bsize } else { 1 };
    Space {
        total: blocks.saturating_mul(unit),
        avail: bavail.saturating_mul(unit),
        files,
        files_avail: favail,
    }
}

/// The filesystem holding `path` (`Space`). std has no wrapper for statvfs(3).
#[allow(unsafe_code)]
pub fn statvfs(path: &Path) -> io::Result<Space> {
    let raw = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| bad_input("a path with a NUL byte"))?;
    // SAFETY: statvfs is plain old data; zeroed is a valid value of it.
    let mut got: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: raw is a NUL-terminated string that outlives the call, and got is a valid, exclusively borrowed statvfs.
    let rc = unsafe { libc::statvfs(raw.as_ptr(), &mut got) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(space_from_statvfs_fields(
        got.f_frsize as u64,
        got.f_bsize as u64,
        got.f_blocks as u64,
        got.f_bavail as u64,
        got.f_files as u64,
        got.f_favail as u64,
    ))
}

/// Create a named FIFO at `path` with `mode` (e.g. `0o600`). Returns `AlreadyExists` if an entry is already there.
#[allow(unsafe_code)]
pub fn create_fifo(path: &Path, mode: u32) -> io::Result<()> {
    let raw = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| bad_input("a path with a NUL byte"))?;
    // SAFETY: raw is a valid NUL-terminated path string for the duration of mkfifo.
    let rc = unsafe { libc::mkfifo(raw.as_ptr(), mode as libc::mode_t) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Open an existing FIFO read-write with `O_CLOEXEC | O_NOFOLLOW` so the opener neither blocks on no writer nor reads EOF.
#[allow(unsafe_code)]
pub fn open_fifo_rdwr(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::io::FromRawFd;
    let raw = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| bad_input("a path with a NUL byte"))?;
    // SAFETY: raw is a valid NUL-terminated path string; O_CLOEXEC | O_NOFOLLOW prevents fd leak and symlink follow.
    let fd = unsafe { libc::open(raw.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC | libc::O_NOFOLLOW) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a freshly opened owned file descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    if !file.metadata()?.file_type().is_fifo() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a fifo"));
    }
    Ok(file)
}

/// Take descriptor `fd`, which the parent left open for this process (a pipe it reads, such as `fleet watch`'s event
/// channel), as this process's own [`File`]. It must be above the three standard ones, open, and a pipe or FIFO; from
/// here it is close-on-exec, so no program this process starts inherits it. Call it once per descriptor: the file owns it.
#[allow(unsafe_code)]
pub fn take_inherited_pipe(fd: i32) -> io::Result<File> {
    use std::os::unix::fs::FileTypeExt;
    if fd < 3 {
        return Err(bad_input("descriptors 0 to 2 are the standard streams, not a channel"));
    }
    // SAFETY: fcntl(F_GETFD) on a number reads no memory of ours; -1 says it is not open.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    // SAFETY: as above, F_SETFD only changes the descriptor's own flag.
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is open (F_GETFD answered) and the caller takes it once, so this File is its only owner.
    let file = unsafe { File::from_raw_fd(fd) };
    if !file.metadata()?.file_type().is_fifo() {
        return Err(bad_input("the descriptor is not a pipe"));
    }
    Ok(file)
}

/// Open an existing FIFO write-only non-blocking with `O_CLOEXEC | O_NOFOLLOW` (a dedicated stopper wake end).
#[allow(unsafe_code)]
pub fn open_fifo_wronly_nonblock(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::io::FromRawFd;
    let raw = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| bad_input("a path with a NUL byte"))?;
    // SAFETY: raw is a valid NUL-terminated path string; O_WRONLY | O_NONBLOCK | O_CLOEXEC | O_NOFOLLOW.
    let fd = unsafe { libc::open(raw.as_ptr(), libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a freshly opened owned file descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    if !file.metadata()?.file_type().is_fifo() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a fifo"));
    }
    Ok(file)
}

/// Whether the far end of the pipe or socket `to` writes to is closed, asked without writing.
#[allow(unsafe_code)]
pub fn reader_gone(to: &impl std::os::fd::AsRawFd) -> bool {
    let mut fd = libc::pollfd { fd: to.as_raw_fd(), events: 0, revents: 0 };
    // SAFETY: one valid pollfd for the length of the call, which does not wait.
    let n = unsafe { libc::poll(&mut fd, 1, 0) };
    n > 0 && fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
}

/// Current real user ID (`getuid(2)`), for D-Bus SASL EXTERNAL authentication against the user systemd manager.
#[allow(unsafe_code)]
pub fn current_uid() -> u32 {
    // SAFETY: getuid takes no arguments and always succeeds.
    unsafe { libc::getuid() as u32 }
}

/// When `dir` is `<estate>/_global/fleetd-front` and holds no `settings.json` (the live routed
/// layout, where operator overrides live in `<estate>/_global/settings.json`), resolve to the
/// parent `_global` directory if it holds `settings.json`.
pub fn effective_settings_root(dir: &Path) -> &Path {
    if !dir.join("settings.json").exists() && dir.file_name().and_then(|n| n.to_str()) == Some("fleetd-front") {
        if let Some(parent) = dir.parent().filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("_global") && p.join("settings.json").exists()) {
            return parent;
        }
    }
    dir
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_name_unlinked_after_its_open_refuses_and_never_reads_absent() {
        let scratch = Scratch::new();
        let path = scratch.0.join("book");
        fs::write(&path, b"{}").unwrap();
        let opened = open_no_follow(&path, OpenOptions::new().read(true), true).unwrap();
        fs::remove_file(&path).unwrap();
        let gone = capture_opened(&path, opened).unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::InvalidData, "{gone}");
        assert!(gone.to_string().contains("disappeared"), "{gone}");
        assert_eq!(capture_no_follow(&path).unwrap_err().kind(), io::ErrorKind::NotFound, "absent at the open");
    }

    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::thread;

    const POLL: Duration = Duration::from_millis(10);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let suffix = hex_encode(&random_bytes::<16>().unwrap());
            let path = std::env::temp_dir().join(format!("fleet-infra-fs-{suffix}"));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn no_follow_refuses_links_for_both_ledger_open_modes() {
        let scratch = Scratch::new();
        let path = scratch.0.join("ledger");
        let alias = scratch.0.join("link");
        fs::write(&path, b"keep").unwrap();
        symlink(&path, &alias).unwrap();
        assert!(open_no_follow(&path, OpenOptions::new().read(true), true).is_ok());
        assert!(open_no_follow(&alias, OpenOptions::new().read(true), true).is_err());
        assert!(open_no_follow(&alias, OpenOptions::new().append(true), false).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"keep");
    }

    #[test]
    fn read_no_follow_refuses_links_fifos_dirs_and_anything_past_its_bound() {
        let scratch = Scratch::new();
        let path = scratch.0.join("record");
        fs::write(&path, b"0123456789").unwrap();
        assert_eq!(read_no_follow(&path, 10, false).unwrap(), (b"0123456789".to_vec(), false));
        assert_eq!(read_no_follow(&path, 4, true).unwrap(), (b"6789".to_vec(), true), "a tail is the last bytes, said cut");
        let over = read_no_follow(&path, 9, false).unwrap_err();
        assert_eq!(over.kind(), io::ErrorKind::InvalidData, "{over}");
        let alias = scratch.0.join("alias");
        symlink(&path, &alias).unwrap();
        assert!(read_no_follow(&alias, 64, false).is_err(), "a symlinked final component");
        assert_eq!(read_no_follow(&scratch.0, 64, false).unwrap_err().kind(), io::ErrorKind::InvalidInput, "a directory");
        let fifo = scratch.0.join("fifo");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(made.success());
        let (tx, rx) = mpsc::channel();
        let reader = fifo.clone();
        thread::spawn(move || tx.send(read_no_follow(&reader, 64, false).map_err(|e| e.kind())));
        let got = rx.recv_timeout(Duration::from_secs(5)).expect("a FIFO never hangs the reader");
        assert_eq!(got, Err(io::ErrorKind::InvalidInput), "a FIFO");
    }

    /// A file whose stat says less than it reads (st_size 0, as a /proc file states; or one that grew after the stat) is
    /// past its bound once the bytes read are: an error, in both modes, never the first `max_bytes` of it.
    #[cfg(target_os = "linux")]
    #[test]
    fn read_no_follow_holds_its_bound_on_the_bytes_read_not_the_stat() {
        let status = Path::new("/proc/self/status");
        assert_eq!(fs::metadata(status).unwrap().len(), 0, "the witness states no size");
        assert!(fs::read(status).unwrap().len() > 16);
        for tail in [false, true] {
            let got = read_no_follow(status, 16, tail).map(|(b, _)| b.len());
            assert_eq!(got.map_err(|e| e.kind()), Err(io::ErrorKind::InvalidData), "tail={tail}");
        }
        assert!(read_no_follow(status, 1 << 20, false).unwrap().0.len() > 16, "within its bound it reads whole");
    }

    #[test]
    fn locks_contend_on_same_inode_and_do_not_truncate() {
        let scratch = Scratch::new();
        let path = scratch.0.join("lock");
        fs::write(&path, b"keep").unwrap();
        let held = LockGuard::try_exclusive(&path).unwrap();
        assert_eq!(
            LockGuard::try_exclusive(&path).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            LockGuard::exclusive_until(&path, Instant::now(), POLL)
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        drop(held);
        let _again = LockGuard::try_exclusive(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"keep");
    }

    #[test]
    fn directory_lock_has_no_sidecar_and_rejects_a_symlink() {
        let scratch = Scratch::new();
        let dir = scratch.0.join("dir");
        fs::create_dir(&dir).unwrap();
        let held = LockGuard::dir_until(&dir, Instant::now(), POLL).unwrap();
        assert_eq!(
            LockGuard::dir_until(&dir, Instant::now(), POLL)
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert!(fs::read_dir(&dir).unwrap().next().is_none());
        drop(held);
        // Refused for being a link, not for contention: nothing holds the lock now.
        let alias = scratch.0.join("alias");
        symlink(&dir, &alias).unwrap();
        let refused = LockGuard::dir_until(&alias, Instant::now(), POLL).unwrap_err();
        assert_ne!(refused.kind(), io::ErrorKind::TimedOut);
        let _again = LockGuard::dir_until(&dir, Instant::now(), POLL).unwrap();
    }

    #[test]
    fn publish_replaces_link_not_referent() {
        let scratch = Scratch::new();
        let referent = scratch.0.join("referent");
        let dest = scratch.0.join("dest");
        fs::write(&referent, b"old").unwrap();
        symlink(&referent, &dest).unwrap();
        let refused = LockGuard::try_exclusive(&dest).unwrap_err();
        assert_ne!(refused.kind(), io::ErrorKind::WouldBlock);
        replace_atomic(&dest, b"new", ReplaceOptions { mode: 0o640 }).unwrap();
        assert_eq!(fs::read(&referent).unwrap(), b"old");
        assert!(!fs::symlink_metadata(&dest)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&dest).unwrap(), b"new");
        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let before = synced_replaces();
        let ino = replace_atomic_ino(&dest, b"ino-check", ReplaceOptions { mode: 0o600 }).unwrap();
        assert!(synced_replaces() > before);
        assert_eq!(fs::symlink_metadata(&dest).unwrap().ino(), ino);
        assert_eq!(fs::read(&dest).unwrap(), b"ino-check");
    }

    #[test]
    fn checked_replace_refusal_leaves_the_destination_and_cleans_the_stage() {
        let scratch = Scratch::new();
        let dest = scratch.0.join("dest");
        fs::write(&dest, b"old").unwrap();
        let result = replace_atomic_checked(&dest, b"new", ReplaceOptions { mode: 0o600 }, || {
            let stage = fs::read_dir(&scratch.0)?
                .map(|entry| entry.unwrap().path())
                .find(|path| path != &dest)
                .expect("validation follows staging");
            assert_eq!(fs::read(stage)?, b"new");
            assert_eq!(fs::read(&dest)?, b"old");
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert!(matches!(result, Err(ReplaceError::NotPublished(e)) if e.kind() == io::ErrorKind::PermissionDenied));
        assert_eq!(fs::read(&dest).unwrap(), b"old");
        assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 1);
    }

    #[test]
    fn ordinary_and_checked_replace_publish_beneath_a_stable_parent_link() {
        let scratch = Scratch::new();
        let dir = scratch.0.join("dir");
        let alias = scratch.0.join("alias");
        fs::create_dir(&dir).unwrap();
        symlink(&dir, &alias).unwrap();
        let dest = alias.join("dest");
        let options = ReplaceOptions { mode: 0o600 };
        replace_atomic(&dest, b"ordinary", options).unwrap();
        assert_eq!(fs::read(dir.join("dest")).unwrap(), b"ordinary");
        replace_atomic_checked(&dest, b"checked", options, || Ok(())).unwrap();
        assert_eq!(fs::read(dir.join("dest")).unwrap(), b"checked");
    }

    #[test]
    fn in_place_replace_keeps_the_inode_and_leaves_no_staging() {
        let scratch = Scratch::new();
        let dest = scratch.0.join("config.yaml");
        fs::write(&dest, b"old-content-that-is-longer").unwrap();
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o640)).unwrap();
        let ino = fs::symlink_metadata(&dest).unwrap().ino();
        replace_in_place(&dest, b"new", ReplaceOptions { mode: 0o600 }).unwrap();
        assert_eq!(fs::symlink_metadata(&dest).unwrap().ino(), ino, "the inode a watch holds stays");
        assert_eq!(fs::read(&dest).unwrap(), b"new", "no old tail stands past the new end");
        assert_eq!(fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);
        replace_in_place(&dest, b"a-much-longer-replacement-payload", ReplaceOptions { mode: 0o600 }).unwrap();
        assert_eq!(fs::symlink_metadata(&dest).unwrap().ino(), ino);
        assert_eq!(fs::read(&dest).unwrap(), b"a-much-longer-replacement-payload");
        assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 1, "no temp sibling is left");
        // The control: a rename really does move the inode, so the kept inode above is no accident.
        let renamed = scratch.0.join("renamed.yaml");
        fs::write(&renamed, b"old").unwrap();
        let moved = fs::symlink_metadata(&renamed).unwrap().ino();
        replace_atomic(&renamed, b"new", ReplaceOptions { mode: 0o600 }).unwrap();
        assert_ne!(fs::symlink_metadata(&renamed).unwrap().ino(), moved, "the rename arm must move the inode");
    }

    /// danger: refusal: without the link and directory refusals the write lands on a file that is
    /// not the config's own inode.
    #[test]
    fn in_place_replace_creates_a_missing_file_and_refuses_links_and_dirs() {
        let scratch = Scratch::new();
        let dest = scratch.0.join("fresh.yaml");
        replace_in_place(&dest, b"made", ReplaceOptions { mode: 0o600 }).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"made");
        assert_eq!(fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);
        let referent = scratch.0.join("referent");
        let link = scratch.0.join("link.yaml");
        fs::write(&referent, b"keep").unwrap();
        symlink(&referent, &link).unwrap();
        assert!(replace_in_place(&link, b"new", ReplaceOptions { mode: 0o600 }).is_err(), "a symlink is refused, never written through");
        assert_eq!(fs::read(&referent).unwrap(), b"keep");
        let dir = scratch.0.join("dir.yaml");
        fs::create_dir(&dir).unwrap();
        assert!(replace_in_place(&dir, b"new", ReplaceOptions { mode: 0o600 }).is_err(), "a directory is refused");
    }

    #[test]
    fn held_directory_in_place_replace_keeps_the_inode() {
        let scratch = Scratch::new();
        let held = HeldDirectory::open(&scratch.0).unwrap();
        let dest = scratch.0.join("config.yaml");
        fs::write(&dest, b"held-old").unwrap();
        let ino = fs::symlink_metadata(&dest).unwrap().ino();
        held.replace_in_place(std::ffi::OsStr::new("config.yaml"), b"held-new", ReplaceOptions { mode: 0o600 }).unwrap();
        assert_eq!(fs::symlink_metadata(&dest).unwrap().ino(), ino);
        assert_eq!(fs::read(&dest).unwrap(), b"held-new");
        held.replace_in_place(std::ffi::OsStr::new("fresh.yaml"), b"made", ReplaceOptions { mode: 0o600 }).unwrap();
        assert_eq!(fs::read(scratch.0.join("fresh.yaml")).unwrap(), b"made");
        assert_eq!(fs::metadata(scratch.0.join("fresh.yaml")).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(held.replace_in_place(std::ffi::OsStr::new(".."), b"x", ReplaceOptions { mode: 0o600 }).is_err());
        assert!(held.replace_in_place(std::ffi::OsStr::new("a/b"), b"x", ReplaceOptions { mode: 0o600 }).is_err());
    }

    #[test]
    fn shared_target_follows_only_a_link_to_a_regular_file() {
        let scratch = Scratch::new();
        let (file, dir) = (scratch.0.join("target.json"), scratch.0.join("dir"));
        fs::write(&file, b"{}").unwrap();
        fs::create_dir(&dir).unwrap();
        for (name, to) in [("file-link", &file), ("dir-link", &dir), ("dangling", &scratch.0.join("gone"))] {
            symlink(to, scratch.0.join(name)).unwrap();
        }
        assert_eq!(shared_target(&scratch.0.join("file-link")).unwrap(), fs::canonicalize(&file).unwrap());
        assert_eq!(shared_target(&file).unwrap(), file, "a regular file is its own target");
        let absent = scratch.0.join("absent");
        assert_eq!(shared_target(&absent).unwrap(), absent, "an absent name is created where it is named");
        assert_eq!(shared_target(&scratch.0.join("dir-link")).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(shared_target(&scratch.0.join("dangling")).unwrap(), fs::canonicalize(&scratch.0).unwrap().join("gone"));
    }

    #[test]
    fn shared_target_names_the_absent_file_a_fresh_nodes_link_names() {
        use std::os::unix::net::UnixListener;
        let scratch = Scratch::new();
        let (global, front) = (scratch.0.join("_global"), scratch.0.join("_global/fleetd-front"));
        fs::create_dir_all(global.join(".state")).unwrap();
        fs::create_dir_all(front.join(".state")).unwrap();
        let real_global = fs::canonicalize(&global).unwrap();
        symlink(global.join("registry.json"), front.join("registry.json")).unwrap();
        assert_eq!(shared_target(&front.join("registry.json")).unwrap(), real_global.join("registry.json"),
            "a fresh node's registry link names the global registry, not an error");
        symlink("../../.state/actors.json", front.join(".state/actors.json")).unwrap();
        assert_eq!(shared_target(&front.join(".state/actors.json")).unwrap(), real_global.join(".state/actors.json"),
            "a relative link resolves against its own directory");
        symlink(front.join("registry.json"), scratch.0.join("hop")).unwrap();
        assert_eq!(shared_target(&scratch.0.join("hop")).unwrap(), real_global.join("registry.json"), "a chain of links");
        // Once the writer has made it, the same link names the same file.
        fs::write(global.join("registry.json"), b"{}").unwrap();
        assert_eq!(shared_target(&front.join("registry.json")).unwrap(), real_global.join("registry.json"));

        symlink(global.join("no-dir/registry.json"), scratch.0.join("through-missing-dir")).unwrap();
        assert_eq!(shared_target(&scratch.0.join("through-missing-dir")).unwrap_err().kind(), io::ErrorKind::NotFound);
        symlink(scratch.0.join("loop-b"), scratch.0.join("loop-a")).unwrap();
        symlink(scratch.0.join("loop-a"), scratch.0.join("loop-b")).unwrap();
        assert_eq!(shared_target(&scratch.0.join("loop-a")).unwrap_err().raw_os_error(), Some(libc::ELOOP), "a loop is refused");
        symlink(&global, scratch.0.join("dir-link")).unwrap();
        assert_eq!(shared_target(&scratch.0.join("dir-link")).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let fifo = scratch.0.join("fifo");
        let c = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(fifo.as_os_str())).unwrap();
        #[allow(unsafe_code)] // reason: mkfifo has no std wrapper; a fixture path
        let made = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
        assert_eq!(made, 0);
        symlink(&fifo, scratch.0.join("fifo-link")).unwrap();
        assert_eq!(shared_target(&scratch.0.join("fifo-link")).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let sock = scratch.0.join("sock");
        let _listener = UnixListener::bind(&sock).unwrap();
        symlink(&sock, scratch.0.join("sock-link")).unwrap();
        assert_eq!(shared_target(&scratch.0.join("sock-link")).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn shared_target_refuses_a_dangling_target_that_names_a_directory() {
        let scratch = Scratch::new();
        symlink(scratch.0.join("absent"), scratch.0.join("link2")).unwrap();
        for (name, to) in [
            ("to-link-slash", format!("{}/link2/", scratch.0.display())),
            ("to-absent-slash", format!("{}/absent/", scratch.0.display())),
            ("to-absent-dot", format!("{}/absent/.", scratch.0.display())),
            ("to-absent-dotdot", format!("{}/absent/..", scratch.0.display())),
        ] {
            symlink(&to, scratch.0.join(name)).unwrap();
            let got = shared_target(&scratch.0.join(name));
            assert_eq!(got.as_ref().map_err(io::Error::kind).err(), Some(io::ErrorKind::InvalidInput), "{name} -> {to}: {got:?}");
        }
    }

    #[test]
    fn a_release_during_the_last_poll_is_taken_at_the_deadline() {
        let scratch = Scratch::new();
        let path = scratch.0.join("lock");
        let mut held = Some(LockGuard::try_exclusive(&path).unwrap());
        // The holder lets go once the first look has met it. The poll outlasts the window, so the only retry is the one at
        // the deadline.
        let mut looks = 0;
        let got = wait_lock_with(
            &path,
            open_lock_file,
            Instant::now() + Duration::from_millis(120),
            Duration::from_secs(60),
            || {
                looks += 1;
                drop(held.take());
            },
        );
        assert!(got.is_ok(), "{got:?}");
        assert_eq!(looks, 1, "one look met the holder");
        assert_eq!(
            LockGuard::exclusive_until(&path, Instant::now(), Duration::ZERO)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn a_lock_on_an_unlinked_inode_is_not_granted() {
        let scratch = Scratch::new();
        let path = scratch.0.join("entry.lock");
        let held = LockGuard::try_exclusive(&path).unwrap();
        let (tx, rx) = mpsc::channel();
        let waiter_path = path.clone();
        let mut notify = Some(tx);
        let waiter = thread::spawn(move || {
            wait_lock_with(
                &waiter_path,
                open_lock_file,
                Instant::now() + Duration::from_millis(250),
                POLL,
                move || {
                    if let Some(tx) = notify.take() {
                        let _ = tx.send(());
                    }
                },
            )
        });
        rx.recv().unwrap();
        fs::remove_file(&path).unwrap();
        let successor = LockGuard::try_exclusive(&path).unwrap();
        drop(held);
        let got = waiter.join().unwrap();
        assert_eq!(got.unwrap_err().kind(), io::ErrorKind::TimedOut);
        drop(successor);
    }

    #[test]
    fn name_check_error_unlocks_even_with_a_duplicated_fd() {
        let scratch = Scratch::new();
        let path = scratch.0.join("metadata-error.lock");
        let guard = LockGuard::try_exclusive(&path).unwrap();
        let duplicate = guard._file.try_clone().unwrap();
        let err = guard.if_named(Path::new("invalid\0path")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let reopened = LockGuard::try_exclusive(&path);
        assert!(reopened.is_ok(), "name check error left the lock held");
        drop(duplicate);
    }

    #[test]
    fn inherited_lock_fences_an_exec_child_until_it_exits() {
        use std::process::Stdio;

        let scratch = Scratch::new();
        let path = scratch.0.join("follow.lock");
        let lock = InheritedLock::try_exclusive(&path).unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exec /bin/cat >/dev/null"])
            .stdin(Stdio::piped());
        let mut child = lock.spawn_holding(cmd).unwrap();
        drop(lock);

        // The child cannot finish until we close its input. Reap it before asserting,
        // so a regression cannot leave the fixture's child waiting.
        let while_child_holds = LockGuard::try_exclusive(&path).map(drop);
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        assert_eq!(
            while_child_holds.unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let _reacquired =
            LockGuard::exclusive_until(&path, Instant::now() + Duration::from_secs(1), POLL)
                .expect("the last child closed its copy of the lock");
    }

    #[test]
    fn dropping_an_inherited_lock_it_never_lent_unlocks_even_with_a_forked_copy() {
        // A sibling thread's fork() between this guard's lock and its drop leaves the child a copy of the open file
        // description until that child execs; try_clone makes that copy here, deterministically. Never lent to a
        // spawn_holding child, the guard's drop must release the lock all the same.
        let scratch = Scratch::new();
        let path = scratch.0.join("follow.lock");
        let lock = InheritedLock::try_exclusive(&path).unwrap();
        let forked_copy = lock.0.try_clone().unwrap();
        drop(lock);
        let reopened = InheritedLock::try_exclusive(&path);
        assert!(reopened.is_ok(), "a dropped, never lent InheritedLock stayed held by a forked copy: {reopened:?}");
        drop(forked_copy);
    }

    #[test]
    fn dropping_lock_guard_unlocks_even_with_inherited_fd() {
        // On Unix, a concurrent thread's fork()..execve() briefly duplicates every
        // open fd onto the same open file description. Dropping LockGuard must
        // explicitly unlock(2) the open file description rather than relying on
        // close(2) alone, otherwise immediate reopen fails with WouldBlock.
        let scratch = Scratch::new();
        let path = scratch.0.join("fabd.lock");
        let guard = LockGuard::try_exclusive(&path).unwrap();
        let inherited = guard._file.try_clone().unwrap();
        drop(guard);
        let reopened = LockGuard::try_exclusive(&path);
        assert!(
            reopened.is_ok(),
            "reopen failed while inherited fd alive: {reopened:?}"
        );
        drop(reopened);
        drop(inherited);

        let dir = scratch.0.join("dir");
        fs::create_dir(&dir).unwrap();
        let dir_guard = LockGuard::dir_until(&dir, Instant::now(), POLL).unwrap();
        let inherited_dir = dir_guard._file.try_clone().unwrap();
        drop(dir_guard);
        let reopened_dir = LockGuard::dir_until(&dir, Instant::now(), POLL);
        assert!(
            reopened_dir.is_ok(),
            "dir reopen failed while inherited fd alive: {reopened_dir:?}"
        );
        drop(reopened_dir);
        drop(inherited_dir);
    }

    #[test]
    fn held_directory_read_dir_and_mkdirat_work_without_proc() {
        let scratch = Scratch::new();
        let real = fs::canonicalize(&scratch.0).unwrap();
        let held = HeldDirectory::open(&real).unwrap();

        let sub = held.open_or_create_dir_child(std::ffi::OsStr::new("nested")).unwrap();
        assert!(real.join("nested").is_dir());
        // Calling again opens the existing directory.
        let sub_again = held.open_or_create_dir_child(std::ffi::OsStr::new("nested")).unwrap();
        assert_eq!(sub.stat().unwrap().ino, sub_again.stat().unwrap().ino);
        // Refuses non-plain names and symlinks.
        assert_eq!(
            held.open_or_create_dir_child(std::ffi::OsStr::new("../escape"))
                .err()
                .expect("must refuse traversal")
                .kind(),
            io::ErrorKind::InvalidInput
        );
        symlink(real.join("nested"), real.join("sym_dir")).unwrap();
        assert!(held.open_or_create_dir_child(std::ffi::OsStr::new("sym_dir")).is_err());

        fs::write(real.join("file.txt"), b"hello").unwrap();

        let mut seen = std::collections::BTreeMap::new();
        for entry in held.read_dir().unwrap() {
            let entry = entry.unwrap();
            let ft = entry.file_type().unwrap();
            seen.insert(
                entry.file_name().to_string_lossy().into_owned(),
                (ft.is_dir(), ft.is_file(), ft.is_symlink()),
            );
        }
        assert_eq!(seen.get("nested"), Some(&(true, false, false)));
        assert_eq!(seen.get("file.txt"), Some(&(false, true, false)));
        assert_eq!(seen.get("sym_dir"), Some(&(false, false, true)));
        assert_eq!(seen.len(), 3, "must skip . and ..: {seen:?}");

        // Also works on a readable child descriptor returned by open_dir_child.
        fs::write(real.join("nested/inner"), b"x").unwrap();
        let inner: Vec<_> = sub
            .read_dir()
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(inner, vec!["inner"]);
    }

    #[test]
    fn replace_in_open_dir_publishes_replaces_symlinks_and_cleans_stage() {
        let scratch = Scratch::new();
        let dir = open_directory(&scratch.0).unwrap();
        let referent = scratch.0.join("referent");
        fs::write(&referent, b"keep").unwrap();
        symlink(&referent, scratch.0.join("target")).unwrap();

        let before = synced_replaces();
        replace_in_open_dir(&dir, std::ffi::OsStr::new("target"), b"fresh", ReplaceOptions { mode: 0o640 }).unwrap();
        assert!(synced_replaces() > before);
        assert_eq!(fs::read(&referent).unwrap(), b"keep");
        assert!(!fs::symlink_metadata(scratch.0.join("target")).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(scratch.0.join("target")).unwrap(), b"fresh");
        assert_eq!(fs::metadata(scratch.0.join("target")).unwrap().permissions().mode() & 0o777, 0o640);

        // Renaming over a directory fails NotPublished and cleans up the staged temp file.
        fs::create_dir(scratch.0.join("sub")).unwrap();
        assert!(matches!(
            replace_in_open_dir(&dir, std::ffi::OsStr::new("sub"), b"nope", ReplaceOptions { mode: 0o600 }),
            Err(ReplaceError::NotPublished(_))
        ));
        let names: Vec<_> = fs::read_dir(&scratch.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!names.iter().any(|n| n.ends_with(".tmp")), "leftover temp file: {names:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn capture_opened_bounds_read_to_stat_size_plus_one() {
        use std::io::Seek;

        let status = Path::new("/proc/self/status");
        assert_eq!(fs::metadata(status).unwrap().len(), 0);
        assert!(fs::read(status).unwrap().len() > 64);
        let opened = open_no_follow(status, OpenOptions::new().read(true), true).unwrap();
        let mut dup = opened.try_clone().unwrap();
        let err = capture_opened(status, opened).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        let pos = dup.stream_position().unwrap();
        assert!(
            pos <= 1,
            "capture_opened read {pos} bytes past st_size=0 instead of stopping at st_size + 1"
        );
    }

    #[test]
    fn statvfs_space_saturates_on_block_count_overflow() {
        assert_eq!(
            space_from_statvfs_fields(4096, 4096, u64::MAX / 2, u64::MAX / 2, 100, 50),
            Space {
                total: u64::MAX,
                avail: u64::MAX,
                files: 100,
                files_avail: 50,
            }
        );
        assert_eq!(
            space_from_statvfs_fields(0, 512, 10, 4, 7, 3),
            Space {
                total: 5120,
                avail: 2048,
                files: 7,
                files_avail: 3,
            }
        );
        assert_eq!(
            space_from_statvfs_fields(0, 0, 10, 4, 7, 3),
            Space {
                total: 10,
                avail: 4,
                files: 7,
                files_avail: 3,
            }
        );
    }
}

