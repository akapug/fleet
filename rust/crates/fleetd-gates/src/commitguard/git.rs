//! The staged-set reads every commit-door rung shares (gen3 land/pushhook/scanners/conflict_marker.py `_git`,
//! `staged_entries`, `_index_blobs`, `_diff_ranges`, `_hunk_ranges`; nevertrack.py `commit_parents`, `_parse_added`,
//! `_added_lines`, `_intersect_added`, `batch_objects`). One git per question, each bounded at gen3's 60 s.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// gen3's per-call bound (`subprocess.run(..., timeout=60)`).
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
/// git's mode for a gitlink: it names a commit, not lines.
pub const GITLINK: &[u8] = b"160000";
pub const SYMLINK: &[u8] = b"120000";

/// One git call's answer: rc (None when it missed the deadline), stdout, stderr.
pub struct Out {
    pub rc: Option<i32>,
    pub out: Vec<u8>,
    pub err: Vec<u8>,
}

impl Out {
    pub fn ok(&self) -> bool {
        self.rc == Some(0)
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.out).into_owned()
    }
    pub fn err_text(&self) -> String {
        String::from_utf8_lossy(&self.err).trim().to_owned()
    }
}

/// The repository a rung judges: git runs with this directory as its cwd, and with `env` laid over the caller's.
#[derive(Clone, Debug)]
pub struct Repo {
    pub root: PathBuf,
    pub env: Vec<(String, String)>,
}

impl Repo {
    pub fn at(root: impl Into<PathBuf>) -> Repo {
        Repo { root: root.into(), env: Vec::new() }
    }

    /// The view pack-objects sends: no replacement objects, but keep its graft settings.
    pub(super) fn original_objects(&self) -> Repo {
        let mut repo = self.clone();
        repo.env.push(("GIT_NO_REPLACE_OBJECTS".into(), "1".into()));
        repo
    }

    /// `self` with gen3's stricter history view (`_NO_REPLACE`), also ignoring grafts.
    pub fn no_replace(&self) -> Repo {
        let mut repo = self.original_objects();
        repo.env.push(("GIT_GRAFT_FILE".into(), "/dev/null".into()));
        repo
    }

    /// An environment variable as this repository's rungs read it: the overlay first, then the process.
    pub fn var(&self, key: &str) -> Option<String> {
        self.env.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.clone()).or_else(|| std::env::var(key).ok()).filter(|v| !v.is_empty())
    }

    pub fn git(&self, args: &[&str]) -> Out {
        self.git_in(args, None)
    }

    pub fn git_in(&self, args: &[&str], stdin: Option<&[u8]>) -> Out {
        self.git_read(args, stdin, &[], usize::MAX)
    }

    /// One git call bounded by `timeout` instead of gen3's 60 s (a network read a setting bounds).
    pub(super) fn git_within(&self, args: &[&str], timeout: Duration) -> Out {
        self.git_bounded(args, None, &[], usize::MAX, timeout)
    }

    pub(super) fn git_read(&self, args: &[&str], stdin: Option<&[u8]>, drop: &[&str], max_bytes: usize) -> Out {
        self.git_bounded(args, stdin, drop, max_bytes, GIT_TIMEOUT)
    }

    fn git_bounded(&self, args: &[&str], stdin: Option<&[u8]>, drop: &[&str], max_bytes: usize, timeout: Duration) -> Out {
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(&self.root);
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        for key in drop {
            cmd.env_remove(key);
        }
        match fleetd_infra::child::capped(&mut cmd, stdin, timeout, max_bytes) {
            Ok(b) => Out { rc: if b.finished() { Some(b.code().unwrap_or(-1)) } else { None }, out: b.out, err: b.err },
            Err(e) => Out { rc: Some(-1), out: Vec::new(), err: e.to_string().into_bytes() },
        }
    }

    /// The work tree's top (`git rev-parse --show-toplevel`), or None.
    pub fn toplevel(&self) -> Option<PathBuf> {
        let o = self.git(&["rev-parse", "--show-toplevel"]);
        let t = o.text();
        let t = t.trim_end_matches('\n');
        (o.ok() && !t.is_empty()).then(|| PathBuf::from(t))
    }

    /// The absolute git dir and common dir.
    pub fn dirs(&self) -> Option<(PathBuf, PathBuf)> {
        let g = self.git(&["rev-parse", "--absolute-git-dir"]);
        let c = self.git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]);
        let (g, c) = (g.ok().then(|| g.text()), c.ok().then(|| c.text()));
        Some((PathBuf::from(g?.trim_end_matches('\n')), PathBuf::from(c?.trim_end_matches('\n'))))
    }
}

