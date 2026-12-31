//! Whether a commit holds the very change that an older commit of its branch held, so that what a reader said of the older one
//! is true of it too.
//!
//! An author whose change clashes with main merges main into the branch. The commit is another one, and the reader would be
//! asked for the same lines again. It is the same change when each file is main's with just what was read put into it: the same
//! lines out and in, in the same order, at the same place. The place counts: a line can be a guard in front of a check and
//! nothing behind it. Main's own diff between the two forks says where a place went. Where main wrote at that very place,
//! before and behind what it wrote are both the same place: that is the clash the author had to end.
//!
//! Two diffs are not compared line by line, for git may begin the same block one line earlier once main has written beside it.
//! Whatever git does not say is another change.

use crate::enter_merge::{oid, unquoted, Asked, Merger};
use crate::kinds::Oid;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

type Said<T> = Result<T, String>;

/// Every commit reachable from `tip` and not from `main` (including `tip` itself when not on `main`).
pub fn above(git: &Merger, main: &Oid, tip: &Oid) -> Said<HashSet<Oid>> {
    let ask = || git.git(&["rev-list", "--topo-order", tip.as_str(), &format!("^{main}")]);
    let mut all = HashSet::new();
    for line in git.remembered(Asked::Above, tip, main, ask)?.lines() {
        all.insert(oid(line)?);
    }
    Ok(all)
}

/// The newest commit under `tip` that main has not and that `wanted` knows.
pub fn under(git: &Merger, main: &Oid, tip: &Oid, wanted: impl Fn(&Oid) -> bool) -> Said<Option<Oid>> {
    let ask = || git.git(&["rev-list", "--topo-order", tip.as_str(), &format!("^{main}")]);
    for line in git.remembered(Asked::Above, tip, main, ask)?.lines() {
        let at = oid(line)?;
        if at != *tip && wanted(&at) {
            return Ok(Some(at));
        }
    }
    Ok(None)
}

/// Whether `tip` changes main as `read` did.
pub fn same(git: &Merger, main: &Oid, read: &Oid, tip: &Oid) -> Said<bool> {
    let (Some(from), Some(to)) = (fork(git, main, read)?, fork(git, main, tip)?) else { return Ok(false) };
    same_on(git, (&from, read), (&to, tip))
}

/// The files the whole change of `commit` touches, against where it parts from main. None named: nobody can say what it is.
pub fn change_of(git: &Merger, main: &Oid, commit: &Oid) -> Said<Vec<Vec<u8>>> {
    let Some(from) = fork(git, main, commit)? else { return Ok(Vec::new()) };
    Ok(touched(git, &from, commit, &[])?.into_iter().map(|(_, path)| path).collect())
}

