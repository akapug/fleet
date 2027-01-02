
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub(super) const GIT_TIMEOUT: Duration = Duration::from_secs(60);
/// git's mode for a gitlink: it names a commit, not lines.
pub const GITLINK: &[u8] = b"160000";

/// One git call's answer: rc (None when it missed the deadline), stdout, stderr.
pub struct Out {
    /// git's exit status, or None when the call could not be made at all (an exec failure): NOT a verdict.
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

#[cfg(test)]
thread_local! {
    static COMMITGUARD_GIT_EXECS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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

    /// Share the ancestry verdict, but run in the hook's Git view and keep failed reads intact.
    pub(super) fn ancestor(&self, anc: &str, tip: &str) -> Result<bool, Out> {
        crate::land::git::ancestor_with(anc, tip, |args| {
            let out = self.git(args);
            (out.rc.unwrap_or(-1), out)
        })
    }

    pub fn git_in(&self, args: &[&str], stdin: Option<&[u8]>) -> Out {
        self.git_read(args, stdin, &[], usize::MAX)
    }

    pub(super) fn git_within(&self, args: &[&str], timeout: Duration) -> Out {
        self.git_bounded(args, None, &[], usize::MAX, timeout)
    }

    /// One git read with an environment overlay laid over the caller's, for a value read off the repository's own
    /// config (an `--local` read the caller's environment must not answer for; `GIT_CONFIG`, which turns `--local`
    /// into an error git gives every key, is dropped).
    pub(super) fn git_local(&self, args: &[&str]) -> Out {
        let mut repo = self.clone();
        repo.env.push(("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()));
        repo.env.push(("GIT_CONFIG_SYSTEM".into(), "/dev/null".into()));
        repo.env.push(("GIT_CONFIG_NOSYSTEM".into(), "1".into()));
        repo.env.push(("GIT_ALLOW_PROTOCOL".into(), "file:ssh".into()));
        repo.git_read(args, None, &["GIT_CONFIG"], usize::MAX)
    }

    pub(super) fn git_read(&self, args: &[&str], stdin: Option<&[u8]>, drop: &[&str], max_bytes: usize) -> Out {
        self.git_bounded(args, stdin, drop, max_bytes, GIT_TIMEOUT)
    }

    /// Whether the files under `root` answer the rev-parse questions below as git would under this environment, `var`
    /// the process's part of it.
    ///
    /// git gives every commit hook `GIT_INDEX_FILE` and `GIT_PREFIX`, and a linked worktree's hook `GIT_DIR` too: the
    /// first two move none of these answers, and the third moves none while it names the git dir the files lead to and
    /// `root` is the work tree's top (with `GIT_DIR` set git takes the directory it runs in for the top).
    fn can_read_files(&self, drop: &[&str], var: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
        const STEERING: [&str; 8] = [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_NAMESPACE",
            "GIT_CEILING_DIRECTORIES",
            "GIT_DISCOVERY_ACROSS_FILESYSTEM",
        ];
        STEERING.iter().all(|k| {
            if self.env.iter().any(|(ek, _)| ek == k) {
                return false;
            }
            match var(k).filter(|_| !drop.contains(k)) {
                None => true,
                Some(dir) if *k == "GIT_DIR" => self.is_the_top_of(Path::new(&dir)),
                Some(_) => false,
            }
        })
    }

    fn is_the_top_of(&self, git_dir: &Path) -> bool {
        let found = fleetd_infra::revlist_cache::gitdirs_no_spawn(&self.root);
        let top = fleetd_infra::revlist_cache::show_toplevel_no_spawn(&self.root);
        found.is_some_and(|(found, _)| std::fs::canonicalize(self.root.join(git_dir)).is_ok_and(|named| named == found))
            && top.is_some_and(|top| std::fs::canonicalize(&self.root).is_ok_and(|root| root == top))
    }

    /// One git call with a per-call environment overlay, its own deadline and output bound: the push
    /// rung's live reads (`history.rs`) and the staged rails' bounded reads (`staged::Index`) share it.
    /// `env` lays over the repository's own and `drop` removes after both. Err when git cannot start;
    /// `Out::rc` is None when the call missed `timeout`.
    pub(super) fn git_ex(&self, args: &[&str], stdin: Option<&[u8]>, env: &[(String, String)], drop: &[&str], max_bytes: usize, timeout: Duration) -> Result<Out, std::io::Error> {
        #[cfg(test)]
        COMMITGUARD_GIT_EXECS.with(|c| c.set(c.get() + 1));
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(&self.root);
        for (k, v) in self.env.iter().chain(env.iter()) {
            cmd.env(k, v);
        }
        for key in drop {
            cmd.env_remove(key);
        }
        fleetd_infra::child::capped(&mut cmd, stdin, timeout, max_bytes).map(|b| Out {
            rc: if b.finished() { Some(b.code().unwrap_or(-1)) } else { None },
            out: b.out,
            err: b.err,
        })
    }

    fn git_bounded(&self, args: &[&str], stdin: Option<&[u8]>, drop: &[&str], max_bytes: usize, timeout: Duration) -> Out {
        if stdin.is_none() && self.can_read_files(drop, |k| std::env::var_os(k)) {
            let hit: Option<String> = match args {
                ["rev-parse", "--show-toplevel"] => {
                    fleetd_infra::revlist_cache::show_toplevel_no_spawn(&self.root)
                        .and_then(|p| p.to_str().map(|s| format!("{s}\n")))
                }
                ["rev-parse", "--absolute-git-dir"] => {
                    fleetd_infra::revlist_cache::gitdirs_no_spawn(&self.root)
                        .and_then(|(g, _)| g.to_str().map(|s| format!("{s}\n")))
                }
                ["rev-parse", "--path-format=absolute", "--git-common-dir"] => {
                    fleetd_infra::revlist_cache::gitdirs_no_spawn(&self.root)
                        .and_then(|(_, c)| c.to_str().map(|s| format!("{s}\n")))
                }
                ["rev-parse", "--verify", "--quiet" | "-q", "HEAD"] => {
                    fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(&self.root, "HEAD")
                        .map(|sha| format!("{sha}\n"))
                }
                ["rev-parse", "--verify", "--quiet" | "-q", spec] if spec.starts_with("refs/") => {
                    fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(&self.root, spec)
                        .map(|sha| format!("{sha}\n"))
                }
                _ => None,
            };
            if let Some(text) = hit {
                let bytes = text.into_bytes();
                if bytes.len() <= max_bytes {
                    return Out { rc: Some(0), out: bytes, err: Vec::new() };
                }
            }
        }
        match self.git_ex(args, stdin, &[], drop, max_bytes, timeout) {
            Ok(out) => out,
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

pub(super) mod staged {
    use super::{Repo, GIT_TIMEOUT};

    /// The staged rails' view of a repository.
    pub struct Index {
        repo: Repo,
        env: Vec<(String, String)>,
    }

    impl Index {
        /// `repo` as the staged door reads it: original objects, no lazy fetch, no
        /// protocol helpers. The environment rides each call, so a cloned or shadowed
        /// repo (change-note's temporary index) cannot lose it.
        pub fn open(repo: &Repo) -> Index {
            Index {
                repo: repo.clone(),
                env: [
                    ("GIT_NO_REPLACE_OBJECTS", "1"),
                    ("GIT_NO_LAZY_FETCH", "1"),
                    ("GIT_ALLOW_PROTOCOL", ""),
                ]
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            }
        }

        /// The repository the reads run against.
        pub fn repo(&self) -> &Repo {
            &self.repo
        }

        /// One bounded git read with the door's flags. None on a failed, timed-out
        /// or possibly-cut answer — never an empty pass.
        pub fn read(&self, args: &[&str], stdin: Option<&[u8]>, drop: &[&str], cap: usize) -> Option<Vec<u8>> {
            // The union of the four copies' flags, the strict end of each difference:
            // no pager, no replace objects, no optional locks, literal pathspecs,
            // no fsmonitor, no hooks. No --no-lazy-fetch argv: git older than 2.44
            // exits 129 on it; GIT_NO_LAZY_FETCH=1 in env covers it and is ignored
            // harmlessly where unsupported.
            let mut argv = vec![
                "--no-pager",
                "--no-replace-objects",
                "--no-optional-locks",
                "--literal-pathspecs",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
            ];
            argv.extend_from_slice(args);
            let out = self.repo.git_ex(&argv, stdin, &self.env, drop, cap, GIT_TIMEOUT).ok()?;
            // A capped child can still exit zero with just a prefix of a stream; a
            // full buffer on either stream may be a cut, never the whole answer.
            (out.ok() && out.out.len() < cap && out.err.len() < cap).then_some(out.out)
        }

        /// `git ls-files --stage -z --full-name --cached -- paths` (no paths: the
        /// whole index), the one staged-index listing every rung asks for.
        pub fn entries(&self, paths: &[&str], drop: &[&str], cap: usize) -> Option<Vec<u8>> {
            let mut args = vec!["ls-files", "--cached", "--stage", "-z", "--full-name", "--"];
            args.extend_from_slice(paths);
            self.read(&args, None, drop, cap)
        }

        /// The NUL-separated records of a `-z` listing, each without its NUL. None
        /// when a nonempty answer does not end in NUL: a cut stream is not a shorter
        /// list. Interior empty records are yielded; each rung judges them its own way.
        pub fn records(raw: &[u8]) -> Option<impl Iterator<Item = &[u8]> + '_> {
            if !raw.is_empty() && !raw.ends_with(b"\0") {
                return None;
            }
            Some(raw.split_inclusive(|b| *b == 0).map(|row| &row[..row.len() - 1]))
        }

        /// One index record's `<mode> <oid> <stage>` meta and its path, split at the
        /// tab. What the fields then mean is the rung's own check.
        pub fn row(record: &[u8]) -> Option<(&[u8], &[u8])> {
            let tab = record.iter().position(|b| *b == b'\t')?;
            Some((&record[..tab], &record[tab + 1..]))
        }
    }
}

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

pub fn staged_entries(repo: &Repo) -> Result<Vec<Entry>, String> {
    let o = repo.git(&["diff", "--cached", "--name-status", "-z", "-M", "--no-ext-diff", "--diff-filter=ACMRT"]);
    if !o.ok() {
        return Err(format!("git diff --cached failed: {}", show(o.err_text().as_bytes())));
    }
    entries(&o.out)
}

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
    let Ok(raw) = fleetd_infra::fs::read_regular(&repo.root.join(rel)) else { return parents };
    for oid in String::from_utf8_lossy(&raw).split_whitespace() {
        if !parents.iter().any(|p| p == oid) {
            parents.push(oid.to_owned());
        }
    }
    parents
}

/// [`commit_parents`], and in a merge git completes itself the merged sides it names only in the environment: git runs
/// pre-merge-commit before it writes MERGE_HEAD (builtin/merge.c sets GITHEAD_<oid> for each side). For the private-name
/// change rung, which credits of these parents the published trunk's lines and nothing else.
pub fn merging_parents(repo: &Repo) -> Vec<String> {
    let mut parents = commit_parents(repo);
    if parents.len() == 1 {
        let named = std::env::vars_os().map(|(k, _)| k).chain(repo.env.iter().map(|(k, _)| k.into()));
        for key in named {
            let Some(oid) = key.to_str().and_then(|k| k.strip_prefix("GITHEAD_")) else { continue };
            // A side HEAD already holds is no merge of it: a word left in the environment by an earlier one.
            let hex = (oid.len() == 40 || oid.len() == 64) && oid.bytes().all(|b| b.is_ascii_hexdigit());
            if hex && matches!(repo.ancestor(oid, "HEAD"), Ok(false)) && !parents.iter().any(|p| p == oid) {
                parents.push(oid.to_owned());
            }
        }
    }
    parents
}

pub fn parents_or_head(repo: &Repo) -> Vec<String> {
    let p = commit_parents(repo);
    if p.is_empty() { vec!["HEAD".to_owned()] } else { p }
}

/// Where main stands in a repository that names no trunk of its own.
const PUBLISHED_REFS: [&str; 2] = ["refs/remotes/origin/HEAD", "refs/remotes/origin/main"];

/// The main this repository publishes, (label, oid): the tracking ref of the remote and branch it names (fab.trunkRemote,
/// fab.trunkRef), origin's only where it names none. A named one that is not here is why, never a leftover origin, and a
/// local branch is never one: it can hold what nobody published.
fn published_trunk(repo: &Repo) -> Result<Option<(String, String)>, String> {
    let named = crate::land::shared::named_trunk(&repo.root)?;
    let refs = match &named {
        None => PUBLISHED_REFS.map(str::to_owned).to_vec(),
        Some((remote, branch)) if remote == "." => return Err(format!("fab.trunkRemote is ., and the local branch {branch} can hold what nobody published")),
        Some((remote, branch)) => vec![format!("refs/remotes/{remote}/{branch}")],
    };
    for r in &refs {
        let o = repo.git(&["rev-parse", "--verify", "--quiet", &format!("{r}^{{commit}}")]);
        let t = o.text().trim().to_owned();
        if o.ok() && !t.is_empty() {
            return Ok(Some((r["refs/remotes/".len()..].to_owned(), t)));
        }
    }
    match named {
        Some((remote, _)) => Err(format!("looked for {}, which is not here (git fetch {remote})", refs[0])),
        None => Ok(None),
    }
}

pub fn trunk_credit(repo: &Repo, parents: &[String]) -> (Vec<(String, String)>, Option<String>) {
    let (label, oid) = match published_trunk(repo) {
        Ok(Some(trunk)) => trunk,
        Ok(None) => return (Vec::new(), None),
        Err(why) => return (Vec::new(), Some(format!("no line is credited to main: {why}"))),
    };
    let mut credit = Vec::new();
    for r in parents.iter().skip(1) {
        if *r != oid && matches!(repo.ancestor(r, &oid), Ok(true)) {
            credit.push((r.clone(), format!("parent {}, which {label} contains", &r[..r.len().min(12)])));
        }
    }
    credit.push((oid, label));
    (credit, None)
}

/// The staged changes that are this commit's own. A merge stages every file its other parents bring, and a file whose blob and
/// mode one of them already holds adds no line: [`diff_ranges`] credits each of its lines to that parent, so a scan of added
/// lines reads only what differs from every parent and answers the same. Any other commit's staged changes are all its own.
pub fn own_entries(repo: &Repo, mut entries: Vec<Entry>, parents: &[String]) -> Result<Vec<Entry>, String> {
    for p in parents.iter().skip(1) {
        let o = repo.git(&["diff", "--cached", "--name-only", "-z", "--no-renames", "--no-ext-diff", p, "--"]);
        if !o.ok() {
            return Err(format!("git diff --cached {p} failed: {}", show(o.err_text().as_bytes())));
        }
        let differs: BTreeSet<&[u8]> = o.out.split(|b| *b == 0).collect();
        entries.retain(|e| differs.contains(e.path.as_slice()));
    }
    Ok(entries)
}

/// Where a `git cat-file --batch` stream breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BatchGap {
    /// No LF ends the header line.
    Head,
    /// The size field is no number.
    Size,
    /// The size plus its position overflows.
    Overflow,
    /// The declared body or its trailing LF is not all there.
    Body,
}

impl BatchGap {
    /// The words [`parse_batch_blobs`] has always given each break.
    fn text(self) -> String {
        match self {
            BatchGap::Head => "truncated git cat-file header".into(),
            BatchGap::Size => "git cat-file named no size".into(),
            BatchGap::Overflow => "git cat-file size overflow".into(),
            BatchGap::Body => "truncated git cat-file body".into(),
        }
    }
}

/// One step of a `git cat-file --batch` answer at `at` of `out`.
pub(super) enum BatchStep<'a> {
    /// `<oid> <type> <size>`: the header's first two fields, the body without its
    /// trailing LF, and where the next record starts.
    Record { oid: &'a [u8], kind: &'a [u8], body: &'a [u8], next: usize },
    /// Any other header line — `<oid> missing` among them — as its bytes without
    /// the LF, and where the next record starts.
    Line { head: &'a [u8], next: usize },
}

/// One record (or one bare header line) of a `git cat-file --batch` answer, read at `at`.
pub(super) fn batch_step(out: &[u8], at: usize) -> Result<BatchStep<'_>, BatchGap> {
    let nl = out[at..].iter().position(|b| *b == b'\n').map(|p| at + p).ok_or(BatchGap::Head)?;
    let head: Vec<&[u8]> = out[at..nl].split(|b| *b == b' ').collect();
    let next = nl + 1;
    if head.len() != 3 {
        return Ok(BatchStep::Line { head: &out[at..nl], next });
    }
    let size: usize = String::from_utf8_lossy(head[2]).parse().map_err(|_| BatchGap::Size)?;
    let end = next.checked_add(size).ok_or(BatchGap::Overflow)?;
    if out.get(end) != Some(&b'\n') {
        return Err(BatchGap::Body);
    }
    Ok(BatchStep::Record { oid: head[0], kind: head[1], body: &out[next..end], next: end + 1 })
}

fn parse_batch_blobs(out: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut found = BTreeMap::new();
    let mut at = 0usize;
    while at < out.len() {
        match batch_step(out, at).map_err(BatchGap::text)? {
            BatchStep::Record { oid, kind, body, next } => {
                if kind == b"blob" {
                    found.insert(String::from_utf8_lossy(oid).into_owned(), body.to_vec());
                }
                at = next;
            }
            BatchStep::Line { next, .. } => at = next,
        }
    }
    Ok(found)
}

/// `git cat-file --batch` over `oids`: oid -> bytes, for each blob it found.
pub fn batch_blobs(repo: &Repo, oids: &BTreeSet<String>) -> Result<BTreeMap<String, Vec<u8>>, String> {
    if oids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let input: String = oids.iter().map(|o| format!("{o}\n")).collect();
    let o = repo.git_in(&["cat-file", "--batch"], Some(input.as_bytes()));
    if !o.ok() {
        return Err(format!("git cat-file failed: {}", o.err_text()));
    }
    parse_batch_blobs(&o.out)
}

/// One blob by oid (`git cat-file blob`), or None.
pub fn blob(repo: &Repo, spec: &str) -> Option<Vec<u8>> {
    let o = repo.git(&["cat-file", "blob", spec]);
    o.ok().then_some(o.out)
}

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

/// The lines that `commit` has and `base` has not in one file, as [`hunk_ranges`] reads them. `old`: the name it had there.
pub(super) fn ranges_between(repo: &Repo, base: &str, commit: &str, old: Option<&[u8]>, path: &[u8]) -> Result<Option<Vec<(usize, usize)>>, String> {
    // A name that is no text can not be asked for, and then every line counts.
    if [Some(path), old].into_iter().flatten().any(|p| std::str::from_utf8(p).is_err()) {
        return Ok(None);
    }
    let lit = |p: &[u8]| String::from_utf8_lossy(p).into_owned();
    let mut args: Vec<String> = ["--literal-pathspecs", "-c", "diff.algorithm=histogram", "diff", "-U0", "--no-color", "--no-ext-diff", "--no-textconv", "-M", base, commit, "--"]
        .iter().map(|s| (*s).to_owned()).collect();
    args.extend(old.map(lit));
    args.push(lit(path));
    let o = repo.git(&args.iter().map(String::as_str).collect::<Vec<_>>());
    if !o.ok() {
        return Err(format!("git diff failed for {}: {}", show(path), show(o.err_text().as_bytes())));
    }
    Ok(hunk_ranges(&o.out))
}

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

/// The `-U0` patch of the staged change to `paths` against `base` (empty: HEAD).
pub fn staged_patch(repo: &Repo, base: &str, paths: &[&str]) -> Result<Vec<u8>, String> {
    let mut args = vec!["--literal-pathspecs", "diff", "--cached", "-U0", "--no-color", "--no-ext-diff", "--no-renames", "--src-prefix=a/", "--dst-prefix=b/"];
    if !base.is_empty() {
        args.push(base);
    }
    args.push("--");
    args.extend(paths);
    let o = repo.git(&args);
    if o.ok() { Ok(o.out) } else { Err(format!("git diff --cached failed for {} path(s): {}", paths.len(), o.err_text())) }
}

/// Each path's patch, as [`staged_patch`] of that path alone gives it.
pub type Patches = BTreeMap<String, Vec<u8>>;

/// How many paths one git is handed: far below what an argument list holds.
const PATHS_PER_GIT: usize = 500;

/// [`staged_patch`] of many paths, taken apart by file. A line of a hunk starts with `+`, `-`, a space or `\`, so a line that
/// starts `diff --git ` opens a file, and with no renames its two names are one. A path git writes any other way (quoted) is
/// not in the answer: the caller reads that one alone.
pub fn staged_patches(repo: &Repo, base: &str, paths: &[&str]) -> Result<Patches, String> {
    let mut out = Patches::new();
    for some in paths.chunks(PATHS_PER_GIT) {
        let wanted: BTreeMap<Vec<u8>, &str> = some.iter().map(|p| (format!("diff --git a/{p} b/{p}\n").into_bytes(), *p)).collect();
        let patch = staged_patch(repo, base, some)?;
        let mut at: Option<&str> = None;
        for line in patch.split_inclusive(|b| *b == b'\n') {
            if line.starts_with(b"diff --git ") {
                at = wanted.get(line).copied();
            }
            if let Some(p) = at {
                out.entry(p.to_owned()).or_default().extend_from_slice(line);
            }
        }
    }
    Ok(out)
}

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

pub fn intersect_added(per: &[Vec<Vec<u8>>]) -> Option<Vec<u8>> {
    let first = per.first()?;
    let mut keep: BTreeSet<&Vec<u8>> = first.iter().collect();
    for lines in &per[1..] {
        let these: BTreeSet<&Vec<u8>> = lines.iter().collect();
        keep = keep.intersection(&these).copied().collect();
    }
    Some(first.iter().filter(|l| keep.contains(l)).cloned().collect::<Vec<_>>().join(&b'\n'))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A new repository, whose git calls are counted in `trace`; `f` names what it is for.
    fn repo(f: &str) -> (Repo, PathBuf) {
        let root = std::env::temp_dir().join(format!("commit-git-{f}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("work")).unwrap();
        std::fs::write(root.join("needles"), "madeup-needle\n").unwrap();
        let mut repo = Repo { root: root.join("work"), env: vec![("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()), ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("FAB_PRIVATE_NEEDLES".into(), root.join("needles").to_string_lossy().into_owned())] };
        assert!(repo.git(&["init", "-q"]).ok());
        let trace = root.join("trace");
        repo.env.push(("GIT_TRACE2_EVENT".into(), trace.to_string_lossy().into_owned()));
        (repo, trace)
    }

    fn commit(repo: &Repo) {
        assert!(repo.git(&["-c", "user.name=Ann", "-c", "user.email=ann@example.com", "commit", "-q", "-m", "c"]).ok());
    }

    /// The staged scans ask git by the commit, not by the file.
    #[test]
    fn the_staged_scans_start_as_many_gits_for_sixty_files_as_for_two() {
        let (repo, trace) = repo("count");
        let starts = |files: usize| {
            for n in 0..files {
                std::fs::write(repo.root.join(format!("f{n}.rs")), format!("// file {n} of {files}\n")).unwrap();
            }
            assert!(repo.git(&["add", "-A"]).ok());
            let _ = std::fs::remove_file(&trace);
            assert!(super::super::conflict::scan_staged(&repo).unwrap().0.is_empty());
            assert!(super::super::secret::staged_hits(&repo, &fleetd_infra::regex::secret_patterns_default()).unwrap().is_empty());
            assert!(super::super::nevertrack::scan(&repo).unwrap().violations.is_empty());
            let n = std::fs::read_to_string(&trace).unwrap().matches("\"event\":\"version\"").count();
            assert!(n > 5, "the trace counted {n}");
            commit(&repo);
            n
        };
        starts(1);
        assert_eq!(starts(2), starts(60));
        let _ = std::fs::remove_dir_all(repo.root.parent().unwrap());
    }

    /// The never-track scan does not read what main holds at the same path; a byte more, a lane's own file in the
    /// merge, or no main to compare with, and it does. The secret scan takes no word from the local copy of main: it
    /// leaves out only what a merged parent holds.
    // danger: secret: a token or private word that rides in beside main's files must still be refused.
    #[test]
    fn never_track_leaves_out_what_the_trunk_holds_and_the_secret_scan_does_not() {
        let (repo, _) = repo("trunk");
        let git = |args: &[&str]| assert!(repo.git(&[&["-c", "user.name=Ann", "-c", "user.email=ann@example.com"], args].concat()).ok(), "{args:?}");
        let planted = |of: &str| format!("madeup-needle\n{}\n", fleetd_infra::crypto::sha256_hex(of.as_bytes()));
        let put = |name: &str, text: &str| {
            std::fs::write(repo.root.join(name), text).unwrap();
            git(&["add", name]);
        };
        let refused = || -> (Vec<String>, Vec<String>) {
            let secret = super::super::secret::staged_hits(&repo, &fleetd_infra::regex::secret_patterns_default()).unwrap();
            let secret: BTreeSet<String> = secret.into_iter().map(|(path, ..)| path).collect();
            let never: BTreeSet<String> = super::super::nevertrack::scan(&repo).unwrap().violations.iter().map(|v| v.split(':').next().unwrap().to_owned()).collect();
            (secret.into_iter().collect(), never.into_iter().collect())
        };
        let both = |names: &[&str]| -> (Vec<String>, Vec<String>) { let n: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect(); (n.clone(), n) };
        put("base", "base\n");
        commit(&repo);
        git(&["branch", "lane"]);
        put("held", &planted("held"));
        commit(&repo);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&["checkout", "-q", "-B", "trunk"]);
        git(&["checkout", "-q", "lane"]);
        git(&["checkout", "trunk", "--", "held"]);
        assert_eq!(refused(), (vec!["held".to_owned()], vec![]), "main's file as main holds it, outside a merge");
        put("held", &format!("{}\n", planted("held")));
        put("elsewhere", &planted("held"));
        assert_eq!(refused(), both(&["elsewhere", "held"]), "a byte more, and the same text at another path");
        git(&["reset", "-q", "--hard"]);
        git(&["checkout", "trunk", "--", "held"]);
        git(&["update-ref", "-d", "refs/remotes/origin/main"]);
        assert_eq!(refused(), both(&["held"]), "no main to compare with");
        git(&["update-ref", "refs/remotes/origin/main", "trunk"]);
        git(&["reset", "-q", "--hard"]);
        put("lane", "lane\n");
        commit(&repo);
        git(&["merge", "-q", "--no-commit", "--no-ff", "trunk"]);
        put("own", &planted("own"));
        assert_eq!(refused(), both(&["own"]), "a lane file inside the merge of main");
        let _ = std::fs::remove_dir_all(repo.root.parent().unwrap());
    }

    /// One patch taken apart is the patch of each path alone; a name git quotes is left for the caller to read alone.
    #[test]
    fn many_paths_patches_are_each_paths_own() {
        let (repo, _) = repo("patches");
        let put = |name: &str, text: &[u8]| std::fs::write(repo.root.join(name), text).unwrap();
        let names = ["plain.rs", "with space.rs", "sp b/plain", "bin", "gone-lines", "kind", "new", "tab\there", "caf\u{e9}"];
        std::fs::create_dir(repo.root.join("sp b")).unwrap();
        for n in names.iter().filter(|n| **n != "new") {
            put(n, b"one\ntwo\n");
        }
        assert!(repo.git(&["add", "-A"]).ok());
        commit(&repo);
        for n in names {
            put(n, b"one\ndiff --git a/plain.rs b/plain.rs\nthree");
        }
        put("bin", b"\0\x01");
        put("gone-lines", b"one\n");
        std::fs::remove_file(repo.root.join("kind")).unwrap();
        std::os::unix::fs::symlink("elsewhere", repo.root.join("kind")).unwrap();
        assert!(repo.git(&["add", "-A"]).ok());
        let got = staged_patches(&repo, "", &names).unwrap();
        for n in names {
            let alone = staged_patch(&repo, "", &[n]).unwrap();
            assert!(!alone.is_empty(), "{n}");
            match got.get(n) {
                Some(p) => assert_eq!(String::from_utf8_lossy(p), String::from_utf8_lossy(&alone), "{n}"),
                None => assert!(["tab\there", "caf\u{e9}"].contains(&n), "{n} is missing"),
            }
        }
        let _ = std::fs::remove_dir_all(repo.root.parent().unwrap());
    }

    #[test]
    fn batch_blobs_framing_handles_empty_binary_missing_and_rejects_truncation() {
        let oid_empty = "1".repeat(40);
        let oid_bin = "2".repeat(40);
        let oid_miss = "3".repeat(40);
        let oid_tree = "4".repeat(40);
        let bin: &[u8] = b"\x00\xff\xfe\r\nline2\n";
        let mut raw = Vec::new();
        raw.extend_from_slice(format!("{oid_empty} blob 0\n\n").as_bytes());
        raw.extend_from_slice(format!("{oid_miss} missing\n").as_bytes());
        raw.extend_from_slice(format!("{oid_tree} tree 3\nabc\n").as_bytes());
        raw.extend_from_slice(format!("{oid_bin} blob {}\n", bin.len()).as_bytes());
        raw.extend_from_slice(bin);
        raw.push(b'\n');

        let parsed = parse_batch_blobs(&raw).expect("valid batch stream");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed.get(&oid_empty).map(Vec::as_slice), Some(&b""[..]));
        assert_eq!(parsed.get(&oid_bin).map(Vec::as_slice), Some(bin));
        assert!(!parsed.contains_key(&oid_miss));
        assert!(!parsed.contains_key(&oid_tree));

        assert!(parse_batch_blobs(format!("{oid_bin} blob 5").as_bytes()).is_err(), "truncated header");
        assert!(parse_batch_blobs(format!("{oid_bin} blob 5\nabc").as_bytes()).is_err(), "short body");
        assert!(parse_batch_blobs(format!("{oid_bin} blob 3\nabcX").as_bytes()).is_err(), "missing trailing LF");
    }

    /// toplevel, dirs, and rev-parse HEAD must answer in-process with 0 git spawns when env is clean.
    #[test]
    fn commitguard_repo_rev_parse_queries_spawn_zero_git() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let top = std::env::temp_dir().join(format!("g5-cg-nospawn-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        std::fs::create_dir_all(&top).unwrap();
        let top = std::fs::canonicalize(&top).unwrap();
        let sh = |args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(&top)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        sh(&["init", "-q", "-b", "main"]);
        std::fs::write(top.join("a.txt"), "1\n").unwrap();
        sh(&["add", "a.txt"]);
        sh(&["commit", "-q", "-m", "init"]);
        let head = sh(&["rev-parse", "HEAD"]);

        let repo = Repo::at(&top);
        let before = COMMITGUARD_GIT_EXECS.with(std::cell::Cell::get);
        assert_eq!(repo.toplevel(), Some(top.clone()));
        assert_eq!(repo.dirs(), Some((top.join(".git"), top.join(".git"))));
        assert_eq!(repo.git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]).text().trim(), top.join(".git").to_str().unwrap());
        assert_eq!(repo.git(&["rev-parse", "--verify", "--quiet", "HEAD"]).text().trim(), head);
        assert_eq!(COMMITGUARD_GIT_EXECS.with(std::cell::Cell::get) - before, 0, "commitguard rev-parse queries must spawn 0 git processes");

        let _ = std::fs::remove_dir_all(&top);
    }

    /// danger: refusal: a commit hook's environment reads the files only where git would answer the same.
    #[test]
    fn a_commit_hooks_environment_reads_the_files_only_where_git_answers_the_same() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("g5-cg-hookenv-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(base.join("main")).unwrap();
        let base = std::fs::canonicalize(&base).unwrap();
        let (main, linked) = (base.join("main"), base.join("linked"));
        let git = |dir: &Path, env: &[(&str, &Path)], args: &[&str]| -> String {
            let mut cmd = Command::new("git");
            cmd.arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]).args(args);
            cmd.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
            cmd.envs(env.iter().copied());
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&main, &[], &["init", "-q", "-b", "main"]);
        git(&main, &[], &["commit", "-q", "--allow-empty", "-m", "init"]);
        git(&main, &[], &["worktree", "add", "-q", "-b", "lane", linked.to_str().unwrap()]);
        std::fs::create_dir(linked.join("sub")).unwrap();
        let linked_dir = main.join(".git/worktrees/linked");
        let index = linked_dir.join("index");
        let main_dir = main.join(".git");
        let asks = |root: &Path, set: &[(&str, &Path)]| {
            Repo::at(root).can_read_files(&[], |k| set.iter().find(|(name, _)| *name == k).map(|(_, v)| v.as_os_str().to_owned()))
        };
        let hook: [(&str, &Path); 3] = [("GIT_DIR", &linked_dir), ("GIT_INDEX_FILE", &index), ("GIT_PREFIX", Path::new(""))];
        assert!(asks(&linked, &hook), "a linked worktree's hook at its top");
        assert!(asks(&main, &hook[1..]), "a main checkout's hook");
        assert_eq!(git(&linked, &hook, &["rev-parse", "--show-toplevel"]), linked.to_str().unwrap());
        assert_eq!(git(&linked, &hook, &["rev-parse", "--absolute-git-dir"]), linked_dir.to_str().unwrap());
        // Below the top git answers the directory it runs in; the files would answer the top.
        assert!(!asks(&linked.join("sub"), &hook));
        // Another repository's GIT_DIR, or anything else that steers git.
        assert!(!asks(&linked, &[("GIT_DIR", &main_dir)]));
        assert!(!asks(&linked, &[("GIT_WORK_TREE", &linked)]));
        assert!(!asks(&linked, &[("GIT_COMMON_DIR", &main_dir)]));
        // A linked checkout can use Git's own symbolic-link format. Its parent is never the main checkout's HEAD.
        git(&linked, &[], &["commit", "-q", "--allow-empty", "-m", "lane parent"]);
        git(&linked, &[], &["-c", "core.preferSymlinkRefs=true", "symbolic-ref", "HEAD", "refs/heads/lane"]);
        let mut repo = Repo::at(&linked);
        repo.env.push(("GIT_INDEX_FILE".into(), index.to_string_lossy().into_owned()));
        let lane = git(&linked, &hook, &["rev-parse", "--verify", "--quiet", "HEAD"]);
        assert_ne!(lane, git(&main, &[], &["rev-parse", "HEAD"]));
        assert_eq!(commit_parents(&repo), vec![lane]);
        let _ = std::fs::remove_dir_all(&base);
    }
}