/// gen3 `_show`: a path's bytes as printable text, its control bytes escaped.
pub fn show(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// One staged change: its status letter, its old path (a rename or copy), its path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub status: char,
    pub old: Option<Vec<u8>>,
    pub path: Vec<u8>,
}

/// gen3 `staged_entries`: `git diff --cached --name-status -z -M --diff-filter=ACMRT`.
pub fn staged_entries(repo: &Repo) -> Result<Vec<Entry>, String> {
    let o = repo.git(&["diff", "--cached", "--name-status", "-z", "-M", "--no-ext-diff", "--diff-filter=ACMRT"]);
    if !o.ok() {
        return Err(format!("git diff --cached failed: {}", show(o.err_text().as_bytes())));
    }
    entries(&o.out)
}

/// gen3 `_entries`: the `--name-status -z` records.
pub fn entries(out: &[u8]) -> Result<Vec<Entry>, String> {
    let fields: Vec<&[u8]> = out.split(|b| *b == 0).collect();
    let (mut got, mut i) = (Vec::new(), 0);
    while i < fields.len() && !fields[i].is_empty() {
        let two = matches!(fields[i].first(), Some(b'R' | b'C'));
        let step = if two { 3 } else { 2 };
        if i + step > fields.len() {
            return Err(format!("unparseable --name-status record at {:?}", String::from_utf8_lossy(fields[i])));
        }
        got.push(Entry {
            status: fields[i][0] as char,
            old: two.then(|| fields[i + 1].to_vec()),
            path: fields[i + step - 1].to_vec(),
        });
        i += step;
    }
    Ok(got)
}

/// Stage-0 index entries: path -> (mode, oid).
pub type IndexBlobs = BTreeMap<Vec<u8>, (Vec<u8>, String)>;

/// gen3 `_index_blobs`: stage-0 index entries, path -> (mode, oid).
pub fn index_blobs(repo: &Repo) -> Result<IndexBlobs, String> {
    let o = repo.git(&["ls-files", "-z", "--stage"]);
    if !o.ok() {
        return Err(format!("git ls-files --stage failed: {}", show(o.err_text().as_bytes())));
    }
    let mut blobs = BTreeMap::new();
    for rec in o.out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let Some(tab) = rec.iter().position(|b| *b == b'\t') else { continue };
        let parts: Vec<&[u8]> = rec[..tab].split(|b| *b == b' ').collect();
        if parts.len() == 3 && parts[2] == b"0" {
            blobs.insert(rec[tab + 1..].to_vec(), (parts[0].to_vec(), String::from_utf8_lossy(parts[1]).into_owned()));
        }
    }
    Ok(blobs)
}

/// gen3 nevertrack `commit_parents`: HEAD, then each MERGE_HEAD oid; empty on an unborn branch.
pub fn commit_parents(repo: &Repo) -> Vec<String> {
    let head = repo.git(&["rev-parse", "--verify", "--quiet", "HEAD"]);
    let head = head.text().trim().to_owned();
    if head.is_empty() {
        return Vec::new();
    }
    let mut parents = vec![head];
    let path = repo.git(&["rev-parse", "--git-path", "MERGE_HEAD"]);
    let rel = path.text();
    let rel = rel.trim_end_matches('\n');
    if !path.ok() || rel.is_empty() {
        return parents;
    }
    // fail-open-allow: gen3 commit_parents reads an unreadable MERGE_HEAD as no merge in progress (HEAD alone).
    let Ok(raw) = fleetd_infra::fs::read_regular(&repo.root.join(rel)) else { return parents };
    for oid in String::from_utf8_lossy(&raw).split_whitespace() {
        if !parents.iter().any(|p| p == oid) {
            parents.push(oid.to_owned());
        }
    }
    parents
}

