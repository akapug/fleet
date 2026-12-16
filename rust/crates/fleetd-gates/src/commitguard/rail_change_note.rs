//! Gen3 land/pushhook/scanners/change_notes.py. Rewrite shape-only notes in
//! the selected index, then judge what the commit actually carries. Never
//! race a worktree editor: no atomic compare-and-replace exists for its bytes.

use super::git::{show, Repo};
use fleetd_infra::crypto::{hex_encode, random_bytes};
use fleetd_infra::fs::{self, HeldDirectory, ReplaceError, ReplaceOptions};
use fleetd_infra::json::{decode_strict, StrictDecodeError};
use fleetd_infra::text::repr;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;

const RUNG: &str = "[fab change-note]";
const CHANGES: &str = "changes/";
const README: &str = "changes/README.md";
const RESOURCE: &str = ".fab/release.json";
const INDEX_CAP: usize = 2 * 1024 * 1024;
const RESOURCE_CAP: usize = 2 * 1024 * 1024;
const BATCH_CAP: usize = 8 * 1024 * 1024;
const FIX: &str = "Fix: keep the required release summary in a .md file directly under \
    changes/ (changes/<lane>.md); rename or move misplaced notes there. \
    Use one or more '- ' bullets, with continuations but no headings; \
    move plans/design documents outside changes/ rather than bulleting \
    the whole document. Restore any missing change-note README named above. \
    Stage the corrected note paths, including renames/removals, with \
    `git add -A -- changes/` (and stage a relocated README separately), \
    then retry the commit. This check reads the staged index, not unstaged edits.";

#[derive(Debug)]
enum Fault {
    Invalid(String),
    Unreadable(String),
}
use Fault::{Invalid, Unreadable};

/// Keyed by the exact index path. A writer must compare the stage-zero mode
/// and oid in the selected index, preserve the mode and never overwrite an
/// unstaged edit (even a matching worktree file may only be synced if regular).
#[derive(Debug, PartialEq, Eq)]
struct ProposedEdit {
    mode: String,
    oid: String,
    before: String,
    after: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Review {
    findings: BTreeMap<String, String>,
    edits: BTreeMap<String, ProposedEdit>,
}

pub(super) fn run_staged(repo: &Repo, err: &mut dyn Write) -> i32 {
    let mut repo = repo.original_objects();
    repo.env.extend([
        ("GIT_NO_LAZY_FETCH".into(), "1".into()),
        ("GIT_ALLOW_PROTOCOL".into(), String::new()),
    ]);
    match scan(&repo) {
        Ok(plan) if !plan.edits.is_empty() => match rewrite(&repo, &plan, err) {
            Ok(checked) => report(Ok(checked), err),
            Err(reason) => {
                let _ = writeln!(err, "{RUNG} REFUSED: {reason}. The worktree was left untouched. Inspect the staged notes and retry.");
                1
            }
        },
        other => report(other, err),
    }
}

fn git(
    repo: &Repo,
    args: &[&str],
    input: Option<&[u8]>,
    drop: &[&str],
    cap: usize,
) -> Option<Vec<u8>> {
    let mut cmd = vec![
        "--no-optional-locks",
        "--literal-pathspecs",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
    ];
    cmd.extend_from_slice(args);
    let out = repo.git_read(&cmd, input, drop, cap);
    // Even a successful capped child can have returned only a prefix.
    (out.ok() && out.out.len() < cap && out.err.len() < cap).then_some(out.out)
}

fn scan(repo: &Repo) -> Result<Review, Fault> {
    inspect(&mut |args, input, drop, cap| git(repo, args, input, drop, cap))
}

const FULL_INDEX_CAP: usize = 64 * 1024 * 1024;
const STALE: &str = "the staged notes changed since inspection";
const UNVERIFIED: &str =
    "the selected index was replaced but the staged notes could not be verified";

fn selected_index(repo: &Repo) -> Option<PathBuf> {
    // Ask Git, including a relative GIT_INDEX_FILE or commit's temporary index.
    // Do not canonicalize a final symlink into a different write destination.
    let raw = git(
        repo,
        &["rev-parse", "--git-path", "index"],
        None,
        &[],
        64 * 1024,
    )?;
    let path = std::str::from_utf8(&raw).ok()?.strip_suffix('\n')?;
    if path.is_empty() || path.contains(['\n', '\r']) {
        return None;
    }
    Some(std::env::current_dir().ok()?.join(&repo.root).join(path))
}

// A random sibling is Git's disposable index. The real <index>.lock is a
// separate O_EXCL reservation, never given to update-index, even on timeout.
struct Temporary<'a> {
    dir: &'a HeldDirectory,
    name: OsString,
    reservation: Option<std::fs::File>,
}

impl Temporary<'_> {
    fn still_ours(&self) -> io::Result<bool> {
        let Some(file) = &self.reservation else {
            return Ok(true);
        };
        let held = file.metadata()?;
        let named = self.dir.stat_child(&self.name)?;
        Ok((held.dev(), held.ino()) == (named.dev, named.ino))
    }
}

impl Drop for Temporary<'_> {
    fn drop(&mut self) {
        if matches!(self.still_ours(), Ok(true)) {
            let _ = self.dir.unlink_child(&self.name, false);
        }
    }
}

fn index_rows(repo: &Repo) -> Option<Vec<u8>> {
    git(
        repo,
        &["ls-files", "--full-name", "--stage", "-z"],
        None,
        &[],
        FULL_INDEX_CAP,
    )
}

