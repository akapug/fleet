//! A room: a detached checkout of one commit in the repository's peek area (`<root>-wt/peeks/<name>-<random>`), let go when
//! this drops. What the land service needs a working tree for, and must never do in a checkout a seat works in, it does here:
//! a batch's patch member, a pull request's status reader, and a held ticket whose own checkout moved on.

use super::{git, project_root, random16, realpath};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) struct Room {
    root: PathBuf,
    path: PathBuf,
    bound: Duration,
}

impl Room {
    /// `commit` checked out for `name`, from the repository `where_` is in. No hook of the repository runs for the checkout.
    pub(super) fn open(where_: &Path, name: &str, commit: &str, bound: Duration, said_chars: usize) -> Result<Room, String> {
        let root = realpath(&project_root(where_));
        let path = PathBuf::from(format!("{}-wt", root.to_string_lossy().trim_end_matches('/')))
            .join("peeks")
            .join(format!("{name}-{}", fleetd_infra::crypto::hex_encode(&random16())));
        if let Some(parent) = path.parent() {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent).map_err(|e| format!("cannot make {}: {e}", parent.display()))?;
        }
        let room = Room { root, path, bound };
        let at = room.path.to_string_lossy().into_owned();
        let added = git::run(&room.root, &["-c", "core.hooksPath=/dev/null", "worktree", "add", "-q", "--detach", &at, commit], bound, &[]);
        if !added.ok() {
            return Err(format!("its room did not check {} out: {}", git::short(commit), added.said(said_chars)));
        }
        Ok(room)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        let at = self.path.to_string_lossy().into_owned();
        git::run(&self.root, &["worktree", "remove", "--force", &at], self.bound, &[]);
        if self.path.exists() {
            let _ = std::fs::remove_dir_all(&self.path);
        }
        git::run(&self.root, &["worktree", "prune"], self.bound, &[]);
    }
}