/// gen3 conflict_marker `_parents`: the commit's parents, or HEAD alone.
pub fn parents_or_head(repo: &Repo) -> Vec<String> {
    let p = commit_parents(repo);
    if p.is_empty() { vec!["HEAD".to_owned()] } else { p }
}

/// `git cat-file --batch` over `oids`: oid -> bytes, for each blob it found.
pub fn batch_blobs(repo: &Repo, oids: &BTreeSet<String>) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut found = BTreeMap::new();
    if oids.is_empty() {
        return Ok(found);
    }
    let input: String = oids.iter().map(|o| format!("{o}\n")).collect();
    let o = repo.git_in(&["cat-file", "--batch"], Some(input.as_bytes()));
    if !o.ok() {
        return Err(format!("git cat-file failed: {}", o.err_text()));
    }
    let (out, mut at) = (&o.out, 0usize);
    while at < out.len() {
        let Some(nl) = out[at..].iter().position(|b| *b == b'\n').map(|p| at + p) else { break };
        let head: Vec<&[u8]> = out[at..nl].split(|b| *b == b' ').collect();
        at = nl + 1;
        if head.len() != 3 {
            continue;
        }
        let size: usize = String::from_utf8_lossy(head[2]).parse().map_err(|_| "git cat-file named no size".to_owned())?;
        if head[1] == b"blob" {
            found.insert(String::from_utf8_lossy(head[0]).into_owned(), out[at..(at + size).min(out.len())].to_vec());
        }
        at += size + 1;
    }
    Ok(found)
}

/// One blob by oid (`git cat-file blob`), or None.
pub fn blob(repo: &Repo, spec: &str) -> Option<Vec<u8>> {
    let o = repo.git(&["cat-file", "blob", spec]);
    o.ok().then_some(o.out)
}

/// gen3 `_hunk_ranges`: the new-side line ranges of a `-U0` diff, or None for a binary one.
pub fn hunk_ranges(out: &[u8]) -> Option<Vec<(usize, usize)>> {
    let mut ranges = Vec::new();
    for line in out.split(|b| *b == b'\n') {
        if line.starts_with(b"Binary files ") || line.starts_with(b"GIT binary patch") {
            return None;
        }
        let Some(rest) = line.strip_prefix(b"@@ -") else { continue };
        let Some(plus) = rest.iter().position(|b| *b == b'+') else { continue };
        let tail = &rest[plus + 1..];
        let end = tail.iter().position(|b| *b == b' ').unwrap_or(tail.len());
        let spec = String::from_utf8_lossy(&tail[..end]);
        let (start, count) = match spec.split_once(',') {
            Some((s, c)) => (s.parse::<usize>().ok(), c.parse::<usize>().ok()),
            None => (spec.parse::<usize>().ok(), Some(1)),
        };
        if let (Some(start), Some(count)) = (start, count) {
            if count > 0 {
                ranges.push((start, start + count - 1));
            }
        }
    }
    Some(ranges)
}

/// gen3 `_overlap`.
pub fn overlap(a: &[(usize, usize)], b: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (lo1, hi1) in a {
        for (lo2, hi2) in b {
            let (lo, hi) = ((*lo1).max(*lo2), (*hi1).min(*hi2));
            if lo <= hi {
                out.push((lo, hi));
            }
        }
    }
    out.sort();
    out
}