// Only the private copy receives update-index. Verify the entire ordered
// index listing: even an accidental removal or mode change elsewhere vetoes
// publication. Verify each output blob too, including notes now equal to HEAD
// that a second --cached diff would not see.
fn prepare(repo: &Repo, path: &std::path::Path, plan: &Review) -> Option<Vec<u8>> {
    if selected_index(repo)?.as_path() != path || &scan(repo).ok()? != plan {
        return None;
    }
    let before = index_rows(repo)?;
    let mut expected = BTreeMap::new();
    let mut updates = Vec::new();
    let mut oids = Vec::new();
    for (path, edit) in &plan.edits {
        let hash = git(
            repo,
            &["hash-object", "-w", "--stdin"],
            Some(edit.after.as_bytes()),
            &[],
            4096,
        )?;
        let oid = std::str::from_utf8(&hash).ok()?.strip_suffix('\n')?;
        if oid.len() != edit.oid.len()
            || !oid.bytes().all(|b| b.is_ascii_hexdigit())
            || oid == edit.oid
        {
            return None;
        }
        let row = format!("{} {oid} 0\t{path}", edit.mode);
        updates.extend_from_slice(row.as_bytes());
        updates.push(0);
        oids.extend_from_slice(&hash);
        expected.insert(path.as_str(), (row, oid.to_owned()));
    }
    git(
        repo,
        &[
            "-c",
            "core.splitIndex=false",
            "update-index",
            "-z",
            "--index-info",
        ],
        Some(&updates),
        &[],
        INDEX_CAP,
    )?;
    // Publish these exact bytes, not a later read of a candidate that may
    // have changed while the checks below were running.
    let (updated, _) = fs::read_no_follow(path, FULL_INDEX_CAP as u64, false).ok()?;
    let after = index_rows(repo)?;
    let mut rows = records(&after).ok()?;
    let mut changed = 0;
    for old in records(&before).ok()? {
        let new = rows.next()?;
        if old == new {
            continue;
        }
        let (path, _, _) = entry(old).ok()?;
        if new != expected.get(path)?.0 {
            return None;
        }
        changed += 1;
    }
    if rows.next().is_some() || changed != plan.edits.len() {
        return None;
    }
    let batch = git(repo, &["cat-file", "--batch"], Some(&oids), &[], BATCH_CAP)?;
    let mut rest = batch.as_slice();
    for (path, edit) in &plan.edits {
        let (bytes, tail) = next_blob(rest, &expected.get(path.as_str())?.1)?;
        if bytes != edit.after.as_bytes() {
            return None;
        }
        rest = tail;
    }
    if !rest.is_empty() || !scan(repo).ok()?.edits.is_empty() {
        return None;
    }
    let (current, _) = fs::read_no_follow(path, FULL_INDEX_CAP as u64, false).ok()?;
    (current == updated).then_some(updated)
}

fn rewrite(repo: &Repo, plan: &Review, err: &mut dyn Write) -> Result<Review, &'static str> {
    // Bound both the index snapshot and the number of hash-object calls.
    if plan.edits.is_empty() || plan.edits.len() > 64 {
        return Err("rewrite outside the 1–64 note bound");
    }
    let index = selected_index(repo).ok_or("cannot locate the selected index")?;
    let (dir, mut lock_name, parent) =
        HeldDirectory::open_parent_of(&index).map_err(|_| "cannot hold the index directory")?;
    lock_name.push(".lock");
    let (original, _, meta) = fs::read_no_follow_meta(&index, FULL_INDEX_CAP as u64, false)
        .map_err(|_| "cannot snapshot the selected index")?;
    dir.verify_write_custody(meta.uid())
        .map_err(|_| "cannot verify index directory ownership")?;
    if meta.nlink() != 1 || meta.mode() & 0o111 != 0 || meta.mode() & 0o200 == 0 {
        return Err("not a writable private index file");
    }
    let salt = random_bytes::<16>().map_err(|_| "cannot name temporary index")?;
    let name = OsString::from(format!(".change-note-{}", hex_encode(&salt)));
    let mut file = dir
        .create_new_file_child(&name)
        .map_err(|_| "cannot create temporary index")?;
    let temp = Temporary {
        dir: &dir,
        name,
        reservation: None,
    };
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .and_then(|()| file.write_all(&original))
        .map_err(|_| "cannot copy the selected index")?;
    drop(file);
    let path = parent.join(&temp.name);
    let mut shadow = repo.clone();
    shadow.env.push((
        "GIT_INDEX_FILE".into(),
        path.to_str().ok_or("unrepresentable index path")?.into(),
    ));
    let updated = prepare(&shadow, &path, plan)
        .ok_or("stale proposal or failed verification of the temporary index")?;
    let reservation = dir
        .create_new_file_child(&lock_name)
        .map_err(|_| "cannot lock the selected index")?;
    let lock = Temporary {
        dir: &dir,
        name: lock_name,
        reservation: Some(reservation),
    };
    if selected_index(repo).as_deref() != Some(index.as_path())
        || scan(repo).as_ref().ok() != Some(plan)
    {
        return Err(STALE);
    }
    let options = ReplaceOptions {
        mode: meta.mode() & 0o777,
    };
    let published = fs::replace_atomic_checked(&index, &updated, options, || {
        let (current, _, now) = fs::read_no_follow_meta(&index, FULL_INDEX_CAP as u64, false)?;
        if !lock.still_ours()?
            || (meta.dev(), meta.ino(), meta.mode()) != (now.dev(), now.ino(), now.mode())
            || now.nlink() != 1
            || current != original
        {
            return Err(io::Error::other(STALE));
        }
        Ok(())
    });
    if matches!(published, Err(ReplaceError::NotPublished(_))) {
        return Err("the selected index changed or could not be replaced");
    }
    let checked = scan(repo).map_err(|_| UNVERIFIED)?;
    if !checked.edits.is_empty()
        || fs::read_no_follow(&index, FULL_INDEX_CAP as u64, false)
            .map_err(|_| UNVERIFIED)?
            .0
            != updated
    {
        return Err(UNVERIFIED);
    }
    for path in plan.edits.keys() {
        let _ = writeln!(err, "{RUNG} REWROTE {} into release-note bullets in the staged index; worktree left untouched.", show(path.as_bytes()));
    }
    if published.is_err() {
        return Err("index rewritten but directory sync failed");
    }
    Ok(checked)
}

