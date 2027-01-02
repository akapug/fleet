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
/// checkout has no `.git`, when its `.git` is not a directory or a regular file, or when a `.git` file names a path
/// that is not a directory.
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
    gitdir_from_bytes(top, &bytes)
}

/// Parse the `gitdir: <path>` line from already-read `.git` file bytes, resolve it against `top`, canonicalize it,
/// and require the target to be a directory. Shared by callers that enforce tighter single-open file checks
/// (`workgc::room_admin`, `work::rooms::room_at_path`) so every reader uses the exact same parser without a second open.
pub(crate) fn gitdir_from_bytes(top: &Path, bytes: &[u8]) -> Option<PathBuf> {
    let text = std::str::from_utf8(bytes).ok()?;
    let named = text.lines().next()?.strip_prefix("gitdir: ")?.trim();
    let named = if named.is_empty() { return None } else { top.join(named) };
    std::fs::canonicalize(&named).ok().filter(|p| p.is_dir())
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
/// A `commondir` that cannot be read, is empty, or names a path that is not a directory, is the admin's own dir — the
/// same answer a checkout with no `commondir` at all gets, so a broken admin never answers a path nothing can be read
/// from.
pub fn commondir_of(gitdir: &Path) -> PathBuf {
    let dot = gitdir.join("commondir");
    match fleetd_infra::fs::read_no_follow(&dot, NAME_BYTES, false) {
        Ok((bytes, _)) => {
            let rel = String::from_utf8_lossy(&bytes).trim().to_owned();
            std::fs::canonicalize(gitdir.join(rel))
                .ok()
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| gitdir.to_path_buf())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => gitdir.to_path_buf(),
        Err(_) => gitdir.to_path_buf(),
    }
}

/// git refs.c check_refname_format with no flags: at least two components; no component empty, starting with a dot or
/// ending in `.lock`; no `..`, `@{`, control character, space, `~^:?*[\`; not ending in a dot; never `@` alone.
pub fn refname_ok(name: &[u8]) -> bool {
    if name.is_empty() || name == b"@" || name.ends_with(b".") {
        return false;
    }
    let mut parts = 0;
    for part in name.split(|b| *b == b'/') {
        parts += 1;
        if part.is_empty() || part.starts_with(b".") || part.ends_with(b".lock") {
            return false;
        }
        for (i, b) in part.iter().enumerate() {
            let bad = *b < 0x20 || *b == 0x7f || b" ~^:?*[\\".contains(b)
                || (*b == b'.' && part.get(i + 1) == Some(&b'.'))
                || (*b == b'@' && part.get(i + 1) == Some(&b'{'));
            if bad {
                return false;
            }
        }
    }
    parts >= 2
}

/// One parsed config file's entries: (section, subsection, key) lowercased as git spells them in a listing, and the
/// value (None for a key written with no `=`), in file order.
pub type Entries = Vec<(String, Option<String>)>;

/// git config.c's grammar over one file, or None for anything it would refuse or this reader does not hold.
pub fn parse_config(body: &str) -> Option<Entries> {
    let body = body.strip_prefix('\u{feff}').unwrap_or(body);
    let chars: Vec<char> = body.chars().collect();
    let (mut i, mut section, mut out) = (0usize, None::<String>, Vec::new());
    let blank = |c: char| c == ' ' || c == '\t' || c == '\r';
    while i < chars.len() {
        let c = chars[i];
        if blank(c) || c == '\n' {
            i += 1;
            continue;
        }
        if c == '#' || c == ';' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '[' {
            i += 1;
            let mut name = String::new();
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '-' || chars[i] == '.') {
                name.push(chars[i].to_ascii_lowercase());
                i += 1;
            }
            if name.is_empty() {
                return None;
            }
            if i < chars.len() && chars[i] == ' ' {
                if name.contains('.') {
                    return None;
                }
                while i < chars.len() && chars[i] == ' ' {
                    i += 1;
                }
                if chars.get(i) != Some(&'"') {
                    return None;
                }
                i += 1;
                let mut sub = String::new();
                loop {
                    match chars.get(i)? {
                        '"' => break,
                        '\n' => return None,
                        '\\' => {
                            i += 1;
                            match chars.get(i)? {
                                '\\' | '"' => sub.push(chars[i]),
                                _ => return None,
                            }
                        }
                        ch => sub.push(*ch),
                    }
                    i += 1;
                }
                i += 1;
                name = format!("{name}.{sub}");
            }
            if chars.get(i) != Some(&']') {
                return None;
            }
            i += 1;
            section = Some(name);
            continue;
        }
        if !c.is_ascii_alphabetic() {
            return None;
        }
        let mut key = String::new();
        while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '-') {
            key.push(chars[i].to_ascii_lowercase());
            i += 1;
        }
        let full = format!("{}.{key}", section.as_deref()?);
        while i < chars.len() && blank(chars[i]) {
            i += 1;
        }
        match chars.get(i) {
            None | Some('\n') => {
                out.push((full, None));
                continue;
            }
            Some('#') | Some(';') => {
                out.push((full, None));
                continue;
            }
            Some('=') => i += 1,
            _ => return None,
        }
        // The value: leading space dropped, whitespace outside quotes kept as written between words and dropped at the
        // end, a comment ending it outside quotes, the escapes git reads, a backslash-newline joining the next line.
        let (mut value, mut quote, mut space, mut started) = (String::new(), false, String::new(), false);
        while let Some(&ch) = chars.get(i) {
            i += 1;
            if ch == '\n' {
                if quote {
                    return None;
                }
                break;
            }
            if !quote && blank(ch) {
                if started {
                    space.push(ch);
                }
                continue;
            }
            if !quote && (ch == ';' || ch == '#') {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            value.push_str(&space);
            space.clear();
            started = true;
            match ch {
                '\\' => {
                    let esc = *chars.get(i)?;
                    i += 1;
                    match esc {
                        '\n' => {}
                        '\\' => value.push('\\'),
                        '"' => value.push('"'),
                        'n' => value.push('\n'),
                        't' => value.push('\t'),
                        'b' => value.push('\u{8}'),
                        _ => return None,
                    }
                }
                '"' => quote = !quote,
                ch => value.push(ch),
            }
        }
        out.push((full, Some(value)));
    }
    Some(out)
}

