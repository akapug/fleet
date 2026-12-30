//! Spare rooms. A lane room is a whole tree, and git writes all of it for every claim: 316 MB each here, 183 GB a day. A room
//! that goes back with its lane on the trunk and nothing in it but the trunk's files is kept aside instead of deleted, and
//! the next claim takes those files and writes only what differs.
//!
//! Only the files and git's index of them are kept, in the common git directory (`spare-rooms/`). The room's registration
//! goes as before, so its branch, reflog, config and lock never reach the next lane. [`aside`] runs after every proof
//! [`crate::retire`] makes, and wants more: a file git does not track, ignored or not, an empty folder, or a file git is
//! told to look past, and git removes the room as before. [`fill`] asks the same again of the filled room; an answer that is not clean empties it and git
//! fills it anew.

use crate::git::{Git, How};
use crate::retire::{Cx, Snap};
use fleetd_infra::fs::LockGuard;
use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const HOME: &str = "spare-rooms";
/// A slot being filled or emptied; one an hour old without a live holder was left by a process that ended in between.
const OPEN: &str = "open";
/// A slot somebody wrote in after its room went back: nobody's to delete, and it takes a place under the setting.
const WRITTEN: &str = "written";
/// Per-slot flock(2) file held across every open transition (`aside` and `take` -> `fill`/`ready`).
const LOCK: &str = "lock";
const LEFT: Duration = Duration::from_secs(3600);

/// Refresh a directory's mtime in safe Rust without leaving any entry behind.
fn touch_dir(dir: &Path) {
    let probe = dir.join(".touch");
    if std::fs::File::create(&probe).is_ok() {
        let _ = std::fs::remove_file(&probe);
    }
}

/// Whether `tree` holds the files of git's index as they are in git, and nothing else at all: no file the index does not
/// name, no changed file, and no file git is told to look past (skip-worktree or assume-unchanged), which could be
/// anybody's while git calls the room clean. With `sparse`, a skip-worktree entry with nothing at its path passes: that
/// is a folder the checkout leaves out, and there is nothing of anybody's there. The index is the room's own, held
/// against its commit, or `index`, whose room is gone.
fn exact(git: &Git, git_dir: &Path, tree: &Path, index: Option<&Path>, sparse: bool) -> bool {
    let (at, top) = (format!("--git-dir={}", git_dir.display()), format!("--work-tree={}", tree.display()));
    let named = index.map(|i| i.to_string_lossy().into_owned());
    let env: Vec<(&str, &str)> = named.iter().map(|i| ("GIT_INDEX_FILE", i.as_str())).collect();
    let how = How { read: true, raw: true, unset: &crate::vcs::SELECTION_ENV, env: &env, ..How::default() };
    let ask = |words: &[&str]| {
        let ran = git.call(tree, &[&[at.as_str(), top.as_str()], words].concat(), how);
        (ran.ok() && ran.err.is_empty()).then_some(ran.out)
    };
    let changed: &[&str] = match index {
        None => &["status", "--porcelain", "-z", "--untracked-files=no"],
        Some(_) => &["diff", "--no-ext-diff", "--no-textconv", "--name-only", "-z"],
    };
    let none = |words: &[&str]| ask(words).is_some_and(|out| out.is_empty());
    let gone = |file: &str| tree.join(file).symlink_metadata().is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
    let plain = |out: String| {
        !out.is_empty() && out.split_terminator('\0').all(|entry| entry.starts_with("H ") || sparse && entry.strip_prefix("S ").is_some_and(gone))
    };
    ask(&["ls-files", "-v", "-z"]).is_some_and(plain) && none(&["ls-files", "--others", "--directory", "-z"]) && none(changed)
}

/// Whether a slot still holds what was put in it. Between a room's end and the next claim nobody owns the files, and a
/// program that still had the folder open may have written there.
fn whole(git: &Git, common: &Path, slot: &Path) -> bool {
    let (tree, index) = (slot.join("tree"), slot.join("index"));
    tree.is_dir() && index.is_file() && exact(git, common, &tree, Some(&index), true)
}

/// A room's files, renamed out of its place.
pub struct Aside {
    slot: PathBuf,
    _lock: LockGuard,
}

/// A spare slot claimed by [`take`], holding an exclusive lock so concurrent [`aside`] passes never reap it as orphaned.
pub struct Taken {
    slot: PathBuf,
    _lock: LockGuard,
}

impl Deref for Taken {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.slot
    }
}

