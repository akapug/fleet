//! The estate's git administration, read from the files git itself writes, with no git process.
//!
//! The rules, and why each is what it is:
//!   * the link is never followed: `symlink_metadata`, then `read_no_follow`, so a symlinked or a FIFO `.git` reads
//!     as no checkout rather than as one. This is the stricter of the two readings that stood here, and it is the one
//!     `vcs` and `gitfiles` already took.
//!   * a relative name resolves against the directory that wrote it and is then canonicalized, so the answer is one
//!     absolute path however the caller spelled its input.
//!   * `commondir` empty or absent is the admin's own dir. When it names a dir, that dir is canonicalized: callers
//!     compare and print the common dir (`vcs::common_of` through `commitproof::same_repo`, `peek`, the census row's
//!     `common`), and an unresolved `../..` would make one repo read as two.
//!   * a gitdir that reads as no checkout at all answers `None`, never a path that cannot be read.

use std::path::{Path, PathBuf};

/// How much of a `.git` link file or `commondir` file is read. Git writes one line each; the bound only keeps a
/// nonsense file from costing a whole read.
const NAME_BYTES: u64 = 64 * 1024;

/// A checkout's gitdir from its `.git` (a directory, or a file naming one), with no git process. `None` when the
/// checkout has no `.git`, or when its `.git` is not a directory or a regular file.
pub fn gitdir_of(top: &Path) -> Option<PathBuf> {
    let dot = top.join(".git");
    let meta = std::fs::symlink_metadata(&dot).ok()?;
    if meta.is_dir() {
        return std::fs::canonicalize(&dot).ok();
    }
    if !meta.is_file() {
        return None;
    }
    let (bytes, _) = fleetd_infra::fs::read_no_follow(&dot, NAME_BYTES, false).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let named = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    let named = if named.is_empty() { return None } else { top.join(named) };
    std::fs::canonicalize(&named).ok()
}

/// `None` when the checkout reads as no gitdir, or when its `commondir` cannot be read or named a dir that is not
/// there. A `commondir` that is absent names the gitdir itself.
pub fn git_dirs(top: &Path) -> Option<(PathBuf, PathBuf)> {
    let gitdir = gitdir_of(top)?;
    let commondir = commondir_of(&gitdir);
    Some((gitdir, commondir))
}