/// gen3 `_ranges_against`: the staged change's new-side ranges against `base` (none: the index against HEAD).
pub fn ranges_against(repo: &Repo, old: Option<&[u8]>, path: &[u8], base: Option<&str>) -> Result<Option<Vec<(usize, usize)>>, String> {
    let lit = |p: &[u8]| format!(":(literal){}", String::from_utf8_lossy(p));
    let mut args: Vec<String> = ["-c", "diff.algorithm=histogram", "diff", "-U0", "--no-color", "--no-ext-diff", "--no-textconv", "-M", "--cached"]
        .iter().map(|s| (*s).to_owned()).collect();
    if let Some(b) = base {
        args.push(b.to_owned());
    }
    args.push("--".into());
    if let Some(o) = old {
        args.push(lit(o));
    }
    args.push(lit(path));
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let o = repo.git(&refs);
    if !o.ok() {
        return Err(format!("git diff --cached failed for {}: {}", show(path), show(o.err_text().as_bytes())));
    }
    Ok(hunk_ranges(&o.out))
}

/// gen3 `_diff_ranges`: the lines this commit adds to `path`; None reads as every line (a new file, or binary).
pub fn diff_ranges(repo: &Repo, e: &Entry, parents: &[String]) -> Result<Option<Vec<(usize, usize)>>, String> {
    if parents.len() < 2 {
        if e.status == 'A' {
            return Ok(None);
        }
        return ranges_against(repo, e.old.as_deref(), &e.path, None);
    }
    let mut merged: Option<Vec<(usize, usize)>> = None;
    for p in parents {
        let Some(r) = ranges_against(repo, e.old.as_deref(), &e.path, Some(p))? else { continue };
        merged = Some(match merged { None => r, Some(m) => overlap(&m, &r) });
    }
    Ok(merged)
}

/// gen3 nevertrack `_parse_added`: the `+` lines of a `-U0` diff joined by newlines; None for a binary one.
pub fn parse_added(out: &[u8]) -> Option<Vec<u8>> {
    let (mut added, mut in_hunk): (Vec<&[u8]>, bool) = (Vec::new(), false);
    for line in out.split(|b| *b == b'\n') {
        if line.starts_with(b"@@") {
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            if line.starts_with(b"Binary files ") || line.starts_with(b"GIT binary patch") {
                return None;
            }
            continue;
        }
        match line.first() {
            Some(b'+') => added.push(&line[1..]),
            Some(b'-' | b' ' | b'\\') | None => {}
            _ => in_hunk = false,
        }
    }
    Some(added.join(&b'\n'))
}

/// gen3 nevertrack `_intersect_added`: the lines every parent's diff adds, in the first one's order.
pub fn intersect_added(per: &[Vec<Vec<u8>>]) -> Option<Vec<u8>> {
    let first = per.first()?;
    let mut keep: BTreeSet<&Vec<u8>> = first.iter().collect();
    for lines in &per[1..] {
        let these: BTreeSet<&Vec<u8>> = lines.iter().collect();
        keep = keep.intersection(&these).copied().collect();
    }
    Some(first.iter().filter(|l| keep.contains(l)).cloned().collect::<Vec<_>>().join(&b'\n'))
}

/// A blob's oid at `<ref>:<rel>` (`ref` empty: the index), or None.
pub fn blob_oid(repo: &Repo, reference: &str, rel: &str) -> Option<String> {
    let o = repo.git(&["rev-parse", "--verify", "--quiet", &format!("{reference}:{rel}")]);
    let t = o.text().trim().to_owned();
    (o.ok() && !t.is_empty()).then_some(t)
}

/// The path git reports for a hook-relative `--git-path NAME`, absolute.
pub fn git_path(repo: &Repo, name: &str) -> Option<PathBuf> {
    let o = repo.git(&["rev-parse", "--path-format=absolute", "--git-path", name]);
    let t = o.text();
    let t = t.trim_end_matches('\n');
    (o.ok() && !t.is_empty()).then(|| PathBuf::from(t))
}

/// `p` relative to nothing: a byte path as a String.
pub fn rel(p: &[u8]) -> String {
    String::from_utf8_lossy(p).into_owned()
}

pub fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}