/// Rename a proven room's files into a slot; None where the room is no spare, and it stands where it stood. Err is a room
/// that could not go back to its place: it is not removed, and the words say where its files are.
pub fn aside(cx: &Cx, snap: &Snap) -> Result<Option<Aside>, String> {
    let home = snap.common.join(HOME);
    if cx.st.retire.spare_rooms == 0 || std::fs::create_dir_all(&home).is_err() {
        return Ok(None);
    }
    let Ok(slots) = std::fs::read_dir(&home) else { return Ok(None) };
    let mut held = 0;
    for slot in slots.flatten().map(|e| e.path()) {
        let age = std::fs::metadata(&slot).and_then(|m| m.modified()).ok().and_then(|at| at.elapsed().ok());
        if slot.extension().is_some_and(|e| e == OPEN) && age.is_some_and(|age| age > LEFT) {
            match LockGuard::try_exclusive(&slot.join(LOCK)) {
                Ok(_reap) => {
                    if whole(&cx.git, &snap.common, &slot) {
                        let _ = std::fs::remove_dir_all(&slot);
                        continue;
                    }
                    let _ = std::fs::rename(&slot, slot.with_extension(WRITTEN));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => {}
            }
        }
        held += 1;
    }
    if held >= cx.st.retire.spare_rooms || !exact(&cx.git, &snap.admin, &snap.path, None, true) {
        return Ok(None);
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let slot = home.join(format!("{now:020}.{OPEN}"));
    if std::fs::create_dir(&slot).is_err() {
        return Ok(None);
    }
    let Ok(lock) = LockGuard::try_exclusive(&slot.join(LOCK)) else {
        let _ = std::fs::remove_dir_all(&slot);
        return Ok(None);
    };
    // A link, so the index keeps the time git judges its files by.
    let moved = std::fs::hard_link(snap.admin.join("index"), slot.join("index")).and_then(|()| std::fs::rename(&snap.path, slot.join("tree")));
    let aside = Aside { slot, _lock: lock };
    if moved.is_err() {
        let _ = std::fs::remove_dir_all(&aside.slot);
        return Ok(None);
    }
    // What was written while it moved is work: the room goes back, and git's own removal judges it.
    if !exact(&cx.git, &snap.admin, &aside.slot.join("tree"), None, true) {
        aside.back(snap)?;
        return Ok(None);
    }
    Ok(Some(aside))
}

impl Aside {
    /// The registration is gone: the files are any claim's.
    pub fn keep(self) {
        // One that does not become ready stays open, and the pass above judges it an hour later.
        if std::fs::remove_file(self.slot.join("tree/.git")).is_ok() {
            ready(&self.slot);
        }
    }

    /// The registration stands: the files go back to their place.
    pub fn back(&self, snap: &Snap) -> Result<(), String> {
        std::fs::rename(self.slot.join("tree"), &snap.path)
            .map_err(|e| format!("the room could not go back to its place ({e}); its files are in {}/tree", self.slot.display()))?;
        let _ = std::fs::remove_dir_all(&self.slot);
        Ok(())
    }
}

/// An open slot is any claim's again.
pub fn ready(slot: &Path) {
    let _ = std::fs::rename(slot, slot.with_extension(""));
}

/// The newest spare of the repository that is still whole, now this claim's alone. One somebody wrote in is never used and
/// never deleted: it is set apart, and a note says where.
pub fn take(git: &Git, common: &Path, notes: &mut Vec<String>) -> Option<Taken> {
    let mut slots: Vec<PathBuf> = std::fs::read_dir(common.join(HOME)).ok()?.flatten().map(|e| e.path()).filter(|p| p.extension().is_none()).collect();
    slots.sort();
    slots.into_iter().rev().find_map(|slot| {
        let lock = LockGuard::try_exclusive(&slot.join(LOCK)).ok()?;
        let mine = slot.with_extension(OPEN);
        std::fs::rename(&slot, &mine).ok()?;
        touch_dir(&mine);
        if whole(git, common, &mine) {
            return Some(Taken { slot: mine, _lock: lock });
        }
        let apart = slot.with_extension(WRITTEN);
        let at = if std::fs::rename(&mine, &apart).is_ok() { apart } else { mine };
        notes.push(format!("fab work: NOTE a landed room was written in after it went back; its files are kept in {}/tree, and this room was made without them", at.display()));
        None
    })
}

/// Fill a room made with `--no-checkout` from `slot`, which [`take`] read whole, or, where that does not end in exactly its
/// commit, from nothing. `sparse` is the `git sparse-checkout set` words of a room that leaves folders out, set before git
/// reads the commit in, so it writes none of them; empty for a whole room.
pub fn fill(git: &Git, room: &Path, slot: &Path, sparse: &[&str]) -> Result<(), String> {
    let admin = crate::vcs::gitdir_of(room).ok_or("the new room's .git file does not read")?;
    let dot = fleetd_infra::fs::read_regular(&room.join(".git")).map_err(|e| e.to_string())?;
    let read_in = || git.run(room, &["read-tree", "--reset", "-u", "HEAD"]);
    let place = || -> io::Result<()> {
        std::fs::write(slot.join("tree/.git"), &dot)?;
        std::fs::rename(slot.join("index"), admin.join("index"))?;
        std::fs::remove_file(room.join(".git"))?;
        std::fs::remove_dir(room)?;
        std::fs::rename(slot.join("tree"), room)
    };
    let lean = || sparse.is_empty() || git.run(room, sparse).ok();
    let filled = place().is_ok() && lean() && read_in().ok() && exact(git, &admin, room, None, !sparse.is_empty());
    let _ = std::fs::remove_dir_all(slot);
    if filled {
        return Ok(());
    }
    let empty = || -> io::Result<()> {
        if room.exists() {
            std::fs::remove_dir_all(room)?;
        }
        std::fs::create_dir(room)?;
        std::fs::write(room.join(".git"), &dot)?;
        match std::fs::remove_file(admin.join("index")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    };
    empty().map_err(|e| e.to_string())?;
    let ran = read_in();
    if ran.ok() { Ok(()) } else { Err(ran.err) }
}
