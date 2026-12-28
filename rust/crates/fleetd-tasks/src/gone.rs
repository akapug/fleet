//! The folder a lane's room leaves behind for a day.

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use fleetd_infra::fs::GONE_ROOM as MARK;

/// What the mark says, word for word.
fn note(lane: &str) -> String {
    format!("The room of lane/{lane} was taken away; its branch is kept if it was not on the trunk. fab work claim {lane} makes a room here again.\n")
}

/// Leave the folder at `room`, a lane room of `root` that was just taken away; whole at once, and never over what stands there.
/// Nothing is left where git would find a repository further up, which is the harm itself. A folder that could not be made is
/// no failure of the removal.
pub fn leave(root: &Path, room: &Path, hours: u64) {
    let (Some(rooms), Some(name)) = (room.parent(), room.file_name()) else { return };
    if hours == 0 || crate::retire::kind(root, room) != Some("lane") || rooms.ancestors().any(|dir| !crate::retire::absent(&dir.join(".git"))) {
        return;
    }
    let made = rooms.join(format!("{MARK}-{}-{}", std::process::id(), name.to_string_lossy()));
    if std::fs::create_dir(&made).is_err() {
        return;
    }
    let held = std::fs::write(made.join(MARK), note(&name.to_string_lossy())).and_then(|()| {
        let rooms = fleetd_infra::fs::HeldDirectory::open(rooms)?;
        rooms.rename_child_noreplace(made.file_name().unwrap_or_default(), &rooms, name)
    });
    if held.is_err() {
        let _ = std::fs::remove_file(made.join(MARK)).and_then(|()| std::fs::remove_dir(&made));
    }
}

/// Whether `path` is such a folder: a folder, no link, with the mark as it was written and nothing else in it.
pub fn is(path: &Path) -> bool {
    let ours = |said: &str| said.strip_prefix("The room of lane/").and_then(|rest| rest.split_once(" was taken away;")).is_some_and(|(lane, _)| said == note(lane));
    fleetd_infra::filecache::read_bounded(&path.join(MARK), 4096).is_ok_and(|said| std::str::from_utf8(&said).is_ok_and(ours))
        && std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
        && std::fs::read_dir(path).is_ok_and(|held| held.take(2).count() == 1)
}

/// Whether no room stands at `path`: nothing does, or such a folder.
pub fn went(path: &Path) -> bool {
    !path.exists() || is(path)
}

/// Remove such a folder; anything else stays as it is, also what came in while it went.
pub fn take(path: &Path) -> bool {
    is(path) && std::fs::remove_file(path.join(MARK)).and_then(|()| std::fs::remove_dir(path)).is_ok()
}

/// The folders under `rooms` whose time is over at `now_s`.
pub fn over(rooms: &Path, hours: u64, now_s: i64) -> Vec<PathBuf> {
    let old = |path: &PathBuf| {
        let at = std::fs::symlink_metadata(path.join(MARK)).ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        (now_s - at.as_secs() as i64 >= hours as i64 * 3600 && is(path)).then_some(())
    };
    std::fs::read_dir(rooms).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| old(p).is_some()).collect()
}