fn report(result: Result<Review, Fault>, err: &mut dyn Write) -> i32 {
    match result {
        Err(Unreadable(why)) => {
            let _ = writeln!(
                err,
                "{RUNG} WARNING: {why} -- the staged change-note check was NOT taken"
            );
            0
        }
        Err(Invalid(why)) => {
            let _ = writeln!(
                err,
                "{RUNG} REFUSED: invalid staged release resources: {why}\n\
                Fix: repair {RESOURCE} and stage it again; no fallback was used"
            );
            1
        }
        Ok(review) if review.findings.is_empty() => 0,
        Ok(review) => {
            let _ = writeln!(err, "{RUNG} REFUSED: this commit's staged changes/ entries are not release notes in the \
                required shape (see the repository's change-note README):");
            for (path, why) in review.findings {
                let _ = writeln!(err, "  {}: {why}", show(path.as_bytes()));
            }
            let _ = writeln!(err, "{FIX}");
            1
        }
    }
}

// The same bounded reader accepts synthetic Git replies in the fixtures below.
type Reader<'a> = dyn FnMut(&[&str], Option<&[u8]>, &[&str], usize) -> Option<Vec<u8>> + 'a;

fn index_error() -> Fault {
    Unreadable("the index of this repository cannot be read".into())
}

fn records(raw: &[u8]) -> Result<impl Iterator<Item = &str>, Fault> {
    let text = std::str::from_utf8(raw).map_err(|_| index_error())?;
    if !text.is_empty() && !text.ends_with('\0') {
        return Err(index_error());
    }
    Ok(text.split_terminator('\0'))
}

struct Entry<'a> {
    mode: &'a str,
    oid: &'a str,
}

impl Entry<'_> {
    fn regular(&self) -> bool {
        matches!(self.mode, "100644" | "100755")
    }
}

fn entry(row: &str) -> Result<(&str, Entry<'_>, bool), Fault> {
    let (meta, path) = row.split_once('\t').ok_or_else(index_error)?;
    let mut parts = meta.split(' ');
    let mode = parts.next().ok_or_else(index_error)?;
    let oid = parts.next().ok_or_else(index_error)?;
    let stage = parts.next().ok_or_else(index_error)?;
    if path.is_empty()
        || parts.next().is_some()
        || mode.len() != 6
        || !mode.bytes().all(|b| matches!(b, b'0'..=b'7'))
        || !matches!(oid.len(), 40 | 64)
        || !oid.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(index_error());
    }
    Ok((path, Entry { mode, oid }, stage == "0"))
}

// Like Gen3's _resource_git(index=True): keep GIT_INDEX_FILE but don't
// let ambient repository/object selectors choose another product's resources.
const RESOURCE_DROP: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
];

fn resource(read: &mut Reader<'_>, path: &str) -> Result<Option<Vec<u8>>, Fault> {
    // A literal listing of the first component includes every possible
    // non-directory ancestor. A symlink must not masquerade as absence.
    let top = path.split('/').next().ok_or_else(index_error)?;
    let rows = read(
        &["ls-files", "--stage", "-z", "--full-name", "--", top],
        None,
        RESOURCE_DROP,
        INDEX_CAP,
    )
    .ok_or_else(index_error)?;
    let mut leaf = None;
    for row in records(&rows)? {
        let (name, item, merged) = entry(row)?;
        let ancestor = path.strip_prefix(name).is_some_and(|s| s.starts_with('/'));
        if name != path && !ancestor {
            continue;
        }
        if !merged || leaf.is_some() {
            return Err(Unreadable(format!("unmerged release resource: {name}")));
        }
        if ancestor {
            return Err(Invalid(format!(
                "release resource ancestor is not a directory: {name}"
            )));
        }
        if !item.regular() {
            return Err(Invalid(format!(
                "release resource is not a regular file: {name}"
            )));
        }
        leaf = Some(item.oid);
    }
    let Some(oid) = leaf else { return Ok(None) };
    let body = read(
        &["cat-file", "blob", oid],
        None,
        RESOURCE_DROP,
        RESOURCE_CAP,
    )
    .ok_or_else(|| Unreadable("cannot read selected release resources (cat-file)".into()))?;
    std::str::from_utf8(&body)
        .map_err(|_| Invalid("selected release resource is not UTF-8".into()))?;
    Ok(Some(body))
}

