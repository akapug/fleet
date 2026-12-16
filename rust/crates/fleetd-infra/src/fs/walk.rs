//! Bounded-fd iterative directory stack built on [`HeldDirectory`].
//!
//! Keeps at most `max_open` directory descriptors open simultaneously (evicting shallowest interior
//! ancestors when descending past `max_open` or on `EMFILE`/`ENFILE`), verifies live `".."` custody
//! (`dev`, `ino`, and Linux `mnt_id` when available) up to the pinned root (and optional outer
//! anchor) before mutations, and reopens evicted parents via `openat(child, "..")` with mandatory
//! `(dev, ino, mnt_id)` verification.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::PathBuf;

use super::{at, EntryStat, HeldDirectory};

struct Frame {
    name: OsString, display: PathBuf, dev: u64, ino: u64,
    mnt_id: Option<u64>, dir: Option<HeldDirectory>, children: Vec<OsString>,
}

/// Iterative fd-pinned directory traversal stack with bounded open descriptors and live `..` checks.
pub struct DirStack {
    root_parent: HeldDirectory, root_dev: u64, root_ino: u64, root_mnt_id: Option<u64>,
    /// Optional expected `(dev, ino, mnt_id)` of `root_parent`'s own parent (e.g., approved trash
    /// `root_fd` when `root_parent` is a direct pass subdirectory inside `root_fd`).
    root_anchor: Option<(u64, u64, Option<u64>)>,
    /// When `Some(uid)`, every pinned directory and ancestor must be owned by `uid` and not world-writable.
    write_uid: Option<u32>,
    frames: Vec<Frame>, open_count: usize, max_open: usize,
}

impl DirStack {
    /// Create a stack anchored at `root_parent` (never evicted), capping nested open dir fds to `max_open` (>= 2).
    pub fn new(root_parent: HeldDirectory, max_open: usize) -> io::Result<Self> {
        let st = root_parent.stat()?;
        Ok(Self {
            root_parent, root_dev: st.dev, root_ino: st.ino, root_mnt_id: st.mnt_id,
            root_anchor: None, write_uid: None, frames: Vec::new(), open_count: 0, max_open: max_open.max(2),
        })
    }
    /// Require `root_parent`'s live `".."` to remain `(parent_dev, parent_ino, parent_mnt_id)` on every check.
    pub fn with_root_anchor(mut self, parent_dev: u64, parent_ino: u64, parent_mnt_id: Option<u64>) -> Self {
        self.root_anchor = Some((parent_dev, parent_ino, parent_mnt_id)); self
    }
    /// Require write custody (`uid == expected_uid`, not world-writable) on `root_parent`, `root_anchor`,
    /// and every directory along the traversal stack.
    pub fn with_write_custody(mut self, expected_uid: u32) -> Self { self.write_uid = Some(expected_uid); self }
    pub fn is_empty(&self) -> bool { self.frames.is_empty() }
    pub fn root_parent(&self) -> &HeldDirectory { &self.root_parent }
    /// Borrow the active directory descriptor (top frame when non-empty, else `root_parent`).
    pub fn active_dir(&self) -> &HeldDirectory { self.frames.last().and_then(|f| f.dir.as_ref()).unwrap_or(&self.root_parent) }
    pub fn push(&mut self, name: OsString, display: PathBuf, st: EntryStat, dir: HeldDirectory, children: Vec<OsString>) {
        self.frames.push(Frame { name, display, dev: st.dev, ino: st.ino, mnt_id: st.mnt_id, dir: Some(dir), children });
        self.open_count += 1;
    }
    /// Pop the next child name from the top frame along with `(child_display, parent_display)`.
    pub fn next_entry(&mut self) -> Option<(OsString, PathBuf, PathBuf)> {
        let top = self.frames.last_mut()?;
        let name = top.children.pop()?;
        let child = top.display.join(&name);
        Some((name, child, top.display.clone()))
    }