/// The common dir of the admin at `gitdir`: what its `commondir` names, or `gitdir` itself when there is none.
///
/// A `commondir` that cannot be read, is empty, or names a dir that is not there, is the admin's own dir — the same
/// answer a checkout with no `commondir` at all gets, so a broken admin never answers a path nothing can be read from.
pub fn commondir_of(gitdir: &Path) -> PathBuf {
    let dot = gitdir.join("commondir");
    match fleetd_infra::fs::read_no_follow(&dot, NAME_BYTES, false) {
        Ok((bytes, _)) => {
            let rel = String::from_utf8_lossy(&bytes).trim().to_owned();
            std::fs::canonicalize(gitdir.join(rel)).unwrap_or_else(|_| gitdir.to_path_buf())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => gitdir.to_path_buf(),
        Err(_) => gitdir.to_path_buf(),
    }
}

/// Is `t` a full object id as git prints one: lower-case hex, exactly 40 characters (SHA-1) or 64 (SHA-256), and
/// nothing else. A short id, an upper-case one, or one of any other width is not.
pub fn oid(t: &str) -> bool {
    fleetd_infra::crypto::is_full_sha(t)
}

/// One reflog line's header, taken apart once: the epoch it happened at and the two ids it moves between. `None` when
/// the header is not one git wrote, so a caller that reads it as a gate keeps the room rather than inventing an event.
///
/// The equal widths are the estate's rule, and the reason is a name deleted unpinned. A reflog of one repository holds
/// ids of one width, so a line whose two ids differ is not a line git wrote: it is a torn last line with something
/// appended after it, and the appended hex reads as the second id. The gc's names pass then asks `batch_is_commits` for
/// every id the reflog names, and a glued one answers `missing`, so it gets no pin while the name beside it is deleted —
/// and a commit only that reflog named goes with it. So the widths must agree, which is what `workgc`'s own HEAD
/// reflog reader already required of every line against the tip it holds (`old.len() != t.len()`).
pub fn reflog_header(head: &str) -> Option<(i64, &str, &str)> {
    let mut fields = head.splitn(3, ' ');
    let (old, new, rest) = (fields.next()?, fields.next()?, fields.next()?);
    if !oid(old) || !oid(new) || old.len() != new.len() {
        return None;
    }
    // The identity's email bracket: a space, then `<...>`. A header without one is not a reflog line.
    let open = rest.rfind('<')?;
    if open == 0 || rest.as_bytes()[open - 1] != b' ' {
        return None;
    }
    let close = open + rest[open..].find('>')?;
    let after = rest[close + 1..].strip_prefix(' ')?;
    let (epoch, zone) = after.split_once(' ')?;
    if zone.contains(' ') {
        return None;
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let zone_ok = zone.len() == 5 && zone.starts_with(['+', '-']) && digits(&zone[1..]);
    if !zone_ok || !digits(epoch.strip_prefix('-').unwrap_or(epoch)) {
        return None;
    }
    let at = epoch.parse::<i64>().ok().filter(|at| at.unsigned_abs() <= (1_u64 << 53))?;
    Some((at, old, new))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// danger: refusal — a room collected on an id or a reflog line git never printed, a refused pin taken back.
    #[test]
    fn one_oid_and_one_reflog_header_read_only_what_git_prints() {
        for bad in ["", "a", "abc1234", &"a".repeat(39), &"a".repeat(41), &"A".repeat(40), &"a".repeat(50), &format!("{} ", "a".repeat(40))] {
            assert!(!oid(bad), "{bad:?} is not an id git prints");
        }
        let (s1, s2) = ("a".repeat(40), "b".repeat(64));
        assert!(oid(&s1), "a SHA-1 id reads");
        assert!(oid(&s2), "a SHA-256 id reads");

        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let good = format!("{a} {b} Jane Doe <jane@example.org> 1700000000 +0000");
        let (at, old, new) = reflog_header(&good).expect("a line git wrote reads");
        assert_eq!((at, old, new), (1_700_000_000, a.as_str(), b.as_str()));

        for bad in [format!("{a} {b} Jane Doe 1700000000 +0000"), format!("{a} {b} Jane<jane@example.org> 1700000000 +0000"),
                    format!("{a} {b} Jane Doe <jane@example.org> 1700000000"), format!("{a} {b} Jane Doe <jane@example.org> 1700000000 +000"),
                    format!("{a} {b} Jane Doe <jane@example.org> {} +0000", (1_u64 << 53) + 1),
                    format!("{a} {b} Jane Doe <jane@example.org> +1700000000 +0000"),
                    format!("{a} {} Jane Doe <jane@example.org> 1700000000 +0000", "b".repeat(64)),
                    format!("{} {b} Jane Doe <jane@example.org> 1700000000 +0000", "a".repeat(64))] {
            assert_eq!(reflog_header(&bad), None, "{bad:?} is not a reflog line git wrote");
        }
    }

    /// A checkout whose `.git` is a file naming a linked worktree's admin, that admin's `commondir` naming the plain
    /// checkout's `.git` with the `..` git writes.
    fn linked_worktree(dir: &Path) -> PathBuf {
        let common = dir.join("repo").join(".git");
        let admin = common.join("worktrees").join("wt");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let wt = dir.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        wt
    }

    #[test]
    fn one_reader_answers_gitdir_and_commondir_for_a_linked_worktree_and_a_plain_checkout() {
        let dir = std::env::temp_dir().join(format!("g5-gitread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let wt = linked_worktree(&dir);
        let common = std::fs::canonicalize(dir.join("repo").join(".git")).unwrap();
        assert_eq!(commondir_of(&gitdir_of(&wt).unwrap()), common, "the linked worktree reads its own repo's store");

        let plain = dir.join("repo");
        assert_eq!(gitdir_of(&plain).unwrap(), common, "a plain checkout's .git is its gitdir");
        assert_eq!(commondir_of(&gitdir_of(&plain).unwrap()), common, "its commondir is itself");

        // A `.git` that is not a directory or a regular file is no checkout, and the gitdir that names nowhere is
        // no gitdir: neither answers a path that cannot be read.
        std::fs::write(dir.join("wt").join(".git"), "gitdir: nowhere-here\n").unwrap();
        assert_eq!(gitdir_of(&dir.join("wt")), None, "a gitdir that is not there reads as no checkout");
        std::fs::write(wt.join(".git"), "gitdir:\n").unwrap();
        assert_eq!(gitdir_of(&wt), None, "an empty gitdir name reads as no checkout");
        std::fs::remove_file(wt.join(".git")).unwrap();
        std::fs::write(wt.join(".git"), "not a gitdir file\n").unwrap();
        assert_eq!(gitdir_of(&wt), None, "a .git file that names no gitdir reads as no checkout");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