fn selected_readme(bytes: Option<&[u8]>) -> Result<String, Fault> {
    let Some(bytes) = bytes else {
        return Ok(README.into());
    };
    let body = decode_strict(bytes).map_err(|err| match err {
        StrictDecodeError::DuplicateMember => Invalid("duplicate release resource field".into()),
        StrictDecodeError::Json(err) => Invalid(format!("invalid {RESOURCE}: {err}")),
    })?;
    let keys = ["changelog", "changes_readme", "omit", "tool"];
    let fields = body
        .as_object()
        .filter(|fields| {
            body["version"].as_u64() == Some(1)
                && keys.iter().all(|key| fields.contains_key(*key))
                && fields.keys().all(|key| {
                    keys.contains(&key.as_str()) || matches!(key.as_str(), "version" | "installer")
                })
        })
        .ok_or_else(|| {
            Invalid(format!(
                "{RESOURCE} must declare version 1 and {}; only installer is optional",
                keys.join(", ")
            ))
        })?;
    let bad_path = || Invalid("release resource must be a normalized relative file path".into());
    for (key, value) in fields {
        if key == "version" {
            continue;
        }
        let path = value.as_str().ok_or_else(bad_path)?;
        if path.is_empty()
            || path.starts_with('-')
            || path.contains(['\\', ':'])
            || path.bytes().any(|b| b < 32)
        {
            return Err(bad_path());
        }
        if path.split('/').any(|part| matches!(part, "" | "." | "..")) {
            return Err(Invalid(format!(
                "release resource escapes or is not normalized: {}",
                repr(path)
            )));
        }
    }
    Ok(fields["changes_readme"]
        .as_str()
        .ok_or_else(bad_path)?
        .into())
}

// Gen3 lists the top level of a staged-only temp root. Even a nested
// instruction file adds its parent there, but a direct README isn't a note.
fn misplaced(review: &mut Review, path: &str, readme: &str) {
    let Some(name) = path.strip_prefix(CHANGES) else {
        return;
    };
    let top = name.split_once('/').map_or(name, |(top, _)| top);
    let rel = format!("{CHANGES}{top}");
    if rel != README && rel != readme {
        review.findings.insert(
            rel,
            "the fold takes only a file named <lane>.md directly under changes/".into(),
        );
    }
}

fn inspect(read: &mut Reader<'_>) -> Result<Review, Fault> {
    let diff = read(
        &[
            "diff",
            "--cached",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=none",
            "--",
            CHANGES,
        ],
        None,
        &[],
        INDEX_CAP,
    )
    .ok_or_else(index_error)?;
    let touched: BTreeSet<_> = records(&diff)?.collect();
    let mut review = Review::default();
    if touched.is_empty() {
        return Ok(review);
    }
    let rows = read(
        &["ls-files", "--stage", "-z", "--full-name", "--", CHANGES],
        None,
        &[],
        INDEX_CAP,
    )
    .ok_or_else(index_error)?;
    let mut staged = BTreeMap::new();
    for row in records(&rows)? {
        let (path, item, merged) = entry(row)?;
        if !merged {
            return Err(Unreadable(format!(
                "unmerged entry under {CHANGES}: {}",
                show(path.as_bytes())
            )));
        }
        if touched.contains(path)
            && path.starts_with(CHANGES)
            && staged.insert(path, item).is_some()
        {
            return Err(index_error());
        }
    }
    let readme = selected_readme(resource(read, RESOURCE)?.as_deref())?;
    let has_instructions = resource(read, &readme)?.is_some();
    staged.remove(README);
    staged.remove(readme.as_str());
    if staged.is_empty() {
        return Ok(review); // deletions / instructions alone
    }
    if has_instructions {
        misplaced(&mut review, &readme, &readme);
    } else {
        review.findings.insert(
            readme.clone(),
            "missing: it says how to write a change note".into(),
        );
    }

    // Bind every materialized entry to a complete blob, including non-notes.
    let input: String = staged
        .values()
        .map(|item| format!("{}\n", item.oid))
        .collect();
    let batch = read(
        &["cat-file", "--batch"],
        Some(input.as_bytes()),
        &[],
        BATCH_CAP,
    )
    .ok_or_else(|| Unreadable("cannot read the staged notes within the read bound".into()))?;
    let mut rest = batch.as_slice();
    for (path, item) in staged {
        let missing = || {
            Unreadable(format!(
                "cannot read the staged blob of {}",
                show(path.as_bytes())
            ))
        };
        let (body, tail) = next_blob(rest, item.oid).ok_or_else(missing)?;
        rest = tail;
        if !has_instructions {
            continue; // the missing README supersedes shape findings
        }
        if path[CHANGES.len()..].contains('/') || !path.ends_with(".md") {
            misplaced(&mut review, path, &readme);
            continue;
        }
        let text = std::str::from_utf8(body).map_err(|_| missing())?;
        if let Some(why) = shape_finding(text) {
            review.findings.insert(path.into(), why);
            if item.regular() {
                if let Some(after) = bulleted(text) {
                    review.edits.insert(
                        path.into(),
                        ProposedEdit {
                            mode: item.mode.into(),
                            oid: item.oid.into(),
                            before: text.into(),
                            after,
                        },
                    );
                }
            }
        }
    }
    if !rest.is_empty() {
        return Err(index_error());
    }
    Ok(review)
}

fn next_blob<'a>(bytes: &'a [u8], oid: &str) -> Option<(&'a [u8], &'a [u8])> {
    let end = bytes.iter().position(|&b| b == b'\n')?;
    let header = std::str::from_utf8(&bytes[..end]).ok()?;
    let size = header
        .strip_prefix(oid)?
        .strip_prefix(" blob ")?
        .parse()
        .ok()?;
    let (body, tail) = bytes[end + 1..].split_at_checked(size)?;
    Some((body, tail.strip_prefix(b"\n")?))
}

fn space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\x1c'..='\x1f')
}

// Python str.splitlines, after treating CRLF as one separator.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.split_terminator([
        '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
    ])
}