    fn check_stat_custody(&self, st: &EntryStat, exp_dev: u64, exp_ino: u64, exp_mnt: Option<u64>) -> io::Result<()> {
        if !st.is_dir() || !st.matches_mount(exp_dev, exp_mnt) || st.ino != exp_ino {
            return Err(io::Error::other("directory moved outside custody"));
        }
        if self.write_uid.is_some_and(|uid| !st.has_write_custody(uid)) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "directory lacks write custody (foreign owner or world-writable)"));
        }
        Ok(())
    }

    /// Verify live parent custody (`".."` `(dev, ino, mnt_id)`) and write custody (when enabled)
    /// for every frame from top up to `root_parent` (and `root_anchor`, if set), including across
    /// any evicted interior frames.
    pub fn verify_custody(&self) -> io::Result<()> {
        self.check_stat_custody(&self.root_parent.stat()?, self.root_dev, self.root_ino, self.root_mnt_id)?;
        if let Some((adev, aino, amnt)) = self.root_anchor {
            self.root_parent.verify_parent_custody(adev, aino, amnt, self.write_uid)?;
        }
        let Some(top) = self.frames.last() else { return Ok(()) };
        if let Some(dir) = top.dir.as_ref() {
            self.check_stat_custody(&dir.stat()?, top.dev, top.ino, top.mnt_id)?;
        }
        for i in (0..self.frames.len()).rev() {
            let (exp_dev, exp_ino, exp_mnt) = if i == 0 {
                (self.root_dev, self.root_ino, self.root_mnt_id)
            } else {
                (self.frames[i - 1].dev, self.frames[i - 1].ino, self.frames[i - 1].mnt_id)
            };
            let Some(dir) = self.frames[i].dir.as_ref() else { continue };
            if i > 0 && self.frames[i - 1].dir.is_none() {
                // Walk the contiguous evicted prefix `frames[0..i]` up to `root_parent` using one O_PATH fd.
                let mut cur = dir.open_parent_path()?;
                self.check_stat_custody(&at::fstat(&cur)?, exp_dev, exp_ino, exp_mnt)?;
                for j in (1..i).rev() {
                    cur = at::open_dotdot_path(&cur)?;
                    self.check_stat_custody(&at::fstat(&cur)?, self.frames[j - 1].dev, self.frames[j - 1].ino, self.frames[j - 1].mnt_id)?;
                }
                self.check_stat_custody(&at::fstatat_dotdot(&cur)?, self.root_dev, self.root_ino, self.root_mnt_id)?;
                break;
            }
            dir.verify_parent_custody(exp_dev, exp_ino, exp_mnt, self.write_uid)?;
        }
        Ok(())
    }

    /// Verify full pinned custody (every ancestor's `..`, mount identity, and write custody),
    /// re-stat the target child immediately prior to `unlinkat`, and unlink only if its
    /// `(dev, ino, mnt_id, is_dir)` still matches.
    pub fn unlink_verified(&self, name: &OsStr, expected_dev: u64, expected_ino: u64, expected_mnt_id: Option<u64>, is_dir: bool) -> io::Result<()> {
        self.verify_custody()?;
        let dir = self.active_dir();
        let cur = dir.stat_child(name)?;
        if !cur.matches_mount(expected_dev, expected_mnt_id) || cur.ino != expected_ino || cur.is_dir() != is_dir {
            return Err(io::Error::other("entry changed before unlink"));
        }
        dir.unlink_child(name, is_dir)
    }

    fn evict_one(&mut self) -> bool {
        let Some(slot) = self.frames.len().checked_sub(1).and_then(|n| self.frames[..n].iter_mut().find(|f| f.dir.is_some())) else { return false };
        slot.dir = None;
        self.open_count -= 1;
        true
    }

    /// Open a child directory beneath the top frame, evicting shallowest interior fds to stay within `max_open`
    /// and retrying on `EMFILE`/`ENFILE` while an interior ancestor can be evicted.
    pub fn open_child_dir<F: FnMut(&HeldDirectory) -> io::Result<HeldDirectory>>(&mut self, mut open: F) -> io::Result<HeldDirectory> {
        while self.open_count >= self.max_open && self.evict_one() {}
        loop {
            let top = self.frames.last().and_then(|f| f.dir.as_ref()).ok_or_else(|| io::Error::other("empty dir stack"))?;
            match open(top) {
                Err(e) if matches!(e.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) && self.evict_one() => continue,
                other => return other,
            }
        }
    }

    /// Pop the finished top directory after verifying its parent link, reopening its evicted parent via
    /// verified `..` if needed, closing the child descriptor, and verifying full stack custody before
    /// returning `(name, display, dev, ino, mnt_id)`.
    pub fn pop_dir(&mut self) -> io::Result<(OsString, PathBuf, u64, u64, Option<u64>)> {
        let mut done = self.frames.pop().ok_or_else(|| io::Error::other("empty dir stack"))?;
        let child_dir = done.dir.take().ok_or_else(|| io::Error::other("top frame missing open dir"))?;
        self.open_count -= 1;
        if let Some(parent) = self.frames.last_mut() {
            if parent.dir.is_none() {
                parent.dir = Some(child_dir.open_parent_verified(parent.dev, parent.ino, parent.mnt_id)?);
                self.open_count += 1;
            } else {
                child_dir.verify_parent_custody(parent.dev, parent.ino, parent.mnt_id, self.write_uid)?;
            }
        } else {
            child_dir.verify_parent_custody(self.root_dev, self.root_ino, self.root_mnt_id, self.write_uid)?;
        }
        drop(child_dir);
        self.verify_custody()?;
        Ok((done.name, done.display, done.dev, done.ino, done.mnt_id))
    }
}