/// Is `t` a full object id as git prints one: lower-case hex, exactly 40 characters (SHA-1) or 64 (SHA-256), and
/// nothing else. A short id, an upper-case one, or one of any other width is not.
pub fn oid(t: &str) -> bool {
    fleetd_infra::crypto::is_full_sha(t)
}

/// A ref's sha from the repository's own files, with no git process: the loose file `<common>/<name>` first, else `<common>/packed-refs`.
///
/// The rules, and why each is what it is:
///   * the name must be one git holds (`refs/...`, [`crate::gitfiles::refname_ok`]), so a `..` or a per-worktree name
///     never reads a file outside the repository's own ref tree.
///   * the loose file's own id is [`oid`]: a short, upper-case or other-width id reads as no id and falls through to
///     packed-refs, exactly as `git rev-parse` reads only a full id.
///   * a packed answer is `revlist_cache::lookup_packed_ref_status`'s `Resolved`; every other status (absent,
///     unreadable, malformed) answers `None`, so a repository this reader does not hold whole never answers a sha.
pub fn ref_sha(common: &Path, name: &str) -> Option<String> {
    if !name.starts_with("refs/") || !crate::gitfiles::refname_ok(name.as_bytes()) {
        return None;
    }
    let loose = fleetd_infra::fs::read_no_follow(&common.join(name), 128, false)
        .map(|(bytes, _)| String::from_utf8_lossy(&bytes).trim().to_owned())
        .unwrap_or_default();
    if oid(&loose) {
        return Some(loose);
    }
    match fleetd_infra::revlist_cache::lookup_packed_ref_status(common, name) {
        fleetd_infra::revlist_cache::PackedRefStatus::Resolved(sha) => Some(sha),
        _ => None,
    }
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

        let admin = std::fs::canonicalize(dir.join("repo").join(".git").join("worktrees").join("wt")).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir:{}\n", admin.display())).unwrap();
        assert_eq!(gitdir_of(&wt), None, "a gitdir line with no space reads as no checkout, as git reads it");
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        assert_eq!(gitdir_of(&wt).as_deref(), Some(admin.as_path()), "the same line with git's one space is the admin");

        // A `.git` link or `commondir` that names a regular file (such as another linked worktree's `.git` file) is
        // not a directory and must not read as a gitdir or common dir.
        let file_dot = dir.join("other-wt").join(".git");
        std::fs::create_dir_all(file_dot.parent().unwrap()).unwrap();
        std::fs::write(&file_dot, format!("gitdir: {}\n", admin.display())).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", file_dot.display())).unwrap();
        assert_eq!(gitdir_of(&wt), None, "a gitdir link naming a regular file reads as no checkout");
        std::fs::write(admin.join("commondir"), format!("{}\n", file_dot.display())).unwrap();
        assert_eq!(commondir_of(&admin), admin, "a commondir naming a regular file falls back to the gitdir");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