fn heading(line: &str) -> Option<&str> {
    let bare = line.trim_start_matches('#');
    ((1..=6).contains(&(line.len() - bare.len())) && (bare.is_empty() || bare.starts_with(space)))
        .then(|| bare.trim_start_matches(space))
}

fn opens_block(line: &str) -> bool {
    heading(line).is_some()
        || line.starts_with(['>', '|'])
        || line.starts_with("---")
        || line.starts_with("```")
}

fn shape_finding(text: &str) -> Option<String> {
    let text = text.replace("\r\n", "\n");
    let (mut opened, mut above) = (false, false);
    let mut bad = lines(&text).enumerate().filter_map(|(i, line)| {
        let blank = line.trim_matches(space).is_empty();
        let bullet = line.starts_with("- ");
        let continues = opened && (line.starts_with([' ', '\t']) || (above && !opens_block(line)));
        opened |= bullet;
        above = !blank;
        (!blank && !bullet && !continues).then_some((i + 1, line))
    });
    let first = bad.next();
    let sample = |line: &str| {
        repr(
            &line
                .trim_matches(space)
                .chars()
                .take(60)
                .collect::<String>(),
        )
    };
    if !text.trim_matches(space).starts_with("- ") {
        let detail = if let Some((number, line)) = first {
            let more = match bad.count() {
                0 => String::new(),
                1 => " (and 1 more line of this file is neither a '- ' bullet nor a continuation of one)".into(),
                n => format!(" (and {n} more lines of this file are neither a '- ' bullet nor a continuation of one)"),
            };
            format!("line {number} opens none: {}{more}", sample(line))
        } else {
            "this note is empty".into()
        };
        return Some(format!(
            "a change note is one or more markdown bullets, each opening with '- '; {detail}. \
            A note is the changelog line for the change, not a design document."
        ));
    }
    let (number, line) = first?;
    let why = if line.starts_with("## ") {
        "is a '## ' heading, which ends the fold's version section there, so every note path-sorted after this one falls outside the release"
    } else {
        "is neither a '- ' bullet nor a continuation of one, so the fold would take it as prose"
    };
    Some(format!(
        "a change note is one or more markdown bullets ({README}), every line a '- ' bullet or \
        a continuation of one; line {number} {why}: {}",
        sample(line)
    ))
}