/// Whether two commits that change the same files, `paths`, make the same change of them, though neither need hold the other:
/// each file reads the same, empty lines and blanks at a line's end apart. git's patch-id would not do: it tells an added
/// empty line apart.
pub fn read_alike(git: &Merger, read: &Oid, tip: &Oid, paths: &[Vec<u8>]) -> Said<bool> {
    let text = |id: &str| -> Said<Vec<u8>> {
        let bytes = content(git, id)?;
        if bytes.contains(&0) {
            return Ok(bytes);
        }
        Ok(bytes.split(|b| *b == b'\n').map(<[u8]>::trim_ascii_end).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(&b'\n'))
    };
    for (head, _) in touched(git, read, tip, paths)? {
        let words: Vec<&str> = head.split(' ').collect();
        let [was, is, old, new, "M"] = words[..] else { return Ok(false) };
        if was.trim_start_matches(':') != is || text(old)? != text(new)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Each file that differs, with what git says of it: the two modes, the two ids and a letter.
fn touched(git: &Merger, from: &Oid, to: &Oid, paths: &[Vec<u8>]) -> Said<Vec<(String, Vec<u8>)>> {
    let mut cmd = git.command(&["--literal-pathspecs", "diff-tree", "-r", "-z", "--no-renames", "--no-abbrev", "--ignore-submodules=none", from.as_str(), to.as_str(), "--"]);
    cmd.args(paths.iter().map(|p| OsStr::from_bytes(p)));
    let out = git.run(cmd, None)?;
    let mut words = out.split(|b| *b == 0);
    let mut all = Vec::new();
    while let (Some(head), Some(path)) = (words.next(), words.next()) {
        all.push((String::from_utf8_lossy(head).into_owned(), path.to_vec()));
    }
    Ok(all)
}

/// Whether one of these files differs between two commits.
pub fn differ(git: &Merger, from: &Oid, to: &Oid, paths: &[Vec<u8>]) -> Said<bool> {
    Ok(!touched(git, from, to, paths)?.is_empty())
}

/// Whether `tip` changes `to` as `read` changes `from`, where `to` is `from` with what main brought since.
pub fn same_on(git: &Merger, (from, read): (&Oid, &Oid), (to, tip): (&Oid, &Oid)) -> Said<bool> {
    let (was, is) = (diff(git, from, read, &[])?, diff(git, to, tip, &[])?);
    let (was, is) = (files(&was)?, files(&is)?);
    if !was.keys().eq(is.keys()) || !was.values().zip(is.values()).all(|(a, b)| a.head == b.head && a.binary == b.binary) {
        return Ok(false);
    }
    // Where both sides are the same files there is nothing to look at.
    let other: Vec<_> = was.iter().zip(is.values()).filter(|((_, a), b)| a.ids != b.ids).collect();
    if other.iter().any(|(_, b)| b.binary) {
        return Ok(false);
    }
    let paths: Vec<Vec<u8>> = other.iter().map(|((name, _), _)| path(name)).collect();
    let moved = if from == to || paths.is_empty() { Vec::new() } else { diff(git, from, to, &paths)? };
    let moved = files(&moved)?;
    for ((name, a), b) in other {
        let main = moved.get(name);
        if main.is_some_and(|m| m.binary) || !is_put_into(&a.hunks, main.map_or(&[], |m| &m.hunks), &content(git, b.ids.0)?, &content(git, b.ids.1)?) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether `file` is main's file `on` with what was read put into it. `main` is what made `on` of the file it was read on.
fn is_put_into(read: &[Hunk], main: &[Hunk], on: &[u8], file: &[u8]) -> bool {
    let lines = |text| <[u8]>::split_inclusive(text, |b| *b == b'\n').collect::<Vec<&[u8]>>();
    let (on, file) = (lines(on), lines(file));
    // How far both files are the same by now, in lines: more than one where what was read can stand before or behind main's.
    let mut upto = BTreeSet::from([(0, 0)]);
    for h in read {
        let mut next = BTreeSet::new();
        for (start, end) in places(main, h.old) {
            for (a, b) in &upto {
                let same = on.get(*a..start).and_then(|same| file.get(*b..)?.strip_prefix(same)?.strip_prefix(&h.comes[..]));
                next.extend(same.map(|rest| (end, file.len() - rest.len())));
            }
        }
        upto = next;
    }
    upto.iter().any(|(a, b)| on.get(*a..) == file.get(*b..))
}

/// Where these lines of a file stand after main's hunks. None: main wrote among them.
fn places(main: &[Hunk], (start, end): (usize, usize)) -> Vec<(usize, usize)> {
    let behind = |h: Option<&Hunk>, at: usize| h.map_or(at, |h| at - h.old.1 + h.new.1);
    if start < end {
        if main.iter().any(|h| h.old.0 < end && start < h.old.1) {
            return Vec::new();
        }
        let from = behind(main.iter().rfind(|h| h.old.1 <= start), start);
        return vec![(from, from + end - start)];
    }
    if main.iter().any(|h| h.old.0 < start && start < h.old.1) {
        return Vec::new();
    }
    let edges = main.iter().flat_map(|h| [(h.old.0, h.new.0), (h.old.1, h.new.1)]);
    let mut at: Vec<_> = edges.filter(|(old, _)| *old == start).map(|(_, new)| (new, new)).collect();
    if at.is_empty() {
        let new = behind(main.iter().rfind(|h| h.old.1 < start), start);
        at.push((new, new));
    }
    at
}

/// A file that is not there has the id of only zeros.
fn content(git: &Merger, id: &str) -> Said<Vec<u8>> {
    if id.bytes().all(|b| b == b'0') { Ok(Vec::new()) } else { git.contents(id) }
}

/// Where main and a commit part. None: at more than one place, so nobody can say what the change is.
fn fork(git: &Merger, main: &Oid, commit: &Oid) -> Said<Option<Oid>> {
    let all = git.git(&["merge-base", "--all", main.as_str(), commit.as_str()])?;
    let mut all = all.lines();
    match (all.next(), all.next()) {
        (Some(one), None) => oid(one).map(Some),
        _ => Ok(None),
    }
}

/// No setting of a person or a project may change what this says, and a rename is a file less and a file more.
fn diff(git: &Merger, from: &Oid, to: &Oid, paths: &[Vec<u8>]) -> Said<Vec<u8>> {
    let mut cmd = git.command(&["--literal-pathspecs", "diff-tree", "-r", "-p", "--unified=0", "--inter-hunk-context=0", "--full-index", "--no-renames", "--no-ext-diff", "--no-textconv", "--no-color", "--submodule=short", "--ignore-submodules=none", "--diff-algorithm=myers", "--src-prefix=", "--dst-prefix=", from.as_str(), to.as_str(), "--"]);
    cmd.args(paths.iter().map(|p| OsStr::from_bytes(p)));
    git.run(cmd, None)
}

/// The lines `old` of a file became the lines `new`, both from a number up to another one, which is not in it.
struct Hunk<'a> {
    old: (usize, usize),
    new: (usize, usize),
    /// Each with its line end, if it has one.
    comes: Vec<&'a [u8]>,
}

#[derive(Default)]
struct File<'a> {
    /// What git says of its mode, and that it is new or gone.
    head: Vec<&'a [u8]>,
    /// Of what it was and what it is.
    ids: (&'a str, &'a str),
    binary: bool,
    hunks: Vec<Hunk<'a>>,
}

/// By the line that names the file, for that has its path as git writes it.
fn files(diff: &[u8]) -> Said<BTreeMap<&[u8], File<'_>>> {
    let odd = |line: &[u8]| format!("git wrote a diff that does not read: {}", line.escape_ascii().to_string().chars().take(80).collect::<String>());
    let mut all: BTreeMap<&[u8], File> = BTreeMap::new();
    let mut now: Option<(&[u8], File)> = None;
    let mut rows = diff.split_inclusive(|b| *b == b'\n').peekable();
    while let Some(row) = rows.next() {
        let line = row.strip_suffix(b"\n").unwrap_or(row);
        if let Some(name) = line.strip_prefix(b"diff --git ") {
            put(&mut all, now.replace((name, File::default())))?;
            continue;
        }
        let file = &mut now.as_mut().ok_or_else(|| odd(line))?.1;
        if let Some(ids) = line.strip_prefix(b"index ") {
            // Its mode stands behind the ids where it stays.
            let mut words = ids.split(|b| *b == b' ');
            file.ids = words.next().and_then(|ids| std::str::from_utf8(ids).ok()?.split_once("..")).ok_or_else(|| odd(line))?;
            file.head.extend(words.next());
        } else if line.starts_with(b"Binary files ") {
            file.binary = true;
        } else if [&b"old mode "[..], b"new mode ", b"new file mode ", b"deleted file mode "].iter().any(|h| line.starts_with(h)) {
            file.head.push(line);
        } else if line.starts_with(b"@@ ") {
            let mut hunk = hunk(line).ok_or_else(|| odd(line))?;
            let (gone, new) = (hunk.old.1 - hunk.old.0, hunk.new.1 - hunk.new.0);
            for n in 0..gone + new {
                let comes = n >= gone;
                let row = rows.next().filter(|r| r.first() == Some(if comes { &b'+' } else { &b'-' })).ok_or_else(|| odd(line))?;
                let mut text = &row[1..];
                if rows.next_if(|r| r.starts_with(b"\\")).is_some() {
                    text = text.strip_suffix(b"\n").unwrap_or(text);
                }
                if comes {
                    hunk.comes.push(text);
                }
            }
            file.hunks.push(hunk);
        } else if !line.starts_with(b"--- ") && !line.starts_with(b"+++ ") {
            return Err(odd(line));
        }
    }
    put(&mut all, now)?;
    Ok(all)
}

/// A file that becomes a link is written as two of one name. What that changes nobody says here.
fn put<'a>(all: &mut BTreeMap<&'a [u8], File<'a>>, one: Option<(&'a [u8], File<'a>)>) -> Said<()> {
    let twice = one.and_then(|(name, file)| all.insert(name, file).map(|_| name));
    twice.map_or(Ok(()), |name| Err(format!("{} changes its kind", name.escape_ascii())))
}

/// `@@ -A,B +C,D @@`: git leaves out a B that is 1, and where B is 0 its A is the line before.
fn hunk(line: &[u8]) -> Option<Hunk<'static>> {
    let mut words = line.split(|b| *b == b' ').skip(1);
    let mut side = |sign: char| {
        let word = std::str::from_utf8(words.next()?).ok()?.strip_prefix(sign)?;
        let (from, many) = word.split_once(',').unwrap_or((word, "1"));
        let (from, many): (usize, usize) = (from.parse().ok()?, many.parse().ok()?);
        let from = if many == 0 { from } else { from.checked_sub(1)? };
        Some((from, from.checked_add(many)?))
    };
    Some(Hunk { old: side('-')?, new: side('+')?, comes: Vec::new() })
}

/// Both sides have the same name, for no rename is asked for.
fn path(name: &[u8]) -> Vec<u8> {
    unquoted(&name[..name.len() / 2])
}