/// Gen3 task/11983: a title and body become one bullet. Preserve existing
/// bullets, indented lines and lazy continuations. Rejudge the proposed bytes.
fn bulleted(text: &str) -> Option<String> {
    let text = text.replace("\r\n", "\n");
    let mut lines = lines(&text).skip_while(|line| line.trim_matches(space).is_empty());
    let first = lines.next()?;
    let authored = first.starts_with("- ");
    let mut body = if authored {
        first.to_owned()
    } else {
        format!("- {}", heading(first).unwrap_or(first).trim_matches(space))
    };
    let mut above = true;
    for line in lines {
        body.push('\n');
        if line.trim_matches(space).is_empty() {
            above = false;
            continue;
        }
        if authored
            && (line.starts_with("- ")
                || line.starts_with([' ', '\t'])
                || (above && !opens_block(line)))
        {
            body.push_str(line);
        } else {
            body.push_str("  ");
            body.push_str(heading(line).unwrap_or(line));
        }
        above = true;
    }
    body.truncate(body.trim_end_matches(space).len());
    body.push('\n');
    shape_finding(&body).is_none().then_some(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTE: &str = "changes/probe.md";
    const DECL: &str = r#"{"version":1,"tool":"release.py","omit":"omit","changelog":"log","changes_readme":"docs/Notes.md","installer":"install"}"#;

    // Synthetic replies only: no process, repository, hooks or checkout.
    #[derive(Default)]
    struct Fixture {
        diff: String,
        rows: String,
        blobs: BTreeMap<String, Vec<u8>>,
    }

    impl Fixture {
        fn stage(&mut self, path: &str, mode: &str, text: &str) -> String {
            let oid = format!("{:040x}", self.blobs.len() + 1);
            self.rows.push_str(&format!("{mode} {oid} 0\t{path}\0"));
            self.blobs.insert(oid.clone(), text.as_bytes().to_vec());
            oid
        }

        fn review(&self) -> Result<Review, Fault> {
            inspect(&mut |args, input, drop, cap| {
                let bytes = match args {
                    ["diff", "--cached", "--name-only", "-z", "--no-renames", "--no-ext-diff", "--no-textconv", "--ignore-submodules=none", "--", CHANGES] => {
                        self.diff.as_bytes().to_vec()
                    }
                    ["ls-files", "--stage", "-z", "--full-name", "--", top] => {
                        assert_eq!(
                            drop,
                            if *top == CHANGES {
                                &[][..]
                            } else {
                                RESOURCE_DROP
                            }
                        );
                        self.rows
                            .split_terminator('\0')
                            .filter(|row| {
                                let (_, path) = row.split_once('\t').unwrap();
                                path == *top
                                    || path.starts_with(&format!("{}/", top.trim_end_matches('/')))
                            })
                            .flat_map(|row| row.bytes().chain([0]))
                            .collect()
                    }
                    ["cat-file", "blob", oid] => {
                        assert_eq!(drop, RESOURCE_DROP);
                        assert!(!drop.contains(&"GIT_INDEX_FILE"));
                        self.blobs.get(*oid)?.clone()
                    }
                    ["cat-file", "--batch"] => {
                        let mut out = Vec::new();
                        for oid in std::str::from_utf8(input.unwrap()).unwrap().lines() {
                            let blob = self.blobs.get(oid)?;
                            writeln!(out, "{oid} blob {}", blob.len()).unwrap();
                            out.extend_from_slice(blob);
                            out.push(b'\n');
                        }
                        out
                    }
                    _ => panic!("unexpected read {args:?}"),
                };
                (bytes.len() < cap).then_some(bytes)
            })
        }
    }

    fn output(result: Result<Review, Fault>) -> (i32, String) {
        let mut err = Vec::new();
        let rc = report(result, &mut err);
        (rc, String::from_utf8(err).unwrap())
    }

    #[test]
    fn no_change_deletions_and_instructions_alone_are_silent() {
        let quiet = (0, String::new());
        assert_eq!(
            output(inspect(&mut |args, _, _, _| {
                assert_eq!(args[0], "diff");
                Some(Vec::new())
            })),
            quiet
        );
        let mut f = Fixture::default();
        f.stage("changes/old.md", "100644", "Already broken");
        f.diff = "changes/removed.md\0changes/README.md\0".into();
        assert_eq!(output(f.review()), quiet);
        f.stage(README, "100644", "# Instructions");
        assert_eq!(output(f.review()), quiet);
        f.stage(NOTE, "100644", "- A real staged note.\n");
        f.diff.push_str("changes/probe.md\0");
        assert_eq!(output(f.review()), quiet);
    }

    #[test]
    fn refusal_names_the_path_and_exact_recovery_then_clears() {
        let mut f = Fixture::default();
        f.stage("changes/probe.txt", "100644", "- Summary\n");
        f.diff = "changes/probe.txt\0".into();
        let (rc, missing) = output(f.review());
        assert_eq!(rc, 1);
        assert!(missing.contains("changes/README.md: missing: it says how to write a change note"));
        f.stage(README, "100644", "instructions");
        assert_eq!(output(f.review()), (1, format!("[fab change-note] REFUSED: this commit's staged changes/ entries are not \
            release notes in the required shape (see the repository's change-note README):\n  changes/probe.txt: \
            the fold takes only a file named <lane>.md directly under changes/\n{FIX}\n")));
        f.diff = "changes/plan/b.md\0changes/plan/a.md\0changes/probe.md\0".into();
        f.stage("changes/plan/a.md", "100644", "# Misplaced");
        f.stage("changes/plan/b.md", "100644", "- Nested");
        f.stage(NOTE, "100644", " \n\t");
        let review = f.review().unwrap();
        assert_eq!(
            review
                .findings
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["changes/plan", NOTE]
        );
        assert!(review.findings[NOTE].contains("this note is empty"));
        assert!(review.edits.is_empty());
        let mut fixed = Fixture {
            diff: f.diff,
            ..Default::default()
        };
        fixed.stage(README, "100644", "instructions");
        fixed.stage(NOTE, "100644", "- Summary\n");
        assert_eq!(output(fixed.review()), (0, String::new()));
    }

    #[test]
    fn proposed_edit_is_bound_to_staged_mode_oid_and_bytes_not_a_pass() {
        let mut f = Fixture::default();
        let before = "\r\n# Lane plan\r\n\r\nInvestigate.\n\n## Design\n\n```\ncode\n```\n";
        let after = "- Lane plan\n\n  Investigate.\n\n  Design\n\n  ```\n  code\n  ```\n";
        let oid = f.stage(NOTE, "100755", before);
        f.stage(README, "100644", "instructions");
        f.stage("changes/link.md", "120000", "target");
        f.diff = "changes/probe.md\0changes/link.md\0".into();
        let review = f.review().unwrap();
        assert_eq!(review.edits.len(), 1);
        assert_eq!(
            review.edits[NOTE],
            ProposedEdit {
                mode: "100755".into(),
                oid,
                before: before.into(),
                after: after.into(),
            }
        );
        assert!(
            review.findings[NOTE].contains("line 2 opens none: '# Lane plan' (and 5 more lines")
        );
        assert!(review.findings.contains_key("changes/link.md"));
        let (rc, report) = output(Ok(review));
        assert_eq!(rc, 1);
        assert!(!report.contains("REWROTE"));
        assert_eq!(shape_finding(after), None);
    }

    #[test]
    fn folds_lazy_lines_but_never_a_version_heading_or_new_block() {
        for good in [
            "- First\r\nlazy\n\n  indented\n\tcontinued\n- Next\n",
            "- One\n####### seven\n##not a heading",
        ] {
            assert_eq!(shape_finding(good), None);
        }
        for block in ["# title", "######", "> quote", "---", "```", "| table"] {
            assert!(shape_finding(&format!("- First\n{block}"))
                .unwrap()
                .contains("line 2 is neither"));
        }
        assert!(shape_finding("- Summary\u{2028}## Design")
            .unwrap()
            .contains("line 2 is a '## ' heading, which ends the fold's version section"));
        assert!(shape_finding("Title\nBody")
            .unwrap()
            .contains("and 1 more line of this file is neither"));
        assert!(shape_finding(&"é".repeat(61))
            .unwrap()
            .contains(&repr(&"é".repeat(60))));
        for (source, want) in [
            ("First.\n\nSecond.\n", "- First.\n\n  Second.\n"),
            ("- Explain.\n\n## Design\n", "- Explain.\n\n  Design\n"),
            (
                "- Measured.\nlazy\n\nBare prose.\n",
                "- Measured.\nlazy\n\n  Bare prose.\n",
            ),
            (
                "- One\n> block\n- Two\n  body\n",
                "- One\n  > block\n- Two\n  body\n",
            ),
        ] {
            assert!(shape_finding(source).is_some());
            assert_eq!(bulleted(source).as_deref(), Some(want));
            assert_eq!(shape_finding(want), None);
        }
        for empty in ["", "\n \n", "##\n", "- \n"] {
            assert!(bulleted(empty).is_none());
        }
    }

    #[test]
    fn selected_resources_are_strict_and_never_fall_back() {
        for bad in [
            DECL.replace("1,", "true,"),
            DECL.replace("1,", "1.0,"),
            DECL.replace("1,", "1,\"version\":1,"),
            DECL.replace("installer", "unknown"),
            DECL.replace("install\"", "../install\""),
            DECL.replace("omit\":\"omit", "omit\":\"-option"),
            DECL.replace("docs/", "/"),
            DECL.replace("docs/", "docs//"),
            "{}".into(),
        ] {
            assert!(
                matches!(selected_readme(Some(bad.as_bytes())), Err(Invalid(_))),
                "{bad}"
            );
        }
        let mut f = Fixture::default();
        f.stage(RESOURCE, "100644", DECL);
        f.stage(README, "100644", "# stale instructions");
        f.stage(NOTE, "100644", "- Summary");
        f.diff = "changes/README.md\0changes/probe.md\0".into();
        assert!(output(f.review()).1.contains("docs/Notes.md: missing"));
        f.stage("docs/Notes.md", "100644", "# selected");
        assert_eq!(output(f.review()), (0, String::new()));
        for (path, reason) in [
            (".fab", "ancestor is not a directory"),
            (RESOURCE, "not a regular file"),
        ] {
            let mut bad = Fixture::default();
            bad.stage(path, "120000", "target");
            bad.diff = f.diff.clone();
            let (rc, report) = output(bad.review());
            assert_eq!(rc, 1);
            assert!(report.contains(reason) && report.contains("no fallback was used"));
        }
    }

    // Exercise the product verb against an isolated Git directory. No hook,
    // commit, checkout, global configuration or real index is involved.
    struct Sandbox(Repo);

    impl Sandbox {
        fn new(format: &str) -> Self {
            use std::os::unix::fs::DirBuilderExt;
            let salt = hex_encode(&random_bytes::<16>().unwrap());
            let root = std::env::temp_dir().join(format!("rail-change-note-{salt}"));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&root)
                .unwrap();
            let mut repo = Repo::at(root.canonicalize().unwrap());
            repo.env = [
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_CONFIG_COUNT", "0"),
                ("GIT_CONFIG_PARAMETERS", ""),
                ("GIT_ALLOW_PROTOCOL", ""),
                ("GIT_NO_LAZY_FETCH", "1"),
                ("GIT_NO_REPLACE_OBJECTS", "1"),
            ]
            .map(|(key, value)| (key.into(), value.into()))
            .to_vec();
            let mut selectors = RESOURCE_DROP.to_vec();
            selectors.push("GIT_INDEX_FILE");
            git(
                &repo,
                &[
                    "init",
                    "--quiet",
                    "--template=",
                    &format!("--object-format={format}"),
                ],
                None,
                &selectors,
                INDEX_CAP,
            )
            .expect("isolated git init");
            for (key, path) in [
                ("GIT_DIR", ".git"),
                ("GIT_COMMON_DIR", ".git"),
                ("GIT_WORK_TREE", ""),
                ("GIT_OBJECT_DIRECTORY", ".git/objects"),
            ] {
                repo.env
                    .push((key.into(), repo.root.join(path).to_str().unwrap().into()));
            }
            repo.env.extend([
                ("GIT_ALTERNATE_OBJECT_DIRECTORIES".into(), String::new()),
                ("GIT_NAMESPACE".into(), String::new()),
                ("GIT_INDEX_FILE".into(), ".git/fixture.index".into()),
            ]);
            Self(repo)
        }

        fn stage(&self, path: &str, mode: &str, bytes: &[u8]) -> String {
            let hash = git(
                &self.0,
                &["hash-object", "-w", "--stdin"],
                Some(bytes),
                &[],
                4096,
            )
            .unwrap();
            let oid = String::from_utf8(hash).unwrap().trim().to_owned();
            self.stage_oid(path, mode, &oid);
            oid
        }

        fn stage_oid(&self, path: &str, mode: &str, oid: &str) {
            let row = format!("{mode} {oid} 0\t{path}\0");
            git(
                &self.0,
                &["update-index", "-z", "--index-info"],
                Some(row.as_bytes()),
                &[],
                INDEX_CAP,
            )
            .unwrap();
        }

        fn staged(&self, path: &str) -> Vec<u8> {
            git(
                &self.0,
                &["cat-file", "blob", &format!(":{path}")],
                None,
                &[],
                BATCH_CAP,
            )
            .unwrap()
        }

        fn invoke(&self) -> (i32, String) {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let rc = super::super::rail_staged::invoke(
                &self.0,
                "change-note",
                &["--staged".into()],
                &mut out,
                &mut err,
            );
            assert!(out.is_empty());
            (rc, String::from_utf8(err).unwrap())
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0.root);
        }
    }

    #[test]
    fn writer_dispatch_repairs_only_selected_entries_and_leaves_worktree_alone() {
        for format in ["sha1", "sha256"] {
            let mut f = Sandbox::new(format);
            f.0.env.push(("GIT_INDEX_FILE".into(), ".git/index".into()));
            f.stage(NOTE, "100644", b"different index\n");
            f.0.env.pop();
            let default = f.0.root.join(".git/index");
            let untouched = std::fs::read(&default).unwrap();
            let other = f.stage("other.txt", "100644", b"unrelated\n");
            f.stage(README, "100644", b"# Instructions\n");
            f.stage(NOTE, "100755", b"# Title\n\nBody.\n");
            let second = "changes/second, note.md";
            f.stage(second, "100644", b"- Summary\n## Design\n");
            std::fs::create_dir(f.0.root.join("changes")).unwrap();
            std::fs::write(f.0.root.join(NOTE), b"unstaged edit\n").unwrap();
            std::fs::write(f.0.root.join(second), b"- Summary\n## Design\n").unwrap();
            let (rc, message) = f.invoke();
            assert_eq!(rc, 0, "{message}");
            for path in [NOTE, second] {
                assert!(
                    message.contains(&format!("[fab change-note] REWROTE {path} ")),
                    "{message}"
                );
            }
            assert!(message.contains("worktree left untouched"));
            assert_eq!(f.staged(NOTE), b"- Title\n\n  Body.\n");
            assert_eq!(f.staged(second), b"- Summary\n  Design\n");
            let rows = String::from_utf8(index_rows(&f.0).unwrap()).unwrap();
            assert!(rows.contains(&format!("100644 {other} 0\tother.txt\0")));
            assert!(rows
                .split_terminator('\0')
                .any(|row| row.starts_with("100755 ") && row.ends_with("\tchanges/probe.md")));
            assert_eq!(
                std::fs::read(f.0.root.join(NOTE)).unwrap(),
                b"unstaged edit\n"
            );
            assert_eq!(
                std::fs::read(f.0.root.join(second)).unwrap(),
                b"- Summary\n## Design\n"
            );
            assert_eq!(std::fs::read(&default).unwrap(), untouched);
            assert_eq!(f.invoke(), (0, String::new()));
            assert!(!f.0.root.join(".git/fixture.index.lock").exists());
        }
    }

    #[test]
    fn writer_preserves_other_refusals_and_does_not_follow_links() {
        let f = Sandbox::new("sha1");
        f.stage(README, "100644", b"instructions");
        f.stage(NOTE, "100644", b"First.\n\nSecond.\n");
        f.stage("changes/empty.md", "100644", b"");
        f.stage("changes/link.md", "120000", b"target");
        let (rc, message) = f.invoke();
        assert_eq!(rc, 1, "{message}");
        assert!(message.contains("REWROTE changes/probe.md"), "{message}");
        assert!(
            message.contains("REFUSED:")
                && message.contains("changes/empty.md:")
                && message.contains("changes/link.md:")
        );
        assert_eq!(f.staged(NOTE), b"- First.\n\n  Second.\n");
        assert_eq!(f.staged("changes/link.md"), b"target");
        assert!(!f.0.root.join("changes").exists());
    }

    #[test]
    fn writer_stale_mode_blob_unreadable_and_lock_contention_never_publish() {
        let f = Sandbox::new("sha1");
        f.stage(README, "100644", b"instructions");
        f.stage(NOTE, "100644", b"Original\n");
        let plan = scan(&f.0).unwrap();
        assert!(plan.edits.contains_key(NOTE));
        let index = f.0.root.join(".git/fixture.index");
        let lock = f.0.root.join(".git/fixture.index.lock");
        std::fs::write(&lock, b"another writer").unwrap();
        let before = std::fs::read(&index).unwrap();
        let (rc, message) = f.invoke();
        assert_eq!(rc, 1, "{message}");
        assert!(!message.contains("REWROTE"));
        assert_eq!(std::fs::read(&lock).unwrap(), b"another writer");
        assert_eq!(std::fs::read(&index).unwrap(), before);
        std::fs::remove_file(&lock).unwrap();
        let refuses = || {
            let before = std::fs::read(&index).unwrap();
            let mut err = Vec::new();
            assert!(rewrite(&f.0, &plan, &mut err).is_err());
            assert!(err.is_empty());
            assert_eq!(std::fs::read(&index).unwrap(), before);
            assert!(!lock.exists());
        };
        f.stage(NOTE, "100755", b"Original\n");
        refuses();
        f.stage(NOTE, "100644", b"Another edit\n");
        refuses();
        f.stage_oid(NOTE, "100644", &"1".repeat(40));
        refuses();
    }

    #[test]
    fn unreadable_index_unmerged_or_truncated_blob_warns_not_clean() {
        let mut f = Fixture {
            diff: "changes/probe.md\0".into(),
            ..Default::default()
        };
        f.stage(README, "100644", "instructions");
        let oid = f.stage(NOTE, "100644", "- Summary");
        f.blobs.remove(&oid);
        let missing = f.review();
        f.rows = f
            .rows
            .replace(" 0\tchanges/probe.md", " 2\tchanges/probe.md");
        let unmerged = f.review();
        f.diff.pop();
        for result in [
            missing,
            unmerged,
            f.review(),
            inspect(&mut |_, _, _, _| None),
        ] {
            let (rc, warning) = output(result);
            assert_eq!(rc, 0);
            assert!(warning.starts_with("[fab change-note] WARNING:"));
            assert!(warning.ends_with("the staged change-note check was NOT taken\n"));
        }
        let sha256 = "a".repeat(64);
        assert!(entry(&format!("100644 {sha256} 0\t{NOTE}")).is_ok());
        for frame in ["blob 3\nab", "blob 3\nabc", "tree 3\nabc\n", "missing\n"] {
            assert!(next_blob(format!("{sha256} {frame}").as_bytes(), &sha256).is_none());
        }
    }
}
