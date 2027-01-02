//! `--repo DIR` (the lane this lands names it): an audited override. A row whose project tag points at one checkout while
//! the commit lives in a second (a `fleet` row, `fleet` registered at a folder that is not the one the commit was made in)
//! cannot be proven from the tag alone; the operator passes `--repo` and the door proves the citation THERE, in that
//! checkout's own trunk, and every other check still stands. It is checked before the project's repos, so the override is
//! the first and often only lookup, and the refusal names it.

use crate::git::{has_git_bin_override, Git, How, Ran};
use fleetd_infra::fs::realpath_lossy as real;
use crate::settings::FIELD_MAX;
use fleetd_bones::seat_passes::lifecycle::same_seat;
use crate::record::Row;
use crate::text;
use crate::gitread::oid;
use crate::vcs::{self, Repo, SELECTION_ENV};
use crate::{kept::Kept, vcs::Caps};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};

const COMMIT_META_CAP: usize = 512;
const COMMIT_META_MAX_BYTES: usize = 4 << 20;
const COMMIT_MSG_ITEM_MAX: usize = 64 << 10;

/// File extensions recognized as cited repo paths in task rows (shared by task filing hints, planlead, and rowmove).
pub const STALE_TARGET_SUFFIXES: &[&str] = &[
    ".rs", ".py", ".go", ".ts", ".tsx", ".js", ".mjs", ".sh", ".toml", ".json", ".jsonl", ".yaml", ".yml", ".md", ".sql",
];

type TouchedCacheKey = (PathBuf, String, bool);
type TouchedCacheVal = (u64, usize, Vec<String>);
type MessageCacheKey = (PathBuf, String);
type MessageCacheVal = (u64, usize, CachedMessage);
struct CachedMessage {
    body: String,
    landed_tip: Option<(Stamp, String)>,
}
type Stamp = (i64, u32, u64, u64);
type FileStamp = Option<Stamp>;
type TrunkRefStamp = [FileStamp; 11];
type TrunkRefVal = (u64, usize, TrunkRefStamp, String);

#[derive(Default)]
struct CommitMetaCache {
    seq: u64,
    bytes: usize,
    touched: HashMap<TouchedCacheKey, TouchedCacheVal>,
    messages: HashMap<MessageCacheKey, MessageCacheVal>,
    trunk_refs: HashMap<PathBuf, TrunkRefVal>,
}

impl CommitMetaCache {
    fn entry_count(&self) -> usize {
        self.touched.len() + self.messages.len() + self.trunk_refs.len()
    }

    fn evict_for(&mut self, needed: usize) {
        while self.entry_count() >= COMMIT_META_CAP
            || self.bytes.saturating_add(needed) > COMMIT_META_MAX_BYTES
        {
            let old_t = self.touched.iter().min_by_key(|(_, (s, _, _))| *s).map(|(k, (s, _, _))| (*s, k.clone()));
            let old_m = self.messages.iter().min_by_key(|(_, (s, _, _))| *s).map(|(k, (s, _, _))| (*s, k.clone()));
            let old_r = self.trunk_refs.iter().min_by_key(|(_, (s, _, _, _))| *s).map(|(k, (s, _, _, _))| (*s, k.clone()));
            let best = [
                old_t.as_ref().map(|(s, _)| (*s, 0u8)),
                old_m.as_ref().map(|(s, _)| (*s, 1u8)),
                old_r.as_ref().map(|(s, _)| (*s, 2u8)),
            ]
            .into_iter()
            .flatten()
            .min_by_key(|(s, _)| *s);
            match best {
                Some((_, 0)) => {
                    if let Some((_, kt)) = old_t {
                        if let Some((_, b, _)) = self.touched.remove(&kt) {
                            self.bytes = self.bytes.saturating_sub(b);
                        }
                    }
                }
                Some((_, 1)) => {
                    if let Some((_, km)) = old_m {
                        if let Some((_, b, _)) = self.messages.remove(&km) {
                            self.bytes = self.bytes.saturating_sub(b);
                        }
                    }
                }
                Some((_, 2)) => {
                    if let Some((_, kr)) = old_r {
                        if let Some((_, b, _, _)) = self.trunk_refs.remove(&kr) {
                            self.bytes = self.bytes.saturating_sub(b);
                        }
                    }
                }
                _ => break,
            }
        }
    }
}

static COMMIT_META_CACHE: OnceLock<Mutex<CommitMetaCache>> = OnceLock::new();

fn commit_meta_cache() -> &'static Mutex<CommitMetaCache> {
    COMMIT_META_CACHE.get_or_init(|| {
        Mutex::new(CommitMetaCache::default())
    })
}

fn path_stamp(path: &Path) -> FileStamp {
    std::fs::symlink_metadata(path).ok().map(metadata_stamp)
}

fn metadata_stamp(m: std::fs::Metadata) -> Stamp {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    #[cfg(unix)]
    let stamp = (m.mtime(), m.mtime_nsec() as u32, m.len(), m.ino());
    #[cfg(not(unix))]
    let stamp = (0, 0, m.len(), 0);
    stamp
}

fn trunk_ref_stamp(git_dir: &Path, common: &Path) -> Option<TrunkRefStamp> {
    let cfg_path = common.join("config");
    // Reuse paused's settled .git/config cache (up to 1 MiB) so warm closes pay zero rchar and
    // large repos like fleet (~741 KB config) still cache trunk_ref fail-closed against [include.
    if crate::paused::config_has_include(common) != Some(false) {
        return None;
    }
    Some([
        path_stamp(&cfg_path),
        path_stamp(&git_dir.join("config.worktree")),
        path_stamp(&common.join("packed-refs")),
        path_stamp(&common.join("refs/heads")),
        path_stamp(&common.join("refs/remotes")),
        path_stamp(&common.join("refs/remotes/origin")),
        path_stamp(&common.join("refs/remotes/origin/HEAD")),
        path_stamp(&common.join("refs/heads/main")),
        path_stamp(&common.join("refs/heads/master")),
        path_stamp(&common.join("refs/remotes/origin/main")),
        path_stamp(&common.join("refs/remotes/origin/master")),
    ])
}

fn common_cache_key(repo: &Path) -> PathBuf {
    fleetd_infra::revlist_cache::gitdirs_no_spawn(repo)
        .map(|(_, common)| common)
        .unwrap_or_else(|| std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf()))
}

pub(crate) const EXTRA_REPOS_KEY: &str = "tasks.commit_proof.extra_repos";

pub(crate) const LANE_REPOS_KEY: &str = "tasks.commit_proof.lane_repos";

const ACCEPTED: &str = "A close citing a commit is accepted when every sha it names is a commit on the trunk (`git merge-base --is-ancestor <sha> <trunk>`), and, when the row names a path, the commit touches it.";

const UNHELD: &str = "could not be checked in any repository";

pub fn path_ref(text: &str) -> bool {
    let b = text.as_bytes();
    if b.is_empty() || b[0] == b'/' || b[0] == b'~' || text.contains("://") {
        return false;
    }
    let Some((stem, ext)) = text.rsplit_once('.') else { return false };
    !stem.is_empty()
        && stem.contains('/')
        && !ext.is_empty()
        && ext.len() <= 8
        && ext.bytes().all(|c| c.is_ascii_alphanumeric())
        && text
            .split('/')
            .all(|seg| !seg.is_empty() && seg.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')))
}

const CITE_FIELDS: [&str; 5] = ["title", "next", "criteria", "refs", "touched"];
/// How deep a cited field's arrays and objects are walked for their strings.
const CITE_DEPTH: usize = 4;

/// The repo paths a row cites, in field order, each once, at most `max`: each token of its title, next, criteria, refs and
/// touched (split at whitespace, quotes, brackets and list punctuation) that is a repo path once trailing sentence
/// punctuation, a `:line` or `:a-b` and a leading `./` are dropped — the ledger's own path rule
/// ([`path_ref`]: a slash, no scheme, no leading `/` or `~`, a final segment with an
/// extension), no `.` or `..` step, and ending in one of `suffixes`.
pub fn cited_paths(row: &Value, suffixes: &[String], max: usize) -> Vec<String> {
    let mut texts: Vec<&str> = Vec::new();
    for field in CITE_FIELDS {
        strings_of(&row[field], &mut texts, 0);
    }
    let mut out: Vec<String> = Vec::new();
    for token in texts.iter().flat_map(|t| t.split(|c: char| c.is_whitespace() || "`'\"()[]{}<>,;|*".contains(c))) {
        if out.len() >= max {
            break;
        }
        if let Some(path) = cited_path(token, suffixes).filter(|p| !out.contains(p)) {
            out.push(path);
        }
    }
    out
}

pub fn strings_of<'a>(v: &'a Value, out: &mut Vec<&'a str>, depth: usize) {
    match v {
        Value::String(s) => out.push(s),
        Value::Array(items) if depth < CITE_DEPTH => items.iter().for_each(|x| strings_of(x, out, depth + 1)),
        Value::Object(m) if depth < CITE_DEPTH => m.values().for_each(|x| strings_of(x, out, depth + 1)),
        _ => {}
    }
}

fn cited_path(token: &str, suffixes: &[String]) -> Option<String> {
    let mut t = token.trim_end_matches(['.', ':', '!', '?']);
    if let Some((path, at)) = t.rsplit_once(':') {
        if !at.is_empty() && at.bytes().all(|b| b.is_ascii_digit() || b == b'-' || b == b',') {
            t = path;
        }
    }
    let t = t.strip_prefix("./").unwrap_or(t);
    (path_ref(t)
        && !t.split('/').any(|seg| seg == "." || seg == "..")
        && suffixes.iter().any(|s| !s.is_empty() && t.ends_with(s.as_str())))
        .then(|| t.to_owned())
}

pub(crate) fn root_file_ref(text: &str) -> bool {
    let b = text.as_bytes();
    if b.is_empty() || b[0] == b'/' || b[0] == b'~' || text.contains("://") {
        return false;
    }
    let clean = text
        .split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != ".." && seg.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')));
    // A dotfile at the root (`.gitignore`, `.env`): the whole word is the final segment, so it has no stem.
    if text.starts_with('.') {
        return text.len() > 1 && clean;
    }
    let Some((stem, ext)) = text.rsplit_once('.') else { return false };
    !stem.is_empty() && !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|c| c.is_ascii_alphanumeric()) && clean
}

/// The repo-relative path a row's ref names for the commit door, or None when it names none.
pub(crate) fn named_path(text: &str) -> Option<String> {
    let mut t = text;
    while let Some((path, at)) = t.rsplit_once(':') {
        if at.is_empty() || !at.bytes().all(|b| b.is_ascii_digit() || b == b'-' || b == b',') {
            break;
        }
        t = path;
    }
    if path_ref(t) {
        return Some(t.to_owned());
    }
    root_file_ref(t).then(|| t.to_owned())
}

pub(crate) fn named_paths(row: &Row) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for r in row.get("refs").and_then(Value::as_array).into_iter().flatten() {
        let t = match r {
            Value::String(t) => t.clone(),
            Value::Number(_) => r.to_string(),
            _ => continue,
        };
        if let Some(path) = named_path(&t) {
            let path = path.strip_prefix("testsize/").map(str::to_owned).unwrap_or(path);
            if !out.iter().any(|p| p == &path) {
                out.push(path);
            }
        }
    }
    out
}

/// A directory ref specific enough to scope one crate/subdir (`>= 3` clean non-empty segments, no leading `/` or `~`,
/// no `://`, no `.` or `..`, not a `lane/*`, `stack/*` or `key:val` ref, and not already a file path via [`path_ref`]).
/// Delegates segment checks to [`crate::handoff::names_dir`].
pub(crate) fn dir_ref(text: &str) -> Option<String> {
    let raw = text.trim();
    if raw.is_empty() || raw.starts_with('/') || raw.starts_with('~') || raw.contains("://") || raw.contains(':') {
        return None;
    }
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty()
        || trimmed.starts_with("stack/")
        || (!raw.ends_with('/') && path_ref(trimmed))
        || !crate::handoff::names_dir(trimmed)
    {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Classified `--ref` entry for `fab task update --ref` and `ref_fields`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskRef {
    /// A repo-relative file path (with `:LINE` suffix stripped) or 3+ segment directory prefix read by the commit door.
    Path(String),
    /// A well-formed typed non-path ref (`<scheme>:<value>`, `lane/<name>`, `task/<N>`, `goal/<N>`, `stack/...`).
    Typed(String),
}

/// True when `text` is a well-formed typed `scheme:value` ref:
/// - `scheme` is non-empty, starts with ASCII lowercase `a-z`, all bytes in `a-z`, `0-9`, `-`, `_`, and != `"claimed"`
///   (claim locks are managed exclusively by `fab task claim` / `handoff`);
/// - `value` is non-empty, does not start with `"//"` (rejects URL schemes like `http://`, `https://`, `file://`),
///   and all bytes are `is_ascii_graphic()`.
fn is_typed_scheme_ref(text: &str) -> bool {
    let Some((scheme, val)) = text.split_once(':') else { return false };
    let scheme_ok = scheme.as_bytes().first().is_some_and(|b| b.is_ascii_lowercase())
        && scheme.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        && scheme != "claimed";
    scheme_ok && !val.is_empty() && !val.starts_with("//") && val.bytes().all(|b| b.is_ascii_graphic())
}

/// Classify a single trimmed ref string into a repo path ref or a well-formed typed non-path ref; `None` if bogus.
pub(crate) fn classify_ref(text: &str) -> Option<TaskRef> {
    if text.is_empty() || text.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control()) {
        return None;
    }
    if let Some(name) = bare_lane(text, true) {
        return crate::gitfiles::refname_ok(format!("refs/heads/lane/{name}").as_bytes())
            .then(|| TaskRef::Typed(text.to_owned()));
    }
    if let Some(num) = text.strip_prefix("task/").or_else(|| text.strip_prefix("goal/")) {
        return (!num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()))
            .then(|| TaskRef::Typed(text.to_owned()));
    }
    if let Some(rest) = text.strip_prefix("stack/") {
        return (!rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_graphic())
            && !rest.split('/').any(|seg| matches!(seg, "" | "." | "..")))
            .then(|| TaskRef::Typed(text.to_owned()));
    }
    if is_typed_scheme_ref(text) {
        return Some(TaskRef::Typed(text.to_owned()));
    }
    if let Some(path) = named_path(text) {
        if !path.split('/').any(|part| matches!(part, "." | "..")) {
            return Some(TaskRef::Path(path));
        }
    }
    if let Some(dir) = dir_ref(text) {
        return Some(TaskRef::Path(dir));
    }
    None
}

pub(crate) fn slash_word(text: &str) -> bool {
    text.contains('/')
        && !text.starts_with('/')
        && !text.starts_with('~')
        && !text.contains("://")
        && !text.contains(':')
        && text.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

pub(crate) fn wide_folder_ref(text: &str) -> Option<String> {
    let raw = text.trim().trim_end_matches('/');
    if raw.is_empty() || raw.split('/').count() > 2 {
        return None;
    }
    slash_word(raw)
        .then_some(())
        .filter(|_| dir_ref(raw).is_none() && named_path(raw).is_none())
        .map(|_| raw.to_owned())
}

pub(crate) fn wide_folder_way_on(row: &Row, changed: &[String]) -> Option<String> {
    let rid = row.get("id").and_then(Value::as_str).unwrap_or("task/N");
    let refs = row.get("refs").and_then(Value::as_array)?;
    // The row's path refs that are NOT the too-wide folder: they survive a `--ref` correction and must ride beside it.
    // `ref_word` is the same reading `--ref` takes (a 3+ segment folder is a path ref too, which `named_path` alone
    // would leave out), so a seat that follows the advice does not lose it either.
    let others: Vec<String> = refs
        .iter()
        .filter_map(Value::as_str)
        .filter(|t| matches!(ref_word(t), Some(TaskRef::Path(_))))
        .filter(|t| wide_folder_ref(t).is_none())
        .map(str::to_owned)
        .collect();
    for r in refs {
        let Some(text) = r.as_str() else { continue };
        let Some(folder) = wide_folder_ref(text) else { continue };
        let under = folder.as_str();
        if let Some(file) = changed.iter().find(|f| f.as_str() == under || f.strip_prefix(under).is_some_and(|rest| rest.starts_with('/'))) {
            let mut words = vec![file.as_str()];
            words.extend(others.iter().map(String::as_str));
            let list = words
                .iter()
                .map(|w| format!("--ref {w}"))
                .collect::<Vec<_>>()
                .join(" ");
            return Some(format!(
                "this row's ref {folder} names a folder too wide to prove a commit; name the file: fab task update {rid} {list} --because WHY"
            ));
        }
    }
    None
}

pub(crate) fn ref_word(text: &str) -> Option<TaskRef> {
    if let Some(classified) = classify_ref(text) {
        return Some(classified);
    }
    if slash_word(text) {
        return Some(TaskRef::Path(text.to_owned()));
    }
    None
}

/// Validator for `fab task update --ref`: enforces [`FIELD_MAX`], non-emptiness, and [`classify_ref`],
/// accepting repo-relative paths and well-formed typed refs (`mood:SEAT`, `meld:...`, `waits-on:...`, `lane/NAME`, ...)
/// while refusing bare/untyped non-path strings, URL schemes, absolute/tilde paths, and `claimed:` spoofing.
pub(crate) fn validate_task_ref(raw: &str) -> Result<TaskRef, String> {
    let trimmed = raw.trim();
    if trimmed.chars().count() > FIELD_MAX {
        return Err(format!(
            "--ref carries {} characters, over the {FIELD_MAX}-character bound",
            trimmed.chars().count()
        ));
    }
    let text = crate::text::field(trimmed);
    if text.is_empty() {
        return Err("--ref names a repo-relative path or typed ref (e.g. src/file.rs, mood:SEAT)".into());
    }
    classify_ref(&text).ok_or_else(|| {
        format!(
            "--ref {} names neither a path a commit can touch nor a well-formed typed ref: \
             give a repo-relative path (a slash and a final extension, or a 3+ segment directory, no scheme, no leading `/` or `~`) \
             or a typed ref (`scheme:value` other than `claimed:` and URL schemes, `lane/NAME`, `task/N`, `goal/N`, `stack/...`).",
            crate::text::repr(trimmed)
        )
    })
}

/// The repo-relative directory prefixes a row names in its `refs`, in order, each once.
pub(crate) fn named_dir_prefixes(row: &Row) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for r in row.get("refs").and_then(Value::as_array).into_iter().flatten() {
        let Some(t) = r.as_str() else { continue };
        if let Some(dir) = dir_ref(t) {
            if !out.iter().any(|d| d == &dir) {
                out.push(dir);
            }
        }
    }
    out
}

/// One repository the door asks: its checkout, and, for a declared extra repo, the trunk branch it declares (empty for the
/// project's own registered checkout, whose trunk is the repository's own answer).
struct Where {
    path: PathBuf,
    branch: Option<String>,
}

/// Ordered checkouts `prove` asks for `row`: `--repo` override, caller `cwd` when it belongs to any candidate repo,
/// the task row's own `repo` (or `check.repo`), the repo recorded by `fab work claim` for the task/lane, any repo
/// matched via `tasks.commit_proof.lane_repos`, the project's registered checkout, its declared extra repos, and (with
/// no project) the seat's registered checkouts. An unreadable registry or claims file adds no checkout (fail closed).
#[allow(clippy::too_many_arguments)]
fn project_repos(
    root: &Path,
    fab_home: &Path,
    row: &Row,
    project: Option<&str>,
    cwd: Option<&str>,
    override_repo: Option<&str>,
    claims_file: &str,
    host_lane_repos: &[String],
) -> (Vec<Where>, Option<String>) {
    let (projects, registry_unread) = match read_projects(root) {
        Ok(projects) => (projects, None),
        Err(why) => (serde_json::Map::new(), Some(why)),
    };
    let mut repos: Vec<Where> = Vec::new();
    let mut add = |path: PathBuf, branch: Option<String>| {
        if !repos.iter().any(|r| same_repo(&r.path, &path, &r.branch, &branch)) {
            repos.push(Where { path, branch });
        }
    };
    if let Some(dir) = override_repo.map(str::trim).filter(|d| !d.is_empty()).and_then(|d| normalize_checkout(PathBuf::from(d))) {
        add(dir, None);
    }
    let registered = project.and_then(|p| checkout(&projects, p));
    let extras = project
        .map(|p| {
            let declared = project_override_list(fab_home, root, Some(p), EXTRA_REPOS_KEY);
            extra_repos(root, &projects, p, &declared)
        })
        .unwrap_or_default();
    let primary = registered.as_deref();
    let from_row = row_repos(&projects, row, primary);
    let row_id = row.get("id").and_then(Value::as_str);
    let mut lanes = row_lanes(row);
    let (from_claims, claim_lanes) = claim_repos_and_lanes(root, claims_file, &projects, row_id, &lanes);
    for l in claim_lanes {
        if !lanes.iter().any(|x| x == &l) {
            lanes.push(l);
        }
    }
    let fab_lane_repos = if lanes.is_empty() {
        Vec::new()
    } else {
        project_override_list(fab_home, root, project, LANE_REPOS_KEY)
    };
    let from_lane_cfg = lane_prefix_repos(root, &projects, project, primary, host_lane_repos, &fab_lane_repos, &lanes);
    if let Some(cwd) = cwd.map(str::trim).filter(|c| !c.is_empty()) {
        let cwd = PathBuf::from(cwd);
        let matches_plain = |p: &PathBuf| same_repo(&cwd, p, &None, &None);
        if from_row.iter().any(matches_plain)
            || from_claims.iter().any(matches_plain)
            || registered.as_ref().is_some_and(matches_plain)
        {
            add(cwd, None);
        } else if let Some(branch) = from_lane_cfg.iter().find(|(p, _)| same_repo(&cwd, p, &None, &None)).map(|(_, b)| b.clone()) {
            add(cwd, branch);
        } else if let Some(branch) = extras.iter().find(|(p, _)| same_repo(&cwd, p, &None, &None)).map(|(_, b)| b.clone()) {
            add(cwd, Some(branch));
        } else if project.is_none() || registered.as_ref().is_some_and(|dir| vcs::common_of(dir).is_none() && cwd.starts_with(dir)) {
            // A project registered at a folder that is no repository keeps its checkouts inside it.
            add(cwd, None);
        }
    }
    for path in from_row {
        add(path, None);
    }
    for path in from_claims {
        add(path, None);
    }
    for (path, branch) in from_lane_cfg {
        add(path, branch);
    }
    if let Some(reg) = registered {
        add(reg, None);
    }
    for (path, branch) in extras {
        add(path, Some(branch));
    }
    if project.is_none() {
        for path in registered_checkouts(&projects) {
            add(path, None);
        }
    }
    (repos, registry_unread)
}

/// Normalize a checkout or gitdir path (such as `<repo>/.git` recorded by `fab work claim`) to a readable checkout dir.
fn normalize_checkout(dir: PathBuf) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    if dir.file_name().is_some_and(|n| n == ".git") {
        return dir.parent().filter(|p| p.is_dir()).map(Path::to_path_buf);
    }
    let common = crate::gitread::commondir_of(&dir);
    if common.file_name().is_some_and(|n| n == ".git") {
        if let Some(parent) = common.parent().filter(|p| p.is_dir()) {
            return Some(parent.to_path_buf());
        }
    }
    Some(dir)
}

/// Candidate checkouts named directly on the task row (`repo` or `check.repo`).
fn row_repos(projects: &serde_json::Map<String, Value>, row: &Row, primary: Option<&Path>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |spec: &str| {
        let spec = spec.trim();
        if spec.is_empty() {
            return;
        }
        if let Some(resolved) = resolve_extra_repo(projects, spec, primary) {
            if !out.iter().any(|p| same_repo(p, &resolved, &None, &None)) {
                out.push(resolved);
            }
        }
    };
    if let Some(r) = row.get("repo").and_then(Value::as_str) {
        push(r);
    }
    if let Some(r) = row.get("check").and_then(|c| c.get("repo")).and_then(Value::as_str) {
        push(r);
    }
    out
}

/// Normalize a lane reference (`refs/heads/lane/foo`, `lane/foo`, or `foo`) to its bare lane name (`foo`).
pub fn bare_lane(raw: &str, require_prefix: bool) -> Option<String> {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix("refs/heads/lane/").or_else(|| t.strip_prefix("lane/")) {
        let rest = rest.trim();
        return (!rest.is_empty()).then(|| rest.to_owned());
    }
    (!require_prefix && !t.is_empty()).then(|| t.to_owned())
}

/// Bare lane names declared on the task row (`lane`, `branch`, or `lane/*` entries in `refs`). Public: the front's
/// threads mount reads the lanes the rows record (an unfiled lane a row records is filed).
pub fn row_lanes(row: &Row) -> Vec<String> {
    let mut out = Vec::new();
    let mut add = |name: Option<String>| {
        if let Some(n) = name {
            if !out.iter().any(|x| x == &n) {
                out.push(n);
            }
        }
    };
    if let Some(l) = row.get("lane").and_then(Value::as_str) {
        add(bare_lane(l, false));
    }
    if let Some(b) = row.get("branch").and_then(Value::as_str) {
        add(bare_lane(b, true));
    }
    for r in row.get("refs").and_then(Value::as_array).into_iter().flatten() {
        if let Some(text) = r.as_str() {
            add(bare_lane(text, true));
        }
    }
    out
}

fn bound_lane_names(repos: &[Where], row_id: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Some(row_id) = row_id else { return out };
    for at in repos {
        let Some((_, common)) = vcs::common_of(&at.path) else { continue };
        for (lane, task) in crate::paused::lane_bindings(&common).iter() {
            if task == row_id && !out.iter().any(|x| x == lane) {
                out.push(lane.clone());
            }
        }
    }
    out
}

/// A lane ref with a dotted name is not also a path. Claims and prefix mappings locate repositories; they do not
/// declare the row's scope. Validate the full ref before passing it to Git (no revision expressions).
fn close_scope(row: &Row) -> (Vec<String>, Vec<String>) {
    let mut paths = named_paths(row);
    paths.retain(|p| bare_lane(p, true).is_none() && !p.split('/').any(|part| matches!(part, "." | "..")));
    let mut lanes = row_lanes(row);
    lanes.retain(|lane| crate::gitfiles::refname_ok(format!("refs/heads/lane/{lane}").as_bytes()));
    (paths, lanes)
}

/// Declaration only.
#[allow(clippy::too_many_arguments)]
pub(crate) fn has_close_scope(
    root: &Path,
    st: &crate::settings::Settings,
    row: &Row,
    cwd: Option<&str>,
    override_repo: Option<&str>,
) -> bool {
    let (mut paths, lanes) = close_scope(row);
    let dirs = named_dir_prefixes(row);
    if !paths.is_empty() || !dirs.is_empty() || !lanes.is_empty() {
        return true;
    }
    let project = tagged_project(row);
    let fab_home = fab_home_for(root, &st.union_fab_home);
    let (repos, _) = project_repos(
        root,
        &fab_home,
        row,
        project.as_deref(),
        cwd,
        override_repo,
        &st.claims_file,
        &st.commit_proof_lane_repos,
    );
    let git = Git { timeout: st.git_timeout };
    add_tracked_paths(&mut paths, row, &repos, &git);
    !paths.is_empty()
}

/// The refusal for the first of `words` that the spelling cannot read as a ref and no repository of `row` tracks as a
/// file on its main (`scripts/land-gate` is one, `origin/main` is none).
pub(crate) fn untracked_ref(root: &Path, st: &crate::settings::Settings, row: &Row, words: &[String]) -> Option<String> {
    let unread: Vec<Value> = words.iter().filter(|w| classify_ref(w).is_none()).map(|w| Value::from(w.as_str())).collect();
    if unread.is_empty() {
        return None;
    }
    let fab_home = fab_home_for(root, &st.union_fab_home);
    let (repos, _) = project_repos(
        root, &fab_home, row, tagged_project(row).as_deref(), None, None, &st.claims_file, &st.commit_proof_lane_repos,
    );
    let mut asked = row.clone();
    asked.insert("refs".into(), Value::Array(unread));
    let git = Git { timeout: st.git_timeout };
    let first = add_tracked_paths(&mut Vec::new(), &asked, &repos, &git).into_iter().next()?;
    validate_task_ref(&first).err()
}

fn add_tracked_paths(paths: &mut Vec<String>, row: &Row, repos: &[Where], git: &Git) -> Vec<String> {
    let Some(refs) = row.get("refs").and_then(Value::as_array) else { return Vec::new() };
    let mut untracked: Vec<String> = Vec::new();
    for r in refs {
        let Some(word) = r.as_str().map(str::trim).filter(|w| !w.is_empty()) else { continue };
        if !slash_word(word) {
            continue;
        }
        // The spelling already reads it, or the row already names it: nothing to ask git.
        if paths.iter().any(|p| p == word) || path_ref(word) || crate::handoff::names_dir(word) {
            continue;
        }
        // `cat-file -e` also succeeds for a tree, so require the type: a folder ref (rust/crates) names no file.
        let ask = format!("main:{word}");
        let tracked = repos.iter().any(|at| {
            let ran = git.call(&at.path, &["cat-file", "-t", &ask], How { unset: &SELECTION_ENV, ..How::default() });
            ran.ok() && ran.out.trim() == "blob"
        });
        if tracked {
            if !paths.iter().any(|p| p == word) {
                paths.push(word.to_owned());
            }
        } else if !untracked.iter().any(|w| w == word) {
            untracked.push(word.to_owned());
        }
    }
    untracked
}

/// danger: reached-people — a reader takes a close on the project lead's word for a machine proof of the change.
/// What a close on a row that names no path of its own is proved on, said in the answer and kept on the row: a
/// machine proof of an unpathed row does not exist, so the reader must read no more into it than that the cited
/// commit is on the trunk. One line, and no new refusal.
pub(crate) const ON_YOUR_WORD: &str = "closed on your word: proven is only that the commit is on main";

/// Candidate checkouts and bound lane names recorded by `fab work claim` (in `<root>/<claims_file>` and in git config
/// `branch.lane/<name>.fabTask` bindings across claimed and registered checkouts). Unreadable files add nothing.
fn claim_repos_and_lanes(
    root: &Path,
    claims_file: &str,
    projects: &serde_json::Map<String, Value>,
    row_id: Option<&str>,
    known_lanes: &[String],
) -> (Vec<PathBuf>, Vec<String>) {
    let mut repos: Vec<PathBuf> = Vec::new();
    let mut lanes: Vec<String> = Vec::new();
    let mut push_repo = |dir: PathBuf| {
        if !repos.iter().any(|p| same_repo(p, &dir, &None, &None)) {
            repos.push(dir);
        }
    };
    let mut push_lane = |lane: String| {
        if !lanes.iter().any(|l| l == &lane) {
            lanes.push(lane);
        }
    };
    let mut cfg_lanes_by_common: HashMap<PathBuf, Vec<String>> = HashMap::new();
    let mut lookup_cfg_lanes = |checkout: &Path, id: &str| -> Vec<String> {
        let Some((_, common)) = vcs::common_of(checkout) else {
            return Vec::new();
        };
        cfg_lanes_by_common
            .entry(common.clone())
            .or_insert_with(|| {
                crate::paused::lane_bindings(&common)
                    .iter()
                    .filter(|(_, task)| task == id)
                    .map(|(lane, _)| lane.clone())
                    .collect()
            })
            .clone()
    };
    if let Ok(bytes) = crate::custody::read_no_follow(&root.join(claims_file)) {
        if let Ok(Value::Object(rows)) = fleetd_infra::json::decode::<Value>(&bytes) {
            let mut keys: Vec<&String> = rows.keys().collect();
            keys.sort();
            for resource in keys {
                let Some(grant) = rows.get(resource).and_then(Value::as_object) else { continue };
                let Some(repo_raw) = grant.get("repo").and_then(Value::as_str) else { continue };
                let Some(checkout) = normalize_checkout(PathBuf::from(repo_raw)) else { continue };
                let claim_lane = resource
                    .strip_prefix("worktree:")
                    .and_then(|rest| rest.split_once(':'))
                    .map(|(_, lane)| lane)
                    .filter(|l| !l.is_empty());
                let matched_lane = claim_lane.is_some_and(|l| known_lanes.iter().any(|k| k == l));
                let matched_grant_task = row_id.is_some_and(|id| grant.get("task").and_then(Value::as_str) == Some(id));
                let cfg_lanes = row_id.map(|id| lookup_cfg_lanes(&checkout, id)).unwrap_or_default();
                if matched_lane || matched_grant_task || !cfg_lanes.is_empty() {
                    push_repo(checkout);
                    if let Some(l) = claim_lane.filter(|_| matched_lane || matched_grant_task) {
                        push_lane(l.to_owned());
                    }
                    for l in cfg_lanes {
                        push_lane(l);
                    }
                }
            }
        }
    }
    if let Some(id) = row_id {
        let mut seen_common: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        for checkout in registered_checkouts(projects) {
            let Some((_, common)) = vcs::common_of(&checkout) else { continue };
            if !seen_common.insert(common.clone()) {
                continue;
            }
            let cfg_lanes = cfg_lanes_by_common
                .entry(common.clone())
                .or_insert_with(|| {
                    crate::paused::lane_bindings(&common)
                        .iter()
                        .filter(|(_, task)| task == id)
                        .map(|(lane, _)| lane.clone())
                        .collect()
                })
                .clone();
            if !cfg_lanes.is_empty() {
                push_repo(checkout);
                for l in cfg_lanes {
                    push_lane(l);
                }
            }
        }
    }
    (repos, lanes)
}

/// Candidate checkouts matched from `tasks.commit_proof.lane_repos` (`<prefix>=<repo>[@<branch>]`) against `lanes`.
fn lane_prefix_repos(
    root: &Path,
    projects: &serde_json::Map<String, Value>,
    project: Option<&str>,
    primary: Option<&Path>,
    host_entries: &[String],
    override_entries: &[String],
    lanes: &[String],
) -> Vec<(PathBuf, Option<String>)> {
    if lanes.is_empty() {
        return Vec::new();
    }
    let mut raw: Vec<String> = project.map(|p| project_setting_list(root, p, LANE_REPOS_KEY)).unwrap_or_default();
    for entry in override_entries {
        if !raw.contains(entry) {
            raw.push(entry.clone());
        }
    }
    for entry in host_entries {
        if !raw.contains(entry) {
            raw.push(entry.clone());
        }
    }
    let mut out: Vec<(PathBuf, Option<String>)> = Vec::new();
    for entry in raw {
        let Some((prefix, target)) = entry.trim().split_once('=') else { continue };
        let (prefix, target) = (prefix.trim(), target.trim());
        if prefix.is_empty() || target.is_empty() {
            continue;
        }
        let matches = lanes.iter().any(|bare| {
            let full = format!("lane/{bare}");
            if prefix.starts_with("lane/") {
                full.starts_with(prefix)
            } else {
                bare.starts_with(prefix) || full.starts_with(prefix)
            }
        });
        if !matches {
            continue;
        }
        let (spec, branch) = if Path::new(target).is_dir() {
            (target, None)
        } else if let Some((s, b)) = target.rsplit_once('@').filter(|(s, b)| !s.trim().is_empty() && !b.trim().is_empty()) {
            (s.trim(), Some(b.trim().to_owned()))
        } else {
            (target, None)
        };
        let Some(resolved) = resolve_extra_repo(projects, spec, primary) else { continue };
        if !out.iter().any(|(p, b)| same_repo(p, &resolved, b, &branch)) {
            out.push((resolved, branch));
        }
    }
    out
}

fn checkout(projects: &serde_json::Map<String, Value>, project: &str) -> Option<PathBuf> {
    projects.get(project).and_then(|r| r.get("path")).and_then(Value::as_str).map(PathBuf::from).filter(|p| p.is_dir())
}

/// The one folder `fleet projects list` names for `project` — the registry's own `path` — and no other: an extra repo a project declares is not what the list shows.
pub fn project_folder(root: &Path, project: &str) -> Option<PathBuf> {
    checkout(&read_projects(root).ok()?, project)
}

/// The checkouts a project's commits live in: its registered one and its declared extra ones; none when the registry does
/// not read or names none. `union_fab_home` is the `tasks.fab_home` setting.
pub fn project_checkouts(root: &Path, project: &str, union_fab_home: &str) -> Vec<PathBuf> {
    let Ok(projects) = read_projects(root) else { return Vec::new() };
    let Some(registered) = checkout(&projects, project) else { return Vec::new() };
    let declared = project_override_list(&fab_home_for(root, union_fab_home), root, Some(project), EXTRA_REPOS_KEY);
    let extras = extra_repos(root, &projects, project, &declared);
    std::iter::once(registered).chain(extras.into_iter().map(|(path, _)| path)).collect()
}

/// The declared extra checkouts of `project`, each with the trunk branch its `<repo>@<branch>` spec names, resolved the same way [`project_checkouts`] resolves them.
pub(crate) fn project_extra_repos(root: &Path, project: &str, union_fab_home: &str) -> Vec<(PathBuf, String)> {
    let Ok(projects) = read_projects(root) else { return Vec::new() };
    if checkout(&projects, project).is_none() {
        return Vec::new();
    }
    let declared = project_override_list(&fab_home_for(root, union_fab_home), root, Some(project), EXTRA_REPOS_KEY);
    extra_repos(root, &projects, project, &declared)
}

fn registered_checkouts(projects: &serde_json::Map<String, Value>) -> Vec<PathBuf> {
    let mut keys: Vec<&String> = projects.keys().collect();
    keys.sort();
    keys.into_iter()
        .filter_map(|k| projects.get(k).and_then(|r| r.get("path")).and_then(Value::as_str).map(PathBuf::from))
        .filter(|p| p.is_dir())
        .collect()
}

fn extra_repos(
    root: &Path,
    projects: &serde_json::Map<String, Value>,
    project: &str,
    override_specs: &[String],
) -> Vec<(PathBuf, String)> {
    let mut raw: Vec<String> = project_setting_list(root, project, EXTRA_REPOS_KEY);
    // The project override the settings door writes, so `fab settings set --project P` and this door agree.
    for spec in override_specs {
        if !raw.contains(spec) {
            raw.push(spec.clone());
        }
    }
    if let Some(list) = projects.get(project).and_then(|r| r.get("extra_repos")).and_then(Value::as_array) {
        raw.extend(list.iter().filter_map(Value::as_str).map(str::to_owned));
    }
    let primary = projects.get(project).and_then(|r| r.get("path")).and_then(Value::as_str).map(PathBuf::from);
    let mut out: Vec<(PathBuf, String)> = Vec::new();
    for entry in raw {
        let Some((spec, branch)) = entry.trim().rsplit_once('@') else { continue };
        let (spec, branch) = (spec.trim(), branch.trim());
        if spec.is_empty() || branch.is_empty() {
            continue;
        }
        let Some(resolved) = resolve_extra_repo(projects, spec, primary.as_deref()) else { continue };
        if !out.iter().any(|(p, b)| same_repo(p, &resolved, &Some(b.clone()), &Some(branch.to_owned()))) {
            out.push((resolved, branch.to_owned()));
        }
    }
    out
}

/// Read a string-list setting `key` from `<root>/<project>/settings.json` (a project name with a path separator names
/// no per-project file, so it reads none). An unreadable or badly-shaped file returns empty, never a verified citation.
fn project_setting_list(root: &Path, project: &str, key: &str) -> Vec<String> {
    project_setting_list_under(root, project, key)
}

/// Resolve the fab home for `root`, honoring `tasks.fab_home` (`st.union_fab_home`) when set and otherwise matching
/// `SettingsDuty::new(root)` (`fleetd_infra::fabhome::for_global(root)`), so sandboxed fronts and isolated tests stay
/// inside their own fab home instead of reading process-global `$HOME/.fab`.
pub fn fab_home_for(root: &Path, union_fab_home: &str) -> PathBuf {
    fab_home_for_in(root, union_fab_home, &fleetd_infra::fabhome::process_env)
}

fn fab_home_for_in(root: &Path, union_fab_home: &str, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    if !union_fab_home.is_empty() {
        if union_fab_home.starts_with("~/") {
            let home = env("HOME");
            if let Some(h) = home.as_deref().filter(|h| !h.is_empty()) {
                return fleetd_infra::fabhome::absolute(union_fab_home, Some(h), None);
            }
        } else {
            return PathBuf::from(union_fab_home);
        }
    }
    fleetd_infra::fabhome::for_global_in(root, env)
}

/// Read a string-list setting `key` through fab's settings product (`Product::fab(...).lookup(key, project)`), honoring
/// project-name validation, `--until` expiry, catalog value validation, and host-level `<fab_home>/_global/settings.json`
/// fallback. Matches what `fab settings set/get [--project P]` writes and answers.
fn project_override_list(fab_home: &Path, root: &Path, project: Option<&str>, key: &str) -> Vec<String> {
    use fleetd_store::settings::{catalog::Catalog, products::{self, Product}, val};
    if project.is_some_and(|p| products::check_project_name(p).is_some()) {
        return Vec::new();
    }
    let product = Product::fab(fab_home, Some(root), Catalog::shipped_merged_arcs().1);
    let Some((value, _)) = product.lookup(key, project) else { return Vec::new() };
    val::as_list(&value)
        .map(|items| items.iter().filter_map(val::Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn project_setting_list_under(root: &Path, project: &str, key: &str) -> Vec<String> {
    if project.is_empty()
        || project == "."
        || project == ".."
        || project.contains(['/', '\\', '\0'])
        || project.contains(std::path::MAIN_SEPARATOR)
    {
        return Vec::new();
    }
    let path = root.join(project).join("settings.json");
    let Ok(bytes) = crate::custody::read_no_follow(&path) else { return Vec::new() };
    match fleetd_infra::json::decode::<Value>(&bytes) {
        Ok(Value::Object(doc)) => doc.get(key).and_then(|v| {
            fleetd_infra::settings_keyed::resolve_delta(&[], v).or_else(|| {
                v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            })
        }).unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn resolve_extra_repo(projects: &serde_json::Map<String, Value>, spec: &str, primary: Option<&Path>) -> Option<PathBuf> {
    let expanded = if let Some(rest) = spec.strip_prefix("~/") {
        let rel = Path::new(rest);
        let rel_ok = !rest.is_empty()
            && !rest.contains(['\\', '\0'])
            && rel
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
        if rel_ok {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rel))
        } else {
            None
        }
    } else if spec.starts_with('/') {
        Some(PathBuf::from(spec))
    } else {
        None
    };
    if let Some(dir) = expanded {
        return normalize_checkout(dir);
    }
    for key in [spec.to_owned(), spec.replace('/', "-")] {
        if let Some(path) = projects.get(&key).and_then(|r| r.get("path")).and_then(Value::as_str) {
            let dir = PathBuf::from(path);
            if dir.is_dir() {
                return Some(dir);
            }
        }
    }
    let suffix = format!("/{}", spec.trim_matches('/'));
    let mut keys: Vec<&String> = projects.keys().collect();
    keys.sort();
    for key in keys {
        if let Some(path) = projects.get(key).and_then(|r| r.get("path")).and_then(Value::as_str) {
            if path.trim_end_matches('/').ends_with(&suffix) && Path::new(path).is_dir() {
                return Some(PathBuf::from(path));
            }
        }
    }
    if let Some(primary) = primary {
        let rel = Path::new(spec);
        let rel_ok = !spec.is_empty()
            && !spec.contains(['\\', '\0'])
            && rel
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
        if rel_ok && primary.is_dir() {
            let parent = primary.parent().map(Path::to_path_buf);
            let mut bases: Vec<PathBuf> = parent.into_iter().collect();
            if spec.contains('/') {
                if let Some(up) = bases.first().and_then(|p| p.parent()).map(Path::to_path_buf) {
                    bases.push(up);
                }
            }
            for base in bases {
                let cand = base.join(rel);
                if cand.is_dir() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// The registry's `projects` object (an absent registry has none), through the front's file link when the root is a front's (fleetd_infra::fs::shared_target).
fn read_projects(root: &Path) -> Result<serde_json::Map<String, Value>, String> {
    let named = root.join("registry.json");
    let bytes = match fleetd_infra::fs::shared_target(&named).and_then(|p| crate::custody::read_no_follow(&p)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(serde_json::Map::new()),
        Err(e) => return Err(format!("{}: {}", named.display(), crate::text::strerror(&e))),
    };
    match fleetd_infra::json::decode::<Value>(&bytes) {
        Ok(Value::Object(doc)) => {
            let mut projects = doc.get("projects").and_then(Value::as_object).cloned().unwrap_or_default();
            for (old, now) in crate::custodyserve::led_on(root) {
                if let Some(record) = projects.get(&now).cloned() {
                    projects.entry(old).or_insert(record);
                }
            }
            Ok(projects)
        }
        Ok(_) => Err(format!("{}: not a JSON object", named.display())),
        Err(e) => Err(format!("{}: {e}", named.display())),
    }
}

/// Whether two checkouts are the same repository: the same real path, or the same shared git common dir (a lane worktree and its main share one).
fn same_repo(a: &Path, b: &Path, branch_a: &Option<String>, branch_b: &Option<String>) -> bool {
    if branch_a != branch_b {
        return false;
    }
    if real(a) == real(b) {
        return true;
    }
    match (vcs::common_of(a), vcs::common_of(b)) {
        (Some((_, ca)), Some((_, cb))) => ca == cb,
        _ => false,
    }
}

pub(crate) fn proved(sha: String, shas: Vec<String>, trunk: String, trunk_sha: String, repo: PathBuf, paths: Vec<String>) -> Value {
    serde_json::json!({
        "sha": sha, "shas": shas, "trunk": trunk, "trunk_sha": trunk_sha,
        "repo": repo.display().to_string(), "paths": paths,
    })
}

/// What can substitute for a path hit? A close never gets the observation's message exception.
enum Fit<'a> {
    Observation(Option<&'a str>),
    Close { lanes: Vec<String>, closer: Option<&'a str>, row_id: Option<&'a str>, observed_shas: Vec<String> },
    UnscopedClose { lanes: Vec<String>, row_id: Option<&'a str>, observed_shas: Vec<String> },
    // Only for an unscoped proposal or its matching lead confirmation. Still prove trunk ancestry.
    LeadReview,
}

impl Fit<'_> {
    fn said_by(&self, root: &Path, project: Option<&str>) -> Option<&str> {
        let Fit::Close { closer: Some(closer), .. } = self else { return None };
        let lead = project.and_then(|key| {
            let policy = fleetd_seats::team::home_policy(root).ok()?;
            fleetd_seats::team::team_of(root, key, &policy).ok().flatten()
        })
        .and_then(|team| team.lead());
        lead.is_some_and(|lead| same_seat(&lead, closer, &fleetd_seats::record::current_names(root))).then_some(*closer)
    }
}

#[allow(clippy::too_many_arguments)]
fn prove(root: &Path, project: Option<&str>, tokens: &[String], repos: &[Where], paths: &[String], dirs: &[String], row: &Row, fit: Fit<'_>, git: &Git, file_bytes: usize) -> Result<Option<Value>, String> {
    let accepted = match &fit {
        Fit::Observation(_) => ACCEPTED,
        Fit::LeadReview => "Each cited commit must be on the trunk; a row without scope needs project lead confirmation.",
        Fit::Close { .. } => "Each cited commit must be on the trunk and touch a path named by the row or be authored on its recorded lane.",
        Fit::UnscopedClose { .. } => "Each cited commit must be on the trunk and touch a path named by the row, be authored on a lane the door's sensors bind to this row, or be a land merge whose second parent was authored on such a lane.",
    };
    let mut looked: Vec<String> = Vec::new();
    for at in repos {
        match prove_in(&at.path, root, project, tokens, paths, dirs, row, at.branch.as_deref(), &fit, git, file_bytes) {
            Verdict::Ok(record) => return Ok(Some(record)),
            Verdict::Refused(why) => return Err(format!("commit-citation proof: {why}. {accepted}")),
            // A folder that is no repository holds no commit and is not named.
            Verdict::NoObject(why) if vcs::common_of(&at.path).is_some() => looked.push(format!("{} ({why})", at.path.display())),
            Verdict::NoObject(_) => {}
        }
    }
    let named: Vec<String> = tokens.iter().map(|t| text::repr(t)).collect();
    let where_ = if looked.is_empty() { "no checkout was named".to_owned() } else { looked.join("; ") };
    Err(format!("commit-citation proof: {} {UNHELD} this close could read: {where_}. {accepted}", named.join(", ")))
}

pub(crate) fn chat_row_tokens(chat_dir: &Path, tokens: &[String]) -> Vec<String> {
    use fleetd_chat::locate::locate_rows;
    use fleetd_chat::render::is_row_id;
    use fleetd_chat::store::ChatStore;
    let eligible: Vec<String> = tokens.iter().filter(|t| is_row_id(t)).cloned().collect();
    if eligible.is_empty() {
        return Vec::new();
    }
    let store = ChatStore::new(chat_dir.to_path_buf(), chat_dir.to_path_buf());
    locate_rows(&store, &eligible, "the commit-citation door")
        .into_iter()
        .zip(eligible)
        .filter_map(|(res, tok)| res.ok().map(|_| tok))
        .collect()
}

enum Verdict {
    Ok(Value),
    Refused(String),
    NoObject(String),
}

fn is_ancestor_commit(repo: &Path, sha: &str, tip: &str, git: &Git) -> Result<bool, String> {
    let ask = || {
        let anc = git.call(repo, &["merge-base", "--is-ancestor", sha, tip], How { unset: &SELECTION_ENV, ..How::default() });
        match anc.code {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(said(&anc)),
        }
    };
    if has_git_bin_override() {
        ask()
    } else {
        fleetd_infra::revlist_cache::is_ancestor(repo, sha, tip, ask)
    }
}

fn fetch_trunk_once(repo: &Path, trunk_ref: &str, git: &Git) -> bool {
    let full = vcs::trunk_ref_full(trunk_ref).unwrap_or_else(|| trunk_ref.to_owned());
    let Some(rest) = full.strip_prefix("refs/remotes/") else { return false };
    let Some((remote, branch)) = rest.split_once('/') else { return false };
    if remote.is_empty() || branch.is_empty() || remote.starts_with('-') || branch.starts_with('-') {
        return false;
    }
    let spec = format!("+refs/heads/{branch}:{full}");
    let held = || fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(repo, &full);
    let before = held();
    let fetch = || {
        let ran = git.run_remote(repo, &["fetch", "--quiet", "--no-tags", "--end-of-options", remote, &spec]);
        if ran.ok() { Ok(()) } else { Err(said(&ran)) }
    };
    fleetd_infra::trunk::past_other_fetches(fetch, || held() != before, None).is_ok()
}

#[allow(clippy::too_many_arguments)]
fn prove_in(repo: &Path, root: &Path, project: Option<&str>, tokens: &[String], paths: &[String], dirs: &[String], row: &Row, branch: Option<&str>, fit: &Fit<'_>, git: &Git, file_bytes: usize) -> Verdict {
    let read_trunk = || match branch {
        Some(b) => branch_trunk(repo, b, git),
        None => trunk(repo, git, file_bytes),
    };
    let (mut trunk_ref, mut trunk_sha) = match read_trunk() {
        Ok(v) => v,
        Err(why) => return Verdict::NoObject(why),
    };
    let mut fetched = false;
    let mut shas: Vec<(String, String)> = Vec::new();
    for token in tokens {
        match resolve(repo, token, git) {
            Ok(sha) => shas.push((token.clone(), sha)),
            Err(why) => {
                if !fetched && fetch_trunk_once(repo, &trunk_ref, git) {
                    fetched = true;
                    if let Ok(v) = read_trunk() {
                        trunk_ref = v.0;
                        trunk_sha = v.1;
                    }
                    if let Ok(sha) = resolve(repo, token, git) {
                        shas.push((token.clone(), sha));
                        continue;
                    }
                }
                return Verdict::NoObject(why);
            }
        }
    }
    let mut touched: Vec<String> = Vec::new();
    for (token, sha) in &shas {
        let on_trunk = match is_ancestor_commit(repo, sha, &trunk_sha, git) {
            Ok(true) => Ok(true),
            Ok(false) if !fetched => {
                fetched = true;
                if fetch_trunk_once(repo, &trunk_ref, git) {
                    if let Ok(v) = read_trunk() {
                        trunk_ref = v.0;
                        trunk_sha = v.1;
                    }
                    is_ancestor_commit(repo, sha, &trunk_sha, git)
                } else {
                    Ok(false)
                }
            }
            other => other,
        };
        match on_trunk {
            Ok(true) => {}
            Ok(false) => {
                return Verdict::Refused(format!(
                    "{} is not on the trunk: {} is not an ancestor of {} ({}); land it first (fleet land enter), or, when it went in under another number: fleet land where LANE names that one",
                    text::repr(token),
                    &sha[..sha.len().min(12)],
                    trunk_ref,
                    &trunk_sha[..trunk_sha.len().min(12)]
                ))
            }
            Err(why) => return Verdict::Refused(format!("whether {} is on the trunk does not read: {why}", text::repr(token))),
        }
    }
    let mut lane_hits = None;
    let mut observed_hits: Vec<String> = Vec::new();
    let mut who: Option<String> = None;
    let mut saids: Vec<String> = Vec::new();
    let strict = matches!(fit, Fit::Close { .. });
    let has_path_scope = !paths.is_empty() || !dirs.is_empty();
    let prove_paths = strict || has_path_scope || matches!(fit, Fit::UnscopedClose { .. });
    if prove_paths {
        for (token, sha) in &shas {
            let files = if !has_path_scope {
                Vec::new()
            } else {
                match touched_files(repo, sha, strict, git) {
                    Ok(files) => files,
                    Err(why) => return Verdict::Refused(why),
                }
            };
            let mut hit: Vec<String> = files
                .iter()
                .filter(|f| {
                    paths.iter().any(|p| p == *f)
                        || dirs.iter().any(|d| *f == d.as_str() || f.strip_prefix(d.as_str()).is_some_and(|rest| rest.starts_with('/')))
                })
                .cloned()
                .collect();
            hit.sort();
            hit.dedup();
            if hit.is_empty() {
                if let Some(said) = fit.said_by(root, project) {
                    let cited = message_cites_file_line(repo, sha, git)
                        .filter(|cited| files.iter().any(|f| f == citation_path(cited)));
                    if let Some(cited) = cited {
                        if !saids.contains(&cited) {
                            saids.push(cited);
                        }
                        who = Some(said.to_owned());
                        continue;
                    }
                }
            }
            if hit.is_empty() {
                // A row with no path scope read no diff above; read it for the refusal only.
                let changed_files: Vec<String> = {
                    let mut f = if has_path_scope { files.clone() } else { touched_files(repo, sha, strict, git).unwrap_or_default() };
                    f.sort();
                    f
                };
                let changed = || {
                    if changed_files.is_empty() { "no file".to_owned() } else { changed_files.iter().take(8).cloned().collect::<Vec<_>>().join(", ") }
                };
                let wide_way = || wide_folder_way_on(row, &changed_files).map(|way| format!(" {way}")).unwrap_or_default();
                match fit {
                    Fit::Observation(Some(id)) if message_cites(repo, sha, id, git) => continue,
                    Fit::Close { lanes, row_id, observed_shas, .. } => {
                        if (!lanes.is_empty() || row_id.is_some())
                            && lane_proof(repo, sha, &trunk_sha, lanes, *row_id, &shas, git, &mut lane_hits).is_some()
                        {
                            continue;
                        }
                        if row_id.is_some_and(|id| observed_commit_proof(repo, sha, id, observed_shas, git)) {
                            observed_hits.push(sha.clone());
                            continue;
                        }
                        if !lanes.is_empty() {
                            return Verdict::Refused(format!(
                                "{} has no named path hit, proof of authorship on a lane bound to this row, or proof it is a land merge of such a lane; it changed {}{}",
                                text::repr(token),
                                changed(),
                                wide_way()
                            ));
                        }
                    }
                    Fit::UnscopedClose { lanes, row_id, observed_shas } => {
                        if (!lanes.is_empty() || row_id.is_some())
                            && lane_proof(repo, sha, &trunk_sha, lanes, *row_id, &shas, git, &mut lane_hits).is_some()
                        {
                            continue;
                        }
                        if row_id.is_some_and(|id| observed_commit_proof(repo, sha, id, observed_shas, git)) {
                            observed_hits.push(sha.clone());
                            continue;
                        }
                        if lanes.is_empty() {
                            return Verdict::Refused(format!(
                                "{} cannot prove a close: this row names no usable path or lane; it changed {}{}",
                                text::repr(token),
                                changed(),
                                wide_way()
                            ));
                        }
                        return Verdict::Refused(format!(
                            "{} has no named path hit, proof of authorship on a lane bound to this row, or proof it is a land merge of such a lane; it changed {}{}",
                            text::repr(token),
                            changed(),
                            wide_way()
                        ));
                    }
                    _ => {}
                }
                let scope_names: Vec<&str> = paths.iter().chain(dirs.iter()).map(String::as_str).collect();
                let rid = row.get("id").and_then(Value::as_str).unwrap_or("task/N");
                return Verdict::Refused(format!(
                    "{} touches none of the paths this row names ({}); it changed {}; if the cure rightly stands elsewhere: fab task update {} --ref PATH --because WHY, then close again; else name the commit that did it",
                    text::repr(token),
                    scope_names.join(", "),
                    changed(),
                    rid
                ));
            }
            touched.extend(hit);
        }
    }
    touched.sort();
    touched.dedup();
    let shas_out: Vec<String> = shas.iter().map(|(_, s)| s.clone()).collect();
    let mut record = proved(shas_out[0].clone(), shas_out, trunk_ref, trunk_sha, repo.to_path_buf(), touched);
    if let Some(hits) = lane_hits {
        record["lanes"] = Value::Object(hits);
    }
    if !observed_hits.is_empty() {
        record["observed_shas"] = Value::Array(observed_hits.into_iter().map(Value::from).collect());
    }
    if let Some(who) = who {
        record["said_by"] = Value::from(who);
        saids.sort();
        record["said_on"] = Value::Array(saids.into_iter().map(Value::from).collect());
    }
    Verdict::Ok(record)
}

/// What `commit` merged in: its second parent. Its header ends at the first blank line; the message after it is its
/// author's to write and names no parent. None when it is no merge, or does not read.
fn second_parent(repo: &Path, commit: &str, git: &Git) -> Option<String> {
    let ran = git.call(repo, &["cat-file", "commit", commit], How { unset: &SELECTION_ENV, ..How::default() });
    if !ran.ok() {
        return None;
    }
    ran.out.lines().take_while(|l| !l.is_empty()).filter_map(|l| l.strip_prefix("parent ")).nth(1).map(str::to_owned)
}

fn merge_of_lane(repo: &Path, commit: &str, lanes: &[String], git: &Git) -> Option<Value> {
    let tip = second_parent(repo, commit, git)?;
    lane_authorship(repo, lanes, &[(tip.clone(), tip.clone())], git).remove(&tip)
}

/// Strips `lane/` and an optional re-entry `~<digits>` suffix from a landed lane name.
fn land_lane_base(landed: &str) -> Option<String> {
    let bare = bare_lane(landed, true)?;
    let base = match bare.rsplit_once('~') {
        Some((prefix, digits)) if !prefix.is_empty() && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => prefix,
        Some(_) => return None,
        None => bare.as_str(),
    };
    Some(base.to_owned())
}

/// Returns `Some(base)` when `base` (stripped of `lane/` and optional `~<digits>`) names a helper lane for `row_id`
/// (`helper-<seat>-task-<N>` with exact numeric `<N>`, so `task-991` never matches `task-9910`).
fn helper_lane_for_row(base: &str, row_id: &str) -> Option<String> {
    let row_num = row_id
        .strip_prefix("task/")
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))?;
    let (seat, task_num) = fleetd_infra::taskid::first_try(base).strip_prefix("helper-")?.rsplit_once("-task-")?;
    if seat.is_empty()
        || !seat.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        || task_num != row_num
    {
        return None;
    }
    Some(base.to_owned())
}

fn land_lane_matches_row(landed: &str, lanes: &[String], row_id: Option<&str>) -> Option<String> {
    let base = land_lane_base(landed)?;
    if let Some(matched) = lanes.iter().find(|l| l.as_str() == base) {
        return Some(matched.clone());
    }
    row_id.and_then(|id| helper_lane_for_row(&base, id))
}

/// The bare lane a commit's own message names as its landing (`land lane/<name>` in the subject, or the `Land-Record:` `change` field), stripped of `lane/` and any `~<digits>` re-entry suffix.
pub fn commit_lane(message: &str) -> Option<String> {
    land_merge_lane_from_message(message).and_then(|landed| land_lane_base(&landed))
}

/// Whether `message` is a commit OF the row: it names the row (`message_attributes`), or it lands a lane of that row (one of `lanes`, or a helper lane named for the exact row id).
pub fn commit_of_lane(message: &str, lanes: &[String], row_id: Option<&str>) -> bool {
    land_merge_lane_from_message(message)
        .and_then(|landed| land_lane_matches_row(&landed, lanes, row_id))
        .is_some()
        || row_id.is_some_and(|id| message_attributes(message, id))
}

/// Whether a commit is THIS row's: its own message attributes to the row, it lands a lane of the row (`lanes`, or a helper lane named for the exact row id), or, a land merge, the message of its second parent (the landed lane tip) attributes to it or names its lane.
pub fn commit_is_row(repo: &Path, sha: &str, git: &Git, row_id: &str, lanes: &[String]) -> Option<bool> {
    let message = commit_message(repo, sha, git)?;
    if commit_of_lane(&message, lanes, Some(row_id)) {
        return Some(true);
    }
    // Only a land merge has a second parent worth reading: a plain commit's own message is the whole reading, and
    // `cat-file` on it would spawn git where the estate spawns none.
    commit_lane(&message)?;
    let tip = landed_tip(repo, sha, git)?;
    commit_message(repo, &tip, git).map(|tip_message| commit_of_lane(&tip_message, lanes, Some(row_id)))
}

/// A row scan can ask about one landing many times. Keep only a successful header read beside
/// its message, never the row verdict. Packed objects and possible replacement refs still ask Git.
fn landed_tip(repo: &Path, sha: &str, git: &Git) -> Option<String> {
    use fleetd_infra::revlist_cache::{packed_refs_has_prefix_status, PackedPrefixStatus};
    if has_git_bin_override() || !oid(sha) {
        return second_parent(repo, sha, git);
    }
    let key = (common_cache_key(repo), sha.to_owned());
    let stamp = || {
        let common = &key.0;
        let object = common.join("objects").join(&sha[..2]).join(&sha[2..]);
        let metadata = std::fs::symlink_metadata(object).ok()?;
        if !metadata.is_file()
            || common.join("reftable").try_exists().ok()?
            || common.join("refs/replace").try_exists().ok()?
            || !matches!(packed_refs_has_prefix_status(common, "refs/replace/"), PackedPrefixStatus::Absent | PackedPrefixStatus::Missing)
        {
            return None;
        }
        Some(metadata_stamp(metadata))
    };
    let Some(before) = stamp() else { return second_parent(repo, sha, git) };
    {
        let c = commit_meta_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some((saved, tip)) = c.messages.get(&key).and_then(|(_, _, m)| m.landed_tip.as_ref()) {
            if *saved == before { return Some(tip.clone()); }
        }
    }
    let tip = second_parent(repo, sha, git)?;
    if oid(&tip) && stamp() == Some(before) {
        let mut c = commit_meta_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, _, m)) = c.messages.get_mut(&key) {
            m.landed_tip = Some((before, tip.clone()));
        }
    }
    Some(tip)
}

pub fn subject_names_another_row(repo: &Path, sha: &str, git: &Git, row_id: &str) -> Option<bool> {
    commit_message(repo, sha, git).map(|message| {
        message
            .lines()
            .next()
            .unwrap_or_default()
            .split(|c: char| !(c.is_alphanumeric() || c == '/' || c == '_' || c == '-'))
            .filter(|tok| *tok != row_id)
            .filter(|tok| !tok.is_empty())
            .filter_map(|tok| tok.strip_prefix("task/"))
            .any(|num| !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Extracts the landed lane name (`lane/<name>[~<digits>]`) from a non-revert land merge commit message.
fn land_merge_lane_from_message(body: &str) -> Option<String> {
    if let Some(raw) = body.lines().rev().find_map(|l| l.strip_prefix("Land-Record: ")) {
        if let Ok(Value::Object(rec)) = fleetd_infra::json::decode::<Value>(raw.as_bytes()) {
            if rec.get("undoes").is_some_and(|v| !v.is_null()) {
                return None;
            }
            return rec
                .get("change")
                .and_then(Value::as_str)
                .filter(|c| bare_lane(c, true).is_some())
                .map(str::to_owned);
        }
    }
    if is_revert_message(body) {
        return None;
    }
    let subject = body.lines().next().unwrap_or_default().trim();
    let rest = subject.strip_prefix("land ")?;
    let tok = rest.split_whitespace().next()?.trim_end_matches(':');
    bare_lane(tok, true).map(|_| tok.to_owned())
}

fn land_merge_proof(repo: &Path, sha: &str, trunk_sha: &str, lanes: &[String], row_id: Option<&str>, git: &Git) -> Option<String> {
    land_merge_of(repo, sha, trunk_sha, lanes, row_id, git).map(|(lane, _)| lane)
}

/// [`land_merge_proof`]'s lane, and the message of the land merge that proves it.
fn land_merge_of(repo: &Path, sha: &str, trunk_sha: &str, lanes: &[String], row_id: Option<&str>, git: &Git) -> Option<(String, String)> {
    if second_parent(repo, sha, git).is_some() {
        if let Some(msg) = commit_message(repo, sha, git) {
            if let Some(landed) = land_merge_lane_from_message(&msg) {
                if let Some(matched) = land_lane_matches_row(&landed, lanes, row_id) {
                    if taken_out(repo, sha, trunk_sha) == Some(false) {
                        return Some((format!("lane/{matched}"), msg));
                    }
                }
            }
        }
    }
    if sha == trunk_sha {
        return None;
    }
    let mut greps: Vec<String> = lanes.iter().map(|l| format!("--grep=lane/{l}")).collect();
    if let Some(row_num) = row_id
        .and_then(|id| id.strip_prefix("task/"))
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    {
        greps.push(format!("--grep=-task-{row_num}"));
    }
    if greps.is_empty() {
        return None;
    }
    let range = format!("{sha}..{trunk_sha}");
    let mut args: Vec<&str> = vec!["log", "--first-parent", "--merges", "--ancestry-path", "--fixed-strings"];
    args.extend(greps.iter().map(String::as_str));
    args.extend(["--format=%H%x00%P%x00%B%x1e", &range]);
    let ran = git.call(repo, &args, How { unset: &SELECTION_ENV, raw: true, ..How::default() });
    if !ran.ok() {
        return None;
    }
    for rec in ran.out.split('\x1e') {
        let rec = rec.trim_start_matches('\n');
        if rec.is_empty() {
            continue;
        }
        let mut parts = rec.splitn(3, '\0');
        let (Some(merge_sha), Some(parents), Some(body)) = (parts.next(), parts.next(), parts.next()) else { continue };
        let mut ps = parents.split_whitespace();
        let (Some(p1), Some(p2)) = (ps.next(), ps.next()) else { continue };
        let Some(landed) = land_merge_lane_from_message(body) else { continue };
        let Some(matched) = land_lane_matches_row(&landed, lanes, row_id) else { continue };
        let merged_here = p2 == sha
            || (is_ancestor_commit(repo, sha, p2, git) == Ok(true)
                && is_ancestor_commit(repo, sha, p1, git) == Ok(false));
        if merged_here && taken_out(repo, merge_sha, trunk_sha) == Some(false) && taken_out(repo, sha, trunk_sha) == Some(false) {
            return Some((format!("lane/{matched}"), body.to_owned()));
        }
    }
    None
}

/// Whether `by` asked for the landing that put `sha` on the main of `repo`, and it landed from a lane of row `id`.
pub(crate) fn landed_for_row(repo: &Path, id: &str, sha: &str, by: &str) -> bool {
    let Some(repo) = normalize_checkout(repo.to_path_buf()) else { return false };
    let Some(trunk_sha) = trunk_tip(&repo) else { return false };
    let git = Git { timeout: std::time::Duration::from_secs(30) };
    // A merge's own Land-Record names an author even on a local branch. Only trunk grants that authority.
    if is_ancestor_commit(&repo, sha, &trunk_sha, &git) != Ok(true) {
        return false;
    }
    let lanes = bound_lane_names(&[Where { path: repo.clone(), branch: None }], Some(id));
    let Some((_, message)) = land_merge_of(&repo, sha, &trunk_sha, &lanes, Some(id), &git) else { return false };
    message
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("Land-Record: "))
        .and_then(|raw| fleetd_infra::json::decode::<Value>(raw.as_bytes()).ok())
        .is_some_and(|record| record.get("author").and_then(Value::as_str).is_some_and(|a| a.eq_ignore_ascii_case(by.trim())))
}

/// The tip of the main of `repo`, with no process started where the ref reads from its file.
pub(crate) fn trunk_tip(repo: &Path) -> Option<String> {
    let repo = normalize_checkout(repo.to_path_buf())?;
    trunk(&repo, &Git { timeout: std::time::Duration::from_secs(30) }, 1 << 20).ok().map(|(_, sha)| sha)
}

/// Whether `sha`, or the landing that brought it, was taken out of main at `trunk_sha` and has not come back.
pub(crate) fn taken_out(repo: &Path, sha: &str, trunk_sha: &str) -> Option<bool> {
    let repo = normalize_checkout(repo.to_path_buf()).unwrap_or_else(|| repo.to_path_buf());
    out_set_answer(&repo, sha, trunk_sha)
}

struct OutSet {
    tip: String,
    by: HashMap<String, Vec<String>>,
    main_reverts: HashSet<String>,
    brought_out: HashSet<String>,
}

/// The undo's own recursion over a kept [`OutSet`]'s maps: `t` is out when a revert names it that is not itself out —
/// the revert on the first-parent chain at depth 0, anywhere in the history deeper, depth 8 as today.
fn out_at(by: &HashMap<String, Vec<String>>, main_reverts: &HashSet<String>, tip: &str, t: &str, depth: u32) -> bool {
    if t == tip || depth >= 8 {
        return false;
    }
    let Some(reverts) = by.get(t) else { return false };
    reverts.iter().any(|r| (depth > 0 || main_reverts.contains(r)) && !out_at(by, main_reverts, tip, r, depth + 1))
}

impl OutSet {
    /// What `taken_out` answers for `sha` at this set's tip: out itself, or brought in by a merge that is.
    fn taken_out(&self, sha: &str) -> bool {
        out_at(&self.by, &self.main_reverts, &self.tip, sha, 0) || self.brought_out.contains(sha)
    }
}

/// The kept out-sets, one per `(normalized checkout, tip)`, bounded so a tip that moves (a trunk tip per commit)
/// cannot grow the map without end — a set is a few small maps, never the graph. `building` dedups the one build a
/// key gets; `failed` keeps a build git could not make from being retried on every call for a minute, the
/// repository answering as it does today meanwhile.
#[derive(Default)]
struct OutSets {
    sets: HashMap<(PathBuf, String), OutSet>,
    order: VecDeque<(PathBuf, String)>,
    building: HashSet<(PathBuf, String)>,
    failed: HashMap<(PathBuf, String), std::time::Instant>,
}
const OUT_SETS_KEPT: usize = 64;
const OUT_SET_RETRY: std::time::Duration = std::time::Duration::from_secs(60);
static OUT_SETS: OnceLock<(Mutex<OutSets>, Condvar)> = OnceLock::new();

fn out_sets() -> &'static (Mutex<OutSets>, Condvar) {
    OUT_SETS.get_or_init(|| (Mutex::new(OutSets::default()), Condvar::new()))
}

/// Clears `key` from `building` and wakes the callers waiting on it when the builder's scope ends, panic or not.
struct BuildingGuard<'a> {
    lock: &'a Mutex<OutSets>,
    cvar: &'a Condvar,
    key: (PathBuf, String),
}
impl Drop for BuildingGuard<'_> {
    fn drop(&mut self) {
        let mut sets = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        sets.building.remove(&self.key);
        drop(sets);
        self.cvar.notify_all();
    }
}

/// Keep `built` for `key` (bounded, most-recent first) or remember the failure for [`OUT_SET_RETRY`], then wake
/// the callers waiting on the build.
fn finish_out_set(lock: &Mutex<OutSets>, cvar: &Condvar, key: &(PathBuf, String), built: Option<OutSet>) {
    let mut sets = lock.lock().unwrap_or_else(|p| p.into_inner());
    match built {
        Some(set) => {
            if sets.sets.len() >= OUT_SETS_KEPT {
                if let Some(old) = sets.order.pop_front() {
                    sets.sets.remove(&old);
                }
            }
            sets.order.retain(|k| k != key);
            sets.order.push_back(key.clone());
            sets.sets.insert(key.clone(), set);
            sets.failed.remove(key);
        }
        None => {
            sets.failed.insert(key.clone(), std::time::Instant::now());
        }
    }
    drop(sets);
    cvar.notify_all();
}

/// Build the out-set for `(repo, tip)` from its two walks, side by side. `None` — a repository or tip git cannot
/// read whole — keeps nothing, exactly as a failed `taken_out` walk answers today.
fn build_out_set(repo: &Path, tip: &str) -> Option<OutSet> {
    let git = Git { timeout: std::time::Duration::from_secs(30) };
    let how = How { unset: &SELECTION_ENV, raw: true, ..How::default() };
    // The walks run on threads of their own, and a thread's bound git is its own: the caller's routed git is
    // carried into them, or a build asked under `Settings.git_bin` would read with the ambient git instead.
    let bin = crate::git::git_bin();
    let (reverts, parents) = std::thread::scope(|scope| {
        let failed = || Ran { code: -1, out: String::new(), err: String::new() };
        let log = scope.spawn(|| {
            let bin = bin.clone();
            crate::git::with_bin(bin.as_deref(), || git.call(repo, &["log", "--fixed-strings", "--grep=This reverts commit ", "--format=%H%x00%B%x1e", tip], how))
        });
        let list = scope.spawn(|| {
            let bin = bin.clone();
            crate::git::with_bin(bin.as_deref(), || git.call(repo, &["rev-list", "--parents", tip], how))
        });
        (log.join().unwrap_or_else(|_| failed()), list.join().unwrap_or_else(|_| failed()))
    });
    if !reverts.ok() || !parents.ok() {
        return None;
    }
    // `by`: each commit a revert names -> the commits whose message names it, over the tip's whole history.
    let mut by: HashMap<String, Vec<String>> = HashMap::new();
    for rec in reverts.out.split('\x1e') {
        let rec = rec.trim_start_matches('\n');
        if rec.is_empty() {
            continue;
        }
        let mut parts = rec.splitn(2, '\0');
        let (Some(revert), Some(body)) = (parts.next(), parts.next()) else { continue };
        for line in body.lines() {
            let Some(rest) = line.strip_prefix("This reverts commit ") else { continue };
            let hex = rest.bytes().take_while(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b)).count();
            if hex != 40 && hex != 64 {
                continue;
            }
            if rest[hex..].chars().next().is_some_and(|c| c.is_ascii_hexdigit()) {
                continue;
            }
            by.entry(rest[..hex].to_owned()).or_default().push(revert.to_owned());
        }
    }
    // `parents`: every commit the tip reaches -> its parents.
    let mut parents_of: HashMap<String, Vec<String>> = HashMap::new();
    for line in parents.out.lines() {
        let mut words = line.split_whitespace();
        let Some(commit) = words.next() else { continue };
        parents_of.insert(commit.to_owned(), words.map(str::to_owned).collect());
    }
    // `main`: the tip's first-parent chain, tip first.
    let mut main_chain = Vec::new();
    let mut at = tip.to_owned();
    loop {
        match parents_of.get(&at) {
            Some(ps) if !ps.is_empty() => {
                main_chain.push(at.clone());
                at = ps[0].clone();
            }
            Some(_) => {
                main_chain.push(at);
                break;
            }
            None => return None,
        }
    }
    let main: HashSet<&str> = main_chain.iter().map(String::as_str).collect();
    // `came`: each commit a main merge brought in through a second parent -> the oldest such merge, walked
    // oldest merge first so the first to reach a commit is the one `log --ancestry-path --reverse` named.
    let mut came: HashMap<String, String> = HashMap::new();
    for merge in main_chain.iter().rev() {
        let Some(ps) = parents_of.get(merge) else { continue };
        let mut todo: Vec<&str> = ps.get(1..).unwrap_or(&[]).iter().map(String::as_str).collect();
        while let Some(x) = todo.pop() {
            if main.contains(x) || came.contains_key(x) {
                continue;
            }
            came.insert(x.to_owned(), merge.clone());
            if let Some(xp) = parents_of.get(x) {
                todo.extend(xp.iter().map(String::as_str));
            }
        }
    }
    // The depth-0 rule needs the main chain only for the revert commits themselves: `main_reverts` keeps just those.
    let main_reverts: HashSet<String> = by.values().flatten().filter(|r| main.contains(r.as_str())).cloned().collect();
    // A brought-in commit is out when its oldest bringing merge is out at depth 0 — decided here, once, so the
    // kept set holds only the commits of merges that were taken out, never the whole brought-in graph.
    let out_merges: HashSet<&str> = came
        .values()
        .map(String::as_str)
        .collect::<HashSet<_>>()
        .into_iter()
        .filter(|m| out_at(&by, &main_reverts, tip, m, 0))
        .collect();
    let brought_out: HashSet<String> = came
        .iter()
        .filter(|(_, m)| out_merges.contains(m.as_str()))
        .map(|(x, _)| x.clone())
        .collect();
    Some(OutSet { tip: tip.to_owned(), by, main_reverts, brought_out })
}

/// The commit `sha` names: `sha` itself when it is already a full oid, else the commit git resolves it to —
/// `rev-parse --verify SHA^{commit}`, so a tree, a tag that is not a commit, and a sha that names nothing all read
/// as no commit. The kept set answers by full oid, so a text that cites a twelve-character sha is asked about the
/// commit it names, not about the characters (the case of 1-1: a revert named by a short sha read as still on main).
fn commit_named(repo: &Path, sha: &str, git: &Git) -> Option<String> {
    if oid(sha) {
        return Some(sha.to_owned());
    }
    let spec = format!("{sha}^{{commit}}");
    let ran = git.call(repo, &["rev-parse", "--verify", "-q", &spec], How { unset: &SELECTION_ENV, ..How::default() });
    let named = ran.out.trim();
    (ran.ok() && oid(named)).then(|| named.to_owned())
}

/// The kept out-set's answer for `(repo, sha, tip)`, building it when none is kept and none is being built: the
/// first caller for a key pays the two walks once, every later caller reads the set, and a caller that arrives
/// while another builds waits for that build — bounded by the git calls' own timeouts — rather than waiting on a
/// walk of its own, so the reading is the set's for every caller, warm or not. `None` — a `sha` git names no commit
/// for, a repository it cannot read, or a build that just failed — so a caller with no answer holds, and is never
/// told of a landing that may have been taken out.
fn out_set_answer(repo: &Path, sha: &str, tip: &str) -> Option<bool> {
    let git = Git { timeout: std::time::Duration::from_secs(30) };
    let sha = commit_named(repo, sha, &git)?;
    // A test-routed git answers for a repository it may not be standing in: no set is kept or read across it,
    // exactly as the other keeps here stand down (`landed_tip`, `commit_message`). One is built for this answer
    // alone and dropped when it is given, so the answer under a routed git is the set's and not a walk's.
    if has_git_bin_override() {
        return Some(build_out_set(repo, tip)?.taken_out(&sha));
    }
    let key = (repo.to_path_buf(), tip.to_owned());
    let (lock, cvar) = out_sets();
    let waited_since = std::time::Instant::now();
    let mut sets = lock.lock().unwrap_or_else(|p| p.into_inner());
    loop {
        if let Some(set) = sets.sets.get(&key) {
            let out = set.taken_out(&sha);
            sets.order.retain(|k| k != &key);
            sets.order.push_back(key.clone());
            return Some(out);
        }
        if sets.building.contains(&key) {
            let (guard, _) = cvar.wait_timeout(sets, std::time::Duration::from_secs(90)).unwrap_or_else(|p| p.into_inner());
            sets = guard;
            if waited_since.elapsed() > std::time::Duration::from_secs(120) {
                return None;
            }
            continue;
        }
        if sets.failed.get(&key).is_some_and(|at| at.elapsed() < OUT_SET_RETRY) {
            return None;
        }
        sets.building.insert(key.clone());
        let building = BuildingGuard { lock, cvar, key: key.clone() };
        drop(sets);
        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| build_out_set(repo, tip))).ok().flatten();
        finish_out_set(lock, cvar, &key, built);
        drop(building);
        sets = lock.lock().unwrap_or_else(|p| p.into_inner());
        continue;
    }
}

/// Kick the build of `(repo, tip)`'s out-set on a thread of its own, unless one is kept, building or just failed —
/// the front-start warm ([`warm_out_sets`]) and `landed_marks`'s first ask so that no caller waits on the two
/// walks. `repo` reads as [`normalize_checkout`] reads it; one that does not read kicks nothing.
pub(crate) fn out_set_warm(repo: &Path, tip: &str) {
    if has_git_bin_override() {
        return;
    }
    let Some(repo) = normalize_checkout(repo.to_path_buf()) else { return };
    let key = (repo, tip.to_owned());
    let (lock, cvar) = out_sets();
    let mut sets = lock.lock().unwrap_or_else(|p| p.into_inner());
    if sets.sets.contains_key(&key) {
        sets.order.retain(|k| k != &key);
        sets.order.push_back(key.clone());
        return;
    }
    if sets.building.contains(&key) || sets.failed.get(&key).is_some_and(|at| at.elapsed() < OUT_SET_RETRY) {
        return;
    }
    sets.building.insert(key.clone());
    drop(sets);
    let bin = crate::git::git_bin();
    let _ = std::thread::Builder::new().name("fleetd-tasks-outset".into()).spawn(move || {
        let building = BuildingGuard { lock, cvar, key: key.clone() };
        let (repo, tip) = (key.0.clone(), key.1.clone());
        let built = crate::git::with_bin(bin.as_deref(), || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| build_out_set(&repo, &tip))).ok().flatten()
        });
        finish_out_set(lock, cvar, &key, built);
        drop(building);
    });
}

pub fn warm_out_sets(rows: &crate::union::Rows, root: &Path) {
    let Some(live) = fleetd_seats::duty::live_release_commit(root) else { return };
    let mut repos: Vec<PathBuf> = Vec::new();
    for row in rows.rows.values() {
        let Some((repo, _)) = crate::finished::trunk_commit(row) else { continue };
        let repo = PathBuf::from(repo);
        if !repos.contains(&repo) {
            repos.push(repo);
        }
    }
    for repo in repos {
        out_set_warm(&repo, &live);
    }
}

pub fn taken_out_at(repo: &Path, sha: &str, tip: &str) -> Option<bool> {
    out_set_answer(&normalize_checkout(repo.to_path_buf())?, sha, tip)
}

#[allow(clippy::too_many_arguments)]
fn lane_proof(
    repo: &Path,
    sha: &str,
    trunk_sha: &str,
    lanes: &[String],
    row_id: Option<&str>,
    shas: &[(String, String)],
    git: &Git,
    lane_hits: &mut Option<serde_json::Map<String, Value>>,
) -> Option<String> {
    if !lanes.is_empty() {
        let hits = lane_hits.get_or_insert_with(|| lane_authorship(repo, lanes, shas, git));
        if let Some(lane) = hits.get(sha).and_then(Value::as_str) {
            return Some(lane.to_owned());
        }
        if let Some(lane) = merge_of_lane(repo, sha, lanes, git) {
            let name = lane.as_str().unwrap_or_default().to_owned();
            hits.insert(sha.to_owned(), lane);
            return Some(name);
        }
    }
    let matched = land_merge_proof(repo, sha, trunk_sha, lanes, row_id, git)?;
    lane_hits
        .get_or_insert_with(serde_json::Map::new)
        .insert(sha.to_owned(), Value::from(matched.clone()));
    Some(matched)
}

/// As in Repo::reflog_biography, use the branch's own authorship events, not its ancestry. A branch created at a
/// trunk commit (or fast-forwarded to it) did not author it. A missing/expired reflog contributes no proof. Read
/// each lane at most once, only on a path miss, and record the evidence by full cited SHA.
fn lane_authorship(repo: &Path, lanes: &[String], shas: &[(String, String)], git: &Git) -> serde_json::Map<String, Value> {
    let mut hits = serde_json::Map::new();
    for lane in lanes {
        let reference = format!("refs/heads/lane/{lane}");
        let ran = git.call(repo, &["reflog", "show", "--format=%H %gs", "--end-of-options", &reference, "--"], How { unset: &SELECTION_ENV, ..How::default() });
        if !ran.ok() {
            continue;
        }
        for line in ran.out.lines() {
            let Some((sha, action)) = line.split_once(' ') else { continue };
            // `git merge X` books its own commit as `merge X: Merge made by ...`; its fast-forward writes no commit.
            let merged = action.starts_with("merge ") && action.contains(": Merge made by ");
            if (merged || matches!(action.split(':').next(), Some("commit" | "commit (amend)" | "commit (initial)" | "commit (merge)" | "cherry-pick" | "revert" | "rebase (pick)")))
                && shas.iter().any(|(_, cited)| cited == sha)
            {
                hits.insert(sha.to_owned(), Value::from(format!("lane/{lane}")));
            }
        }
    }
    hits
}

pub(crate) fn resolve(repo: &Path, token: &str, git: &Git) -> Result<String, String> {
    let trimmed = token.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !has_git_bin_override() && oid(&lower) {
        let mut resolved_other: Option<String> = None;
        let mut err: Option<String> = None;
        let ok = fleetd_infra::revlist_cache::commit_exists(repo, &lower, || {
            let spec = format!("{token}^{{commit}}");
            let ran = git.call(repo, &["rev-parse", "--verify", "-q", &spec], How { unset: &SELECTION_ENV, ..How::default() });
            let sha = ran.out.trim();
            if ran.code == 0 && sha == lower {
                true
            } else if ran.code == 0 && oid(sha) {
                resolved_other = Some(sha.to_owned());
                false
            } else {
                err = Some(format!("{} names no commit here: {}", text::repr(token), said(&ran)));
                false
            }
        });
        if ok {
            return Ok(lower);
        }
        if let Some(other) = resolved_other {
            return Ok(other);
        }
        if let Some(e) = err {
            return Err(e);
        }
    }
    let spec = format!("{token}^{{commit}}");
    let ran = git.call(repo, &["rev-parse", "--verify", "-q", &spec], How { unset: &SELECTION_ENV, ..How::default() });
    let sha = ran.out.trim();
    if ran.code == 0 && oid(sha) {
        Ok(sha.to_owned())
    } else {
        Err(format!("{} names no commit here: {}", text::repr(token), said(&ran)))
    }
}

/// The trunk in git's compact spelling. The repository's own files answer all of it (crate::gitfiles, up to `file_bytes` of
/// one, `work.git_file_bytes`); 0 asked git for each part, five programs whenever a ref or the config had moved.
pub(crate) fn trunk_reference(repo: &Path, common: &Path, git: &Git, file_bytes: usize) -> Result<String, String> {
    let mut kept = Kept::direct(if has_git_bin_override() { 0 } else { file_bytes });
    let caps = Caps { sequence: 0, twin_window: 0, cherry: 0 };
    Repo::new(&mut kept, git, git, repo.to_path_buf(), common.to_path_buf(), caps, 0)
        .trunk_ref()
        .map_err(|e| format!("the trunk does not read here: {e}"))
}

fn trunk(repo: &Path, git: &Git, file_bytes: usize) -> Result<(String, String), String> {
    let Some((git_dir, common)) = vcs::common_of(repo) else {
        return Err(format!("{} is no readable checkout", repo.display()));
    };
    let stamp = (!has_git_bin_override()).then(|| trunk_ref_stamp(&git_dir, &common)).flatten();
    let cached_ref = stamp.and_then(|st| {
        let mut c = commit_meta_cache().lock().unwrap_or_else(|p| p.into_inner());
        let hit = c.trunk_refs.get(&common).and_then(|(_, _, s, r)| (*s == st).then(|| r.clone()));
        if hit.is_some() {
            c.seq = c.seq.wrapping_add(1);
            let seq = c.seq;
            if let Some(slot) = c.trunk_refs.get_mut(&common) {
                slot.0 = seq;
            }
        }
        hit
    });
    let reference = match cached_ref {
        Some(r) => r,
        None => {
            let reference = trunk_reference(repo, &common, git, file_bytes)?;
            if let Some(st) = stamp {
                let item_bytes = common.as_os_str().len() + reference.len() + 128;
                let mut c = commit_meta_cache().lock().unwrap_or_else(|p| p.into_inner());
                if let Some((_, old_b, _, _)) = c.trunk_refs.remove(&common) {
                    c.bytes = c.bytes.saturating_sub(old_b);
                }
                c.evict_for(item_bytes);
                c.seq = c.seq.wrapping_add(1);
                let seq = c.seq;
                c.bytes = c.bytes.saturating_add(item_bytes);
                c.trunk_refs.insert(common, (seq, item_bytes, st, reference.clone()));
            }
            reference
        }
    };
    let full_ref = vcs::trunk_ref_full(&reference).unwrap_or_else(|| reference.clone());
    if !has_git_bin_override() {
        if let Some(sha) = fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(repo, &full_ref) {
            if oid(&sha) {
                return Ok((reference, sha));
            }
        }
    }
    let spec = format!("{full_ref}^{{commit}}");
    let ran = git.call(repo, &["rev-parse", "--verify", "-q", &spec], How { unset: &SELECTION_ENV, ..How::default() });
    let sha = ran.out.trim();
    if ran.code == 0 && oid(sha) {
        Ok((reference, sha.to_owned()))
    } else {
        Err(format!("the trunk {reference} does not read here: {}", said(&ran)))
    }
}

fn branch_trunk(repo: &Path, branch: &str, git: &Git) -> Result<(String, String), String> {
    let branch = branch.trim();
    if branch.is_empty() {
        return Err("declared trunk branch is empty".into());
    }
    let candidates: Vec<String> = if branch.starts_with("refs/") {
        vec![branch.to_owned()]
    } else {
        vec![format!("refs/remotes/origin/{branch}"), format!("refs/remotes/{branch}"), format!("refs/heads/{branch}")]
    };
    let mut last = (branch.to_owned(), Ran { code: 1, out: String::new(), err: String::new() });
    for cand in &candidates {
        if !has_git_bin_override() {
            if let Some(sha) = fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(repo, cand) {
                if oid(&sha) {
                    return Ok((cand.clone(), sha));
                }
            }
        }
        let spec = format!("{cand}^{{commit}}");
        let ran = git.call(repo, &["rev-parse", "--verify", "-q", &spec], How { unset: &SELECTION_ENV, ..How::default() });
        let sha = ran.out.trim();
        if ran.code == 0 && oid(sha) {
            return Ok((cand.clone(), sha.to_owned()));
        }
        last = (cand.clone(), ran);
    }
    Err(format!("the declared trunk {branch} does not read here: {}", said(&last.1)))
}

pub(crate) fn touched_files(repo: &Path, sha: &str, strict: bool, git: &Git) -> Result<Vec<String>, String> {
    let cache_key = (!has_git_bin_override() && oid(sha)).then(|| (common_cache_key(repo), sha.to_owned(), strict));
    if let Some(key) = &cache_key {
        let mut c = commit_meta_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(files) = c.touched.get(key).map(|(_, _, f)| f.clone()) {
            c.seq = c.seq.wrapping_add(1);
            let seq = c.seq;
            if let Some(slot) = c.touched.get_mut(key) {
                slot.0 = seq;
            }
            return Ok(files);
        }
    }
    let how = How { unset: &SELECTION_ENV, ..How::default() };
    let ran = if strict {
        // Exact filenames (including whitespace), both sides of a rename. A shallow boundary is not a root
        // commit adding the whole tree: require the real first parent to be readable if one exists.
        git.call(repo, &["log", "-1", "--format=", "--name-only", "--diff-merges=first-parent", "--no-renames", "-z", sha],
            How { raw: true, env: &[("GIT_SHALLOW_FILE", "/dev/null")], ..how })
    } else {
        git.call(repo, &["log", "-1", "--format=", "--name-only", "-m", "--first-parent", sha], how)
    };
    if ran.code != 0 {
        return Err(format!("the files {} changed do not read: {}", &sha[..sha.len().min(12)], said(&ran)));
    }
    let files: Vec<String> = if strict {
        ran.out.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect()
    } else {
        ran.out.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect()
    };
    if let Some(key) = cache_key {
        let entry_bytes: usize = files.iter().map(|p| p.len() + 24).sum::<usize>() + 96;
        if entry_bytes <= COMMIT_META_MAX_BYTES / 4 {
            let mut c = commit_meta_cache().lock().unwrap_or_else(|p| p.into_inner());
            if let Some((_, old_b, _)) = c.touched.remove(&key) {
                c.bytes = c.bytes.saturating_sub(old_b);
            }
            c.evict_for(entry_bytes);
            c.seq = c.seq.wrapping_add(1);
            let seq = c.seq;
            c.bytes = c.bytes.saturating_add(entry_bytes);
            c.touched.insert(key, (seq, entry_bytes, files.clone()));
        }
    }
    Ok(files)
}

/// `sha`'s commit message, read once and cached the way [`commit_message_cites`] reads it.
pub(crate) fn commit_message(repo: &Path, sha: &str, git: &Git) -> Option<String> {
    let cache_key = (!has_git_bin_override() && oid(sha)).then(|| (common_cache_key(repo), sha.to_owned()));
    let body = if let Some(key) = &cache_key {
        let mut c = commit_meta_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(msg) = c.messages.get(key).map(|(_, _, m)| m.body.clone()) {
            c.seq = c.seq.wrapping_add(1);
            let seq = c.seq;
            if let Some(slot) = c.messages.get_mut(key) {
                slot.0 = seq;
            }
            Some(msg)
        } else {
            None
        }
    } else {
        None
    };
    let text = match body {
        Some(msg) => msg,
        None => {
            let ran = git.call(repo, &["log", "-1", "--format=%B", sha], How { unset: &SELECTION_ENV, ..How::default() });
            if ran.code != 0 {
                return None;
            }
            if let Some(key) = cache_key {
                if ran.out.len() <= COMMIT_MSG_ITEM_MAX {
                    // Reserve the optional parent slot and at most one full SHA-256 hex id up front.
                    let entry_bytes = ran.out.len() + 96 + std::mem::size_of::<Option<(Stamp, String)>>() + 64;
                    let mut c = commit_meta_cache().lock().unwrap_or_else(|p| p.into_inner());
                    if let Some((_, old_b, _)) = c.messages.remove(&key) {
                        c.bytes = c.bytes.saturating_sub(old_b);
                    }
                    c.evict_for(entry_bytes);
                    c.seq = c.seq.wrapping_add(1);
                    let seq = c.seq;
                    c.bytes = c.bytes.saturating_add(entry_bytes);
                    c.messages.insert(key, (seq, entry_bytes, CachedMessage { body: ran.out.clone(), landed_tip: None }));
                }
            }
            ran.out
        }
    };
    Some(text)
}

fn message_cites(repo: &Path, sha: &str, row_id: &str, git: &Git) -> bool {
    commit_message(repo, sha, git).is_some_and(|text| {
        text.split(|c: char| !(c.is_alphanumeric() || c == '/' || c == '_' || c == '-'))
            .any(|tok| tok == row_id)
    })
}

fn is_tok_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '/' | '_' | '-')
}

fn is_task_token(tok: &str) -> bool {
    tok.strip_prefix("task/").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn after_last(s: &str, pred: impl Fn(char) -> bool) -> usize {
    s.rfind(pred).map_or(0, |i| i + s[i..].chars().next().map_or(0, char::len_utf8))
}

fn is_revert_message(message: &str) -> bool {
    let subject = message.lines().next().unwrap_or_default().trim();
    if subject.starts_with("Reapply ") || subject.starts_with("Revert \"Revert ") {
        return false;
    }
    if let Some(raw) = message.lines().rev().find_map(|l| l.strip_prefix("Land-Record: ")) {
        if let Ok(Value::Object(rec)) = fleetd_infra::json::decode::<Value>(raw.as_bytes()) {
            return rec.get("undoes").is_some_and(|v| !v.is_null());
        }
    }
    let revert_subject = subject.starts_with("Revert ") || subject.starts_with("take out ") || subject.starts_with("take out:");
    revert_subject && message.lines().any(|l| l.starts_with("This reverts commit "))
}

fn paren_attributes_row(inner: &str, row_id: &str) -> bool {
    if inner.strip_prefix(row_id).is_some_and(|rest| rest.chars().next().is_none_or(|c| !is_tok_char(c))) {
        return true;
    }
    for tok in inner.split(|c: char| matches!(c, ',' | '+' | '&') || c.is_whitespace()).filter(|t| !t.is_empty()) {
        if tok == row_id {
            return true;
        }
        if !is_task_token(tok) && !tok.eq_ignore_ascii_case("and") {
            return false;
        }
    }
    false
}

fn line_keyword_attributes(before: &str) -> bool {
    let mut s = before.trim_end();
    loop {
        let trimmed_sep = s.trim_end_matches(|c: char| matches!(c, ',' | '+' | '&') || c.is_whitespace());
        let cand = trimmed_sep
            .strip_suffix("and")
            .filter(|r| r.chars().next_back().is_none_or(|c| !c.is_alphanumeric()))
            .unwrap_or(trimmed_sep)
            .trim_end();
        let word_start = after_last(cand, |c| !is_tok_char(c));
        let last = &cand[word_start..];
        if cand != s && is_task_token(last) {
            s = cand[..word_start].trim_end();
            continue;
        }
        break;
    }
    let had_colon = s.ends_with(':');
    let kw_end = s.trim_end_matches(':').trim_end();
    let kw_start = after_last(kw_end, |c| !c.is_ascii_alphabetic());
    let kw = kw_end[kw_start..].to_ascii_lowercase();
    let pre_kw = kw_end[..kw_start].trim_end();
    let boundary = pre_kw.is_empty() || pre_kw.ends_with([':', ';', ',', '.', '(', '[', '-', '—', '/']);
    if !boundary {
        return false;
    }
    match kw.as_str() {
        "fix" | "fixes" | "fixed" | "close" | "closes" | "closed" | "resolve" | "resolves" | "resolved"
        | "cure" | "cures" | "cured" | "complete" | "completes" | "completed" | "address" | "addresses"
        | "addressed" | "implement" | "implements" | "implemented" | "finish" | "finishes" | "finished" => true,
        "task" | "tasks" => had_colon,
        _ => false,
    }
}

/// Whether `text` genuinely attributes the commit to `row_id` (`(task/N)`, `task/N:`, `Fixes/Closes task/N`, etc.)
/// rather than mentioning `row_id` only in passing (`see task/N`, `cf. task/N`, `per task/N`, `like task/N`, `after task/N`).
pub(crate) fn message_attributes(text: &str, row_id: &str) -> bool {
    if row_id.is_empty() || is_revert_message(text) {
        return false;
    }
    let mut first_nonempty = true;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let is_subject = first_nonempty;
        first_nonempty = false;
        if is_subject {
            if trimmed
                .strip_prefix(row_id)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(':') || rest.starts_with(" -") || rest.starts_with(" —"))
            {
                return true;
            }
            if trimmed
                .strip_prefix('[')
                .and_then(|r| r.strip_prefix(row_id))
                .is_some_and(|r| r.starts_with(']'))
            {
                return true;
            }
            let mut rest = trimmed;
            while let Some(open) = rest.find('(') {
                let after = &rest[open + 1..];
                let Some(close) = after.find(')') else { break };
                if paren_attributes_row(after[..close].trim(), row_id) {
                    return true;
                }
                rest = &after[close + 1..];
            }
        }
        for (start, _) in line.match_indices(row_id) {
            let end = start + row_id.len();
            let left_ok = line[..start].chars().next_back().is_none_or(|c| !is_tok_char(c));
            let right_ok = line[end..].chars().next().is_none_or(|c| !is_tok_char(c));
            if left_ok && right_ok && line_keyword_attributes(&line[..start]) {
                return true;
            }
        }
    }
    false
}

/// Recorded commit SHAs from `row.observed` when `rank == "measured"` and not a revert observation.
fn observed_measured_shas(row: &Row) -> Vec<String> {
    let Some(obs) = row.get("observed").and_then(Value::as_object) else { return Vec::new() };
    if obs.get("rank").and_then(Value::as_str) != Some("measured") {
        return Vec::new();
    }
    let evidence = obs.get("evidence").and_then(Value::as_str).unwrap_or("");
    if crate::verbs::close::reverted("measured", evidence) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut push = |raw: &str| {
        let t = raw.trim();
        if oid(t) && !out.iter().any(|s: &String| s == t) {
            out.push(t.to_owned());
        }
    };
    match obs.get("commit") {
        Some(Value::String(s)) => push(s),
        Some(Value::Object(commit)) => {
            if let Some(s) = commit.get("sha").and_then(Value::as_str) {
                push(s);
            }
            if let Some(s) = commit.get("trunk_sha").and_then(Value::as_str) {
                push(s);
            }
            if let Some(arr) = commit.get("shas").and_then(Value::as_array) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        push(s);
                    }
                }
            }
        }
        _ => {}
    }
    out
}

/// Accepts `sha` (already verified on trunk) when `observed_shas` recorded `sha` (or its merged tip) AND `sha`
/// (or the tip commit it merged) genuinely attributes to `row_id`.
fn observed_commit_proof(repo: &Path, sha: &str, row_id: &str, observed_shas: &[String], git: &Git) -> bool {
    if observed_shas.is_empty() {
        return false;
    }
    let tip = second_parent(repo, sha, git);
    let recorded = observed_shas.iter().any(|s| s == sha)
        || tip.as_deref().is_some_and(|p2| observed_shas.iter().any(|s| s == p2));
    if !recorded {
        return false;
    }
    let Some(msg) = commit_message(repo, sha, git) else { return false };
    if is_revert_message(&msg) {
        return false;
    }
    if message_attributes(&msg, row_id) {
        return true;
    }
    tip.and_then(|p2| commit_message(repo, &p2, git))
        .is_some_and(|tip_msg| message_attributes(&tip_msg, row_id))
}

fn message_cites_file_line(repo: &Path, sha: &str, git: &Git) -> Option<String> {
    let text = commit_message(repo, sha, git)?;
    text.split(|c: char| !(c.is_alphanumeric() || c == '/' || c == '_' || c == '-' || c == '.' || c == ':'))
        .find(|tok| tok.contains(':') && path_ref(citation_path(tok)))
        .map(str::to_owned)
}

fn citation_path(citation: &str) -> &str {
    citation.split(':').next().unwrap_or(citation)
}

fn said(ran: &Ran) -> String {
    let first = ran.err.lines().map(str::trim).find(|l| !l.is_empty()).or_else(|| {
        let o = ran.out.trim();
        (!o.is_empty()).then_some(o)
    });
    match first {
        Some(line) => line.to_owned(),
        None => format!("git exited {}", ran.code),
    }
}

pub fn tagged_project(row: &Row) -> Option<String> {
    crate::verbs::tagged_project(row).map(str::to_owned)
}

pub(crate) enum Purpose {
    Observation,
    Close,
    LeadReview,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_proof(
    t: &crate::Tasks,
    row: &Row,
    note: &str,
    cwd: Option<&str>,
    override_repo: Option<&str>,
    st: &crate::settings::Settings,
    git: &Git,
    purpose: Purpose,
    by: Option<&str>,
) -> Result<Option<Value>, String> {
    let tokens = text::cited(note);
    if tokens.is_empty() {
        return Ok(None);
    }
    let chat_dir = t.chat_dir();
    let chat_tokens = chat_row_tokens(&chat_dir, &tokens);
    let tokens: Vec<String> = tokens.into_iter().filter(|tok| !chat_tokens.contains(tok)).collect();
    if tokens.is_empty() {
        return Ok(None);
    }
    let root = t.root();
    let project = tagged_project(row);
    let fab_home = fab_home_for(root, &st.union_fab_home);
    let (mut row_paths, row_lanes) = close_scope(row);
    let row_dirs = named_dir_prefixes(row);
    let row_id = row.get("id").and_then(Value::as_str);
    let (repos, registry_unread) = project_repos(
        root,
        &fab_home,
        row,
        project.as_deref(),
        cwd,
        override_repo,
        &st.claims_file,
        &st.commit_proof_lane_repos,
    );
    let untracked = add_tracked_paths(&mut row_paths, row, &repos, git);
    let (paths, dirs, fit) = match purpose {
        Purpose::Observation => (row_paths, row_dirs, Fit::Observation(row_id)),
        Purpose::Close | Purpose::LeadReview => {
            let mut lanes = row_lanes;
            for name in bound_lane_names(&repos, row_id) {
                if !lanes.iter().any(|x| x == &name) {
                    lanes.push(name);
                }
            }
            lanes.retain(|l| crate::gitfiles::refname_ok(format!("refs/heads/lane/{l}").as_bytes()));
            let observed_shas = observed_measured_shas(row);
            let no_path_scope = row_paths.is_empty() && row_dirs.is_empty();
            let fit = match purpose {
                Purpose::LeadReview if no_path_scope && lanes.is_empty() => Fit::LeadReview,
                // A close on a row that names no path of its own: the bound lanes (or trusted observed.commit) carry the proof.
                Purpose::Close if no_path_scope => Fit::UnscopedClose { lanes, row_id, observed_shas },
                _ => Fit::Close { lanes, closer: by, row_id, observed_shas },
            };
            (row_paths, row_dirs, fit)
        }
    };
    if let Some(dir) = override_repo
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .and_then(|d| normalize_checkout(PathBuf::from(d)))
    {
        if let Verdict::Ok(record) = prove_in(&dir, root, project.as_deref(), &tokens, &paths, &dirs, row, None, &fit, git, st.board.git_file_bytes) {
            return Ok(Some(record));
        }
    }
    match prove(root, project.as_deref(), &tokens, &repos, &paths, &dirs, row, fit, git, st.board.git_file_bytes) {
        Ok(proof) => Ok(proof),
        Err(why) => {
            let mut why = why;
            if let Some(unread) = registry_unread {
                why.push_str(&format!(" The project registry did not read ({unread}), so no registered checkout was asked."));
            }
            if let Some(project) = project.filter(|_| why.contains(UNHELD)) {
                let rid = row.get("id").and_then(Value::as_str).unwrap_or("ID");
                why.push_str(&format!(
                    " {rid} is tagged {project}, and a commit only another project's repository holds proves that project's row, not this one: retag it with `fab task update {rid} --project NAME --because TEXT`, declare the repository in {EXTRA_REPOS_KEY} for {project}, or pass --repo DIR naming the checkout the commit lives in."
                ));
            }
            if !untracked.is_empty() {
                why.push_str(&format!(
                    " The ref {} is not tracked on main of any repository this close asked, so it names no path.",
                    untracked.iter().map(|w| format!("'{}'", crate::text::repr(w))).collect::<Vec<_>>().join(", ")
                ));
            }
            if text::cites_bare_sha(note) {
                why.push_str(
                    " If a hex here is a chat message id rather than a commit, cite it typed as `chat:ID` (e.g. `chat:9544ecae7b5f`), which the door does not read as a commit.",
                );
            }
            Err(why)
        }
    }
}

/// A spec declared through the fab settings door (`fab settings set tasks.commit_proof.extra_repos --project P`, or
/// host-level) must resolve through `project_repos` via `Product::lookup`: honoring active overrides, expiring lapsed
/// `--until` overrides, reading `<fab_home>/_global/settings.json` fallback, honoring `tasks.commit_proof.lane_repos`,
/// and never leaking process host `$HOME/.fab` into sandboxed/temp roots.
#[cfg(test)]
#[test]
fn override_declared_extra_repo_resolves_like_a_root_declared_one() {
    use fleetd_store::settings::{
        catalog::Catalog,
        products::Product,
        products_write::{SetOpts, WriteResult},
        timed, val,
    };

    let outer = std::env::temp_dir().join(format!("fleetd-commitproof-ovr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&outer);
    let sandbox = outer.join("sandbox");
    let root = sandbox.join(".fleet").join("_global");
    let fab_home = sandbox.join(".fab");
    let fake_home = outer.join("host-home");
    let host_fab = fake_home.join(".fab");
    let primary = outer.join("alpha-repo");
    let extra = outer.join("beta-repo");
    let poison = outer.join("host-poison");
    for d in [&root, &fab_home, &host_fab, &primary, &extra, &poison] {
        std::fs::create_dir_all(d).unwrap();
    }
    let reg = serde_json::json!({
        "version": 1,
        "projects": {
            "alpha-repo": {"name": "alpha-repo", "path": primary.display().to_string()},
            "beta-repo": {"name": "beta-repo", "path": extra.display().to_string()},
            "host-poison": {"name": "host-poison", "path": poison.display().to_string()}
        }
    });
    std::fs::write(root.join("registry.json"), serde_json::to_vec(&reg).unwrap()).unwrap();
    let row: Row = serde_json::json!({"id": "task/23821", "about": "alpha-repo"})
        .as_object()
        .unwrap()
        .clone();

    // (c) Isolation: a poison override in process host `$HOME/.fab` must NEVER leak into a sandboxed or opaque root.
    let host_product = Product::fab(&host_fab, None, Catalog::shipped_fab());
    let poison_write = host_product.set_key(
        EXTRA_REPOS_KEY,
        val::Value::Array(vec![val::Value::Str("host-poison@main".to_owned())]),
        "seat-a",
        &SetOpts { project: Some("alpha-repo"), because: "host poison fixture", ..Default::default() },
        &|_| Ok(()),
    );
    assert!(matches!(poison_write, WriteResult::Wrote { .. }), "{poison_write:?}");

    let home_only_env = |k: &str| (k == "HOME").then(|| fake_home.display().to_string());
    let resolved_fab = fab_home_for_in(&root, "", &home_only_env);
    assert_eq!(resolved_fab, fab_home, "sandbox <home>/_global must resolve sibling <home>/.fab, not $HOME/.fab");
    let opaque_root = outer.join("opaque-root");
    assert_eq!(
        fab_home_for_in(&opaque_root, "", &home_only_env),
        opaque_root.join(".fab"),
        "opaque temp root must resolve <root>/.fab, not $HOME/.fab"
    );
    let custom_fab = outer.join("custom-fab");
    assert_eq!(
        fab_home_for_in(&root, custom_fab.to_str().unwrap(), &|k| {
            (k == "FAB_HOME").then(|| host_fab.display().to_string())
        }),
        custom_fab,
        "explicit tasks.fab_home (union_fab_home) must take precedence over env FAB_HOME"
    );
    let (clean_repos, unread) =
        project_repos(&root, &resolved_fab, &row, Some("alpha-repo"), None, None, "chat/.claims.json", &[]);
    assert!(unread.is_none(), "{unread:?}");
    let clean_paths: Vec<&Path> = clean_repos.iter().map(|w| w.path.as_path()).collect();
    assert_eq!(clean_paths, vec![primary.as_path()], "host $HOME/.fab override must not leak: {clean_paths:?}");

    // (a) Active project override written through the real settings door resolves through `project_repos`.
    let fab = Product::fab(&resolved_fab, Some(&root), Catalog::shipped_fab());
    let wrote = fab.set_key(
        EXTRA_REPOS_KEY,
        val::Value::Array(vec![
            val::Value::Str("beta-repo@main".to_owned()),
            val::Value::Str("nosuchrepo@main".to_owned()),
        ]),
        "seat-a",
        &SetOpts { project: Some("alpha-repo"), because: "declare extra checkout", ..Default::default() },
        &|_| Ok(()),
    );
    assert!(matches!(wrote, WriteResult::Wrote { .. }), "{wrote:?}");
    let (active_repos, _) =
        project_repos(&root, &resolved_fab, &row, Some("alpha-repo"), None, None, "chat/.claims.json", &[]);
    let active_pairs: Vec<(&Path, Option<&str>)> =
        active_repos.iter().map(|w| (w.path.as_path(), w.branch.as_deref())).collect();
    assert_eq!(
        active_pairs,
        vec![(primary.as_path(), None), (extra.as_path(), Some("main"))],
        "active project override must resolve beta-repo@main and ignore unresolvable specs: {active_pairs:?}"
    );

    // (b) Expired `--until` project override MUST NOT resolve (fails if raw-reading doc.get instead of Product::lookup).
    let timed_fab = outer.join("timed-fab");
    std::fs::create_dir_all(&timed_fab).unwrap();
    let timed_product = Product::fab(&timed_fab, Some(&root), Catalog::shipped_fab());
    let timed_write = timed_product.set_key(
        EXTRA_REPOS_KEY,
        val::Value::Array(vec![val::Value::Str("beta-repo@main".to_owned())]),
        "seat-a",
        &SetOpts {
            project: Some("alpha-repo"),
            because: "temporary extra repo",
            until: Some("1h"),
            ..Default::default()
        },
        &|_| Ok(()),
    );
    assert!(matches!(timed_write, WriteResult::Wrote { .. }), "{timed_write:?}");
    let (live_timed, _) =
        project_repos(&root, &timed_fab, &row, Some("alpha-repo"), None, None, "chat/.claims.json", &[]);
    assert!(
        live_timed.iter().any(|w| w.path == extra && w.branch.as_deref() == Some("main")),
        "unexpired --until override must resolve"
    );
    let ovr_path = timed_product.project_override_path("alpha-repo").unwrap();
    let mut ovr_doc: Value = serde_json::from_slice(&std::fs::read(&ovr_path).unwrap()).unwrap();
    ovr_doc[timed::RECORDS][EXTRA_REPOS_KEY]["until"] = serde_json::json!(1_577_836_800.0);
    std::fs::write(&ovr_path, serde_json::to_vec(&ovr_doc).unwrap()).unwrap();
    let (expired_repos, _) =
        project_repos(&root, &timed_fab, &row, Some("alpha-repo"), None, None, "chat/.claims.json", &[]);
    assert!(
        !expired_repos.iter().any(|w| w.path == extra),
        "expired --until override must NOT resolve beta-repo: {:?}",
        expired_repos.iter().map(|w| &w.path).collect::<Vec<_>>()
    );

    // Host-level fab override (`<fab_home>/_global/settings.json`) fallback + `lane_repos` project override.
    let host_fallback_fab = outer.join("host-fallback-fab");
    std::fs::create_dir_all(&host_fallback_fab).unwrap();
    let fallback_product = Product::fab(&host_fallback_fab, Some(&root), Catalog::shipped_fab());
    let host_wrote = fallback_product.set_key(
        EXTRA_REPOS_KEY,
        val::Value::Array(vec![val::Value::Str("beta-repo@main".to_owned())]),
        "seat-a",
        &SetOpts { project: None, because: "host-level extra repo fallback", ..Default::default() },
        &|_| Ok(()),
    );
    assert!(matches!(host_wrote, WriteResult::Wrote { .. }), "{host_wrote:?}");
    let (fallback_repos, _) =
        project_repos(&root, &host_fallback_fab, &row, Some("alpha-repo"), None, None, "chat/.claims.json", &[]);
    assert!(
        fallback_repos.iter().any(|w| w.path == extra && w.branch.as_deref() == Some("main")),
        "host-level fab override must resolve when no project override is set"
    );
    let lane_wrote = fallback_product.set_key(
        LANE_REPOS_KEY,
        val::Value::Array(vec![val::Value::Str("lane/beta-=beta-repo".to_owned())]),
        "seat-a",
        &SetOpts { project: Some("alpha-repo"), because: "project-scoped lane_repos override", ..Default::default() },
        &|_| Ok(()),
    );
    assert!(matches!(lane_wrote, WriteResult::Wrote { .. }), "{lane_wrote:?}");
    let lane_row: Row = serde_json::json!({"id": "task/23822", "about": "alpha-repo", "lane": "beta-cure"})
        .as_object()
        .unwrap()
        .clone();
    let (lane_repos, _) =
        project_repos(&root, &host_fallback_fab, &lane_row, Some("alpha-repo"), None, None, "chat/.claims.json", &[]);
    assert!(
        lane_repos.iter().any(|w| w.path == extra && w.branch.is_none()),
        "project-scoped lane_repos fab override must resolve beta-repo for matching lane"
    );

    // Dedup when both `<root>/<project>/settings.json` and fab override declare the same spec, plus traversal fail-closed.
    std::fs::create_dir_all(root.join("alpha-repo")).unwrap();
    std::fs::write(
        root.join("alpha-repo").join("settings.json"),
        r#"{"tasks.commit_proof.extra_repos":["beta-repo@main"]}"#,
    )
    .unwrap();
    let (dedup_repos, _) =
        project_repos(&root, &resolved_fab, &row, Some("alpha-repo"), None, None, "chat/.claims.json", &[]);
    assert_eq!(
        dedup_repos.iter().filter(|w| w.path == extra).count(),
        1,
        "a spec declared in both root and fab override must not duplicate"
    );
    assert!(
        project_override_list(&resolved_fab, &root, Some(".."), EXTRA_REPOS_KEY).is_empty(),
        "project_override_list must fail closed on traversal project names"
    );

    let _ = std::fs::remove_dir_all(&outer);
}

#[cfg(test)]
mod close_tests {
    use super::*;
    use crate::settings::Settings;
    use serde_json::json;
    use std::fs;

    #[test]
    fn the_closers_checkout_inside_a_project_folder_with_no_repository_is_asked_first() {
        let home = std::env::temp_dir().join(format!("g5-close-folder-{}", std::process::id()));
        let (folder, elsewhere) = (home.join("project"), home.join("elsewhere"));
        for dir in [folder.join("seat"), elsewhere.clone()] {
            fs::create_dir_all(&dir).unwrap();
            let made = std::process::Command::new("git").args(["init", "-q"]).current_dir(&dir).status().unwrap();
            assert!(made.success());
        }
        fs::write(home.join("registry.json"), serde_json::to_vec(&json!({"projects": {"project-1": {"path": folder}}})).unwrap()).unwrap();
        let asked = |cwd: &Path| {
            let (repos, _) = project_repos(&home, &home, &Row::new(), Some("project-1"), cwd.to_str(), None, "claims.json", &[]);
            repos.into_iter().map(|w| w.path).collect::<Vec<_>>()
        };
        assert_eq!(asked(&folder.join("seat")).first(), Some(&folder.join("seat")));
        assert!(!asked(&elsewhere).contains(&elsewhere), "a checkout outside the project folder is not the project's");
        let _ = fs::remove_dir_all(&home);
    }

    struct Checkout(PathBuf);

    impl Drop for Checkout {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    impl Checkout {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("g5-close-{name}-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            let repo = Self(dir);
            repo.git(&["init", "-q", "-b", "main"]);
            fs::create_dir(repo.0.join("src")).unwrap();
            repo
        }

        fn scope(&self, row: &Row) -> bool {
            let st = Settings::from_values(&Row::new()).unwrap();
            has_close_scope(&self.0, &st, row, None, Some(self.0.to_str().unwrap()))
        }

        /// A chat row named `id` in the test checkout's chat dir, so `commit_proof` can ask the chat store about it.
        fn chat_room(&self, id: &str) {
            let dir = self.0.join("chat");
            fs::create_dir_all(&dir).unwrap();
            // The row is built with serde_json, never a format string: a JSON document in a format string is the
            // base crate's job (checks/run flags it), and serde_json quotes and escapes for us.
            fs::write(
                dir.join("meld.jsonl"),
                format!("{}\n", serde_json::to_string(&json!({"id": id, "from": "tester", "text": format!("row {id}")})).unwrap()),
            )
            .unwrap();
        }

        fn git(&self, args: &[&str]) -> String {
            let git = Git { timeout: std::time::Duration::from_secs(20) };
            let ran = git.call(&self.0, args, How {
                unset: &SELECTION_ENV,
                env: &[("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_AUTHOR_NAME", "Test"), ("GIT_AUTHOR_EMAIL", "test@example.invalid"),
                       ("GIT_COMMITTER_NAME", "Test"), ("GIT_COMMITTER_EMAIL", "test@example.invalid")],
                ..How::default()
            });
            assert!(ran.ok(), "git {args:?}: {ran:?}");
            ran.out
        }

        fn change(&self, path: &str, subject: &str) -> String {
            fs::write(self.0.join(path), subject).unwrap();
            self.git(&["add", "--", path]);
            self.git(&["commit", "-qm", subject]);
            self.git(&["rev-parse", "HEAD"])
        }

        fn check(&self, row: &Row, note: &str, strict: bool) -> Result<Option<Value>, String> {
            self.check_by(row, note, strict, None)
        }

        fn check_by(&self, row: &Row, note: &str, strict: bool, by: Option<&str>) -> Result<Option<Value>, String> {
            let st = Settings::from_values(&Row::new()).unwrap();
            let git = Git { timeout: st.git_timeout };
            let t = crate::Tasks::open(&self.0);
            let purpose = if strict { Purpose::Close } else { Purpose::Observation };
            commit_proof(&t, row, note, None, self.0.to_str(), &st, &git, purpose, by)
        }
    }

    #[test]
    fn a_criterion_naming_a_chat_row_id_is_not_read_as_a_commit_citation() {
        let repo = Checkout::new("chatid");
        let hit = repo.change("src/a.rs", "cure");
        let id = "4a21498908";
        repo.chat_room(id);
        let row = Row::from_iter([
            ("id".to_owned(), json!("task/24159")),
            ("criteria".to_owned(), json!([format!("cure {id} already fits task/23967")])),
            ("refs".to_owned(), json!(["src/a.rs"])),
        ]);
        // The criterion's own id resolves in the chat store: the door reads no commit citation from it.
        assert_eq!(repo.check(&row, &format!("cure {id} already fits task/23967"), true).unwrap(), None);
        let absent = "beefdead99";
        assert!(repo.check(&row, &format!("cure {absent} already fits task/23967"), true).is_err());
        // A real commit on the trunk still proves with a chat id cited beside it.
        let proof = repo.check(&row, &format!("cure {id} landed {hit}"), true).unwrap();
        assert_eq!(proof.unwrap()["shas"], json!([hit]));
        assert_eq!(repo.check(&row, &format!("cure chat:{id}"), true).unwrap(), None);
        // A hex-shaped token that names no room and is not on any trunk is still refused by name.
        let row2 = Row::from_iter([("id".to_owned(), json!("task/1")), ("refs".to_owned(), json!(["src/a.rs"]))]);
        assert!(repo.check(&row2, absent, true).unwrap_err().contains(absent));
    }

    #[test]
    fn close_scope_requires_a_declared_path_or_valid_lane() {
        let root = std::env::temp_dir().join(format!("g5-close-scope-none-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let st = Settings::from_values(&Row::new()).unwrap();
        let mut row = Row::new();
        row.insert("refs".into(), json!(["task/123", "https://example.invalid/src/a.rs", "../src/a.rs", "lane/foo~1", "lane/"]));
        assert!(!has_close_scope(&root, &st, &row, None, None));
        row.insert("branch".into(), json!("refs/heads/lane/fix"));
        assert!(has_close_scope(&root, &st, &row, None, None));
        assert_eq!(close_scope(json!({"refs":["lane/fix.rs"]}).as_object().unwrap()), (vec![], vec!["fix.rs".to_owned()]));
    }

    #[test]
    fn close_checks_every_diff_but_observations_keep_the_message_exception() {
        let repo = Checkout::new("paths");
        let hit = repo.change("src/a.rs", "cure");
        let topic = repo.change("src/b.rs", "same topic");
        let mentions = repo.change("src/b.rs", "reference task/123");
        let spaced = repo.change("src/a.rs ", "not the same path");
        let mut row = Row::from_iter([("id".to_owned(), json!("task/123"))]);
        assert!(!repo.scope(&row));
        assert_eq!(repo.check(&row, "no citation", true).unwrap(), None);
        assert!(repo.check(&row, &topic, true).unwrap_err().contains(&topic));
        assert!(repo.check(&row, &topic, false).unwrap().is_some());
        row.insert("refs".into(), json!(["src/a.rs"]));
        assert!(repo.scope(&row));
        assert_eq!(repo.check(&row, &hit, true).unwrap().unwrap()["paths"], json!(["src/a.rs"]));
        assert!(repo.check(&row, &format!("{hit} {topic}"), true).unwrap_err().contains(&topic));
        assert!(repo.check(&row, &spaced, true).unwrap_err().contains("touches none"));
        assert!(repo.check(&row, &mentions, true).unwrap_err().contains("touches none"));
        assert!(repo.check(&row, &mentions, false).unwrap().is_some());
        assert!(repo.check(&row, &topic, false).is_err());
    }

    #[test]
    fn a_path_ref_with_a_line_suffix_still_names_the_file() {
        let repo = Checkout::new("pathline");
        let hit = repo.change("src/a.rs", "cure");
        let other = repo.change("src/b.rs", "elsewhere");
        let row = |refs: &[&str]| {
            Row::from_iter([("id".to_owned(), json!("task/24045")), ("refs".to_owned(), json!(refs))])
        };
        for cite in ["src/a.rs:88", "src/a.rs:10-20,30", "src/a.rs:10:20"] {
            let r = row(&[cite]);
            assert!(repo.scope(&r), "{cite} names no close scope");
            let record = repo.check(&r, &hit, true).unwrap().unwrap();
            assert_eq!(record["paths"], json!(["src/a.rs"]), "{cite}");
        }
        // The plain ref still proves, and a `:line` ref on a file the commit did not touch refuses.
        assert!(repo.check(&row(&["src/a.rs"]), &hit, true).unwrap().is_some());
        let miss = row(&["src/b.rs:88"]);
        assert!(repo.check(&miss, &hit, true).unwrap_err().contains("touches none"));
        assert!(repo.check(&miss, &other, true).unwrap().is_some());
        // A `:` whose tail is no line number still names no path (`claimed:SEAT`, `lane/NAME`, `mood:SEAT`, `pain:SLUG`).
        assert!(named_paths(&row(&["claimed:fleet-demopc"])).is_empty());
        assert!(named_paths(&row(&["lane/qwen-proxyusage-skip-1216"])).is_empty());
        assert!(named_paths(&row(&["mood:seat-support", "pain:slow-land"])).is_empty());
        assert!(named_dir_prefixes(&row(&["mood:seat-support", "pain:slow-land"])).is_empty());
        assert!(!repo.scope(&row(&["mood:seat-support"])));
        let with_mood = row(&["src/a.rs", "mood:seat-support"]);
        assert_eq!(repo.check(&with_mood, &hit, true).unwrap().unwrap()["paths"], json!(["src/a.rs"]));
        assert!(repo.check(&with_mood, &other, true).unwrap_err().contains("touches none"));
        assert_eq!(named_paths(&row(&["src/a.rs:88"])), vec!["src/a.rs".to_owned()]);
    }

    #[test]
    fn a_folder_ref_too_wide_to_prove_names_the_file_the_close_can_give() {
        let repo = Checkout::new("wideref");
        fs::create_dir_all(repo.0.join("tools/pagecheck")).unwrap();
        let hit = repo.change("tools/pagecheck/crawl.mjs", "cure");
        let row = Row::from_iter([
            ("id".to_owned(), json!("task/26785")),
            ("refs".to_owned(), json!(["tools/pagecheck"])),
        ]);
        let refusal = repo.check(&row, &hit, true).unwrap_err();
        assert!(refusal.contains("cannot prove a close"), "{refusal}");
        assert!(refusal.contains("--ref tools/pagecheck/crawl.mjs"), "{refusal}");
        // The row's other path refs ride beside the named file in the way on: `--ref` corrects the row's path refs
        // (it replaces them, `update.rs` `ref_fields`), so a seat that follows the advice does not lose the scope the
        // close actually failed on.
        let row2 = Row::from_iter([
            ("id".to_owned(), json!("task/26785")),
            ("refs".to_owned(), json!(["tools/pagecheck", "src/main.rs"])),
        ]);
        let way = wide_folder_way_on(&row2, &["tools/pagecheck/crawl.mjs".to_owned()]).unwrap();
        assert!(way.contains("--ref tools/pagecheck/crawl.mjs"), "{way}");
        assert!(way.contains("--ref src/main.rs"), "{way}");
        // A 3+ segment folder ref is a path ref too (`ref_word` takes it, `--ref` replaces it), so it rides beside the
        // named file as well: following the advice does not remove it from the row.
        let row3 = Row::from_iter([
            ("id".to_owned(), json!("task/26785")),
            ("refs".to_owned(), json!(["tools/pagecheck", "rust/crates/fleetd-tasks/src"])),
        ]);
        let way3 = wide_folder_way_on(&row3, &["tools/pagecheck/crawl.mjs".to_owned()]).unwrap();
        assert!(way3.contains("--ref tools/pagecheck/crawl.mjs"), "{way3}");
        assert!(way3.contains("--ref rust/crates/fleetd-tasks/src"), "{way3}");
        // With a real path in scope the row is refused by the named-path leg ("touches none"), which names no way on:
        // the folder ref is not the cause there. The way on is owed only where the too-wide folder is what blocks it.
        let refusal2 = repo.check(&row2, &hit, true).unwrap_err();
        assert!(refusal2.contains("touches none"), "{refusal2}");
        assert!(!refusal2.contains("--ref tools/pagecheck/crawl.mjs"), "{refusal2}");
    }

    #[test]
    fn a_changed_file_equal_to_a_folder_ref_counts() {
        let repo = Checkout::new("eqref");
        // A file whose final segment holds no extension is not a path (path_ref), so a ref naming it is a folder
        // (dir_ref): three or more plain segments, no extension on the last one.
        fs::create_dir_all(repo.0.join("rust/crates")).unwrap();
        let hit = repo.change("rust/crates/Makefile", "cure");
        let other = repo.change("rust/crates/other.rs", "elsewhere");
        let row = |refs: &[&str]| Row::from_iter([("id".to_owned(), json!("task/25435")), ("refs".to_owned(), json!(refs))]);
        // The ref names the file itself: the commit that changed it proves.
        let r = row(&["rust/crates/Makefile"]);
        assert!(repo.scope(&r), "rust/crates/Makefile names no close scope");
        let proof = repo.check(&r, &hit, true);
        assert!(proof.is_ok(), "check: {:?}", proof);
        assert_eq!(repo.check(&r, &hit, true).unwrap().unwrap()["paths"], json!(["rust/crates/Makefile"]));
        // A commit that changed a different file still refuses: the folder prefix without "/" never matches.
        assert!(repo.check(&r, &other, true).unwrap_err().contains("touches none"));
        // A folder ref (three or more segments) still matches what lies below it.
        let dir = row(&["rust/crates/bin"]);
        fs::create_dir_all(repo.0.join("rust/crates/bin")).unwrap();
        let under = repo.change("rust/crates/bin/tool.rs", "under rust/crates/bin");
        assert_eq!(repo.check(&dir, &under, true).unwrap().unwrap()["paths"], json!(["rust/crates/bin/tool.rs"]));
    }

    #[test]
    fn close_accepts_lane_authorship_not_ancestry_or_a_branch_pointing_at_main() {
        let repo = Checkout::new("lane");
        let base = repo.change("src/base.rs", "shared");
        repo.git(&["checkout", "-qb", "lane/fix"]);
        let cure = repo.change("src/fix.rs", "on lane");
        let tip = repo.change("src/other.rs", "also on lane");
        let mut row = Row::from_iter([("refs".to_owned(), json!(["lane/fix"]))]);
        let not_on_trunk = repo.check(&row, &cure, true).unwrap_err();
        assert!(not_on_trunk.contains("not on the trunk"), "{not_on_trunk}");
        assert!(not_on_trunk.contains("land it first (fleet land enter)"), "{not_on_trunk}");
        assert!(not_on_trunk.contains("fleet land where"), "{not_on_trunk}");
        repo.git(&["checkout", "-q", "main"]);
        repo.git(&["merge", "-q", "--ff-only", "lane/fix"]);
        assert!(repo.check(&row, &base, true).is_err());
        let record = repo.check(&row, &format!("{cure} {tip}"), true).unwrap().unwrap();
        assert_eq!(record["lanes"][&cure], "lane/fix");
        assert_eq!(record["lanes"][&tip], "lane/fix");
        repo.git(&["branch", "lane/copy"]);
        row.insert("refs".into(), json!(["lane/copy", "lane/missing"]));
        assert!(repo.check(&row, &tip, true).is_err());
        row.insert("refs".into(), json!(["src/base.rs"]));
        row.insert("lane".into(), json!("fix"));
        assert!(repo.check(&row, &format!("{base} {cure}"), true).unwrap().is_some());
    }

    /// A row that names only the lanes of `refs`: its close proves by `Fit::UnscopedClose`.
    fn lanes_only(refs: &[&str]) -> Row {
        Row::from_iter([("refs".to_owned(), json!(refs))])
    }

    /// danger: refusal: without this test the close door takes ANY cited commit on the trunk as proof, and a false
    /// close lands on a row whose work never reached the trunk.
    #[test]
    fn a_lead_close_over_a_commit_naming_file_and_line_proves_and_records_who_said_it() {
        // Checkout::new makes the directory and inits `main` in it; a fixed name would collide with a sibling test
        // of the same run, so this one takes a fresh directory of its own.
        let repo = Checkout::new("leadcite");
        let root = repo.0.clone();
        // `project-1` is the sibling tests' project name: this fixture registers it and authors its one lead.
        let row = Row::from_iter([
            ("id".to_owned(), json!("task/24695")),
            ("about".to_owned(), json!("project-1")),
            ("refs".to_owned(), json!(["rust/crates/fleetd-seats/src/duty_ops.rs"])),
        ]);
        // The cure lands on another file than the row named at birth, and its message says where the fault stands.
        // The commit CARRIES the file it cites, which is what makes the citation proof and not a mention.
        fs::create_dir_all(root.join("rust/crates/fleetd-tasks/src")).unwrap();
        repo.change(
            "rust/crates/fleetd-tasks/src/update.rs",
            "cure task/24695: the rest hold stands at rust/crates/fleetd-tasks/src/update.rs:702 and is carried over",
        );
        let cure = repo.git(&["rev-parse", "HEAD"]);
        // The project, registered, and its ONE lead authored, in the same home the door reads (the checkout).
        let here = json!(repo.0.display().to_string());
        fs::write(root.join("registry.json"), serde_json::to_string(&json!({"projects": {"project-1": {"name": "project-1", "path": here}}})).unwrap()).unwrap();
        fs::write(
            root.join("registry-authored.json"),
            serde_json::to_string(&json!({"projects": {"project-1": {"path": here, "team": {"v": 1, "members": [
                {"seat": "seat-lead", "family": "test", "role": "lead"}]}}}})).unwrap(),
        )
        .unwrap();
        let note = format!("met: {cure}");
        let record = repo.check_by(&row, &note, true, Some("seat-lead")).unwrap().unwrap();
        assert_eq!(record["said_by"], "seat-lead", "{record}");
        assert_eq!(record["said_on"][0], "rust/crates/fleetd-tasks/src/update.rs:702", "{record}");
        // THE TOOTH: a commit on another matter — one whose message names no FILE:LINE — still refuses.
        repo.git(&["commit", "-q", "--allow-empty", "-m", "unrelated chore"]);
        let other = repo.git(&["rev-parse", "HEAD"]);
        let refusal = repo.check_by(&row, &format!("met {other}"), true, Some("seat-lead")).unwrap_err();
        assert!(refusal.contains("touches none of the paths this row names"), "{refusal}");
        assert!(refusal.contains("fab task update task/24695 --ref"), "{refusal}");
        assert!(refusal.contains("then close again"), "{refusal}");
        // THE TOOTH: a commit on ANOTHER MATTER whose message NAMES a FILE:LINE still refuses. The citation proves
        // only when the commit carries the file it names; a message that merely mentions one proves nothing.
        repo.git(&["commit", "-q", "--allow-empty", "-m", "chore: tidy the docs", "-m", "see rust/crates/fleetd-chat/src/lib.rs:1"]);
        let other_citing = repo.git(&["rev-parse", "HEAD"]);
        let refusal = repo.check_by(&row, &format!("met {other_citing}"), true, Some("seat-lead")).unwrap_err();
        assert!(refusal.contains("touches none of the paths this row names"), "{refusal}");
        // THE TOOTH: the same citing commit, closed by a seat that is not the lead, still refuses.
        let refusal = repo.check_by(&row, &note, true, Some("seat-other")).unwrap_err();
        assert!(refusal.contains("touches none of the paths this row names"), "{refusal}");
        let _ = (cure, note, root);
    }

    #[test]
    fn a_testsize_ref_names_the_path_under_it() {
        let repo = Checkout::new("testsize");
        let hit = repo.change("src/a.rs", "cure");
        let other = repo.change("src/b.rs", "elsewhere");
        let row = Row::from_iter([
            ("id".to_owned(), json!("task/25663")),
            ("refs".to_owned(), json!(["testsize/src/a.rs"])),
        ]);
        assert!(repo.scope(&row), "testsize/src/a.rs names no close scope");
        assert_eq!(named_paths(&row), vec!["src/a.rs".to_owned()]);
        assert_eq!(repo.check(&row, &hit, true).unwrap().unwrap()["paths"], json!(["src/a.rs"]));
        // THE TOOTH: a commit that touched another file only still refuses; the strip names one path, no more.
        assert!(repo.check(&row, &other, true).unwrap_err().contains("touches none"));
    }

    #[test]
    fn a_land_merge_proves_the_lane_that_wrote_its_second_parent() {
        let repo = Checkout::new("landmerge");
        repo.change("src/base.rs", "shared");
        repo.git(&["checkout", "-qb", "lane/fix"]);
        repo.change("src/fix.rs", "on lane");
        repo.git(&["checkout", "-q", "main"]);
        let trunk = repo.change("src/trunk.rs", "main moved on");
        // The lane takes main in before its land, so its last commit is a merge git made by itself.
        repo.git(&["checkout", "-q", "lane/fix"]);
        repo.git(&["merge", "-q", "--no-edit", "main"]);
        repo.git(&["branch", "lane/copy"]);
        repo.git(&["checkout", "-q", "main"]);
        repo.git(&["merge", "-q", "--no-ff", "-m", "land lane/fix", "lane/fix"]);
        let land = repo.git(&["rev-parse", "HEAD"]);
        assert_eq!(repo.git(&["rev-parse", "HEAD^1"]), trunk);
        let record = repo.check(&lanes_only(&["lane/fix"]), &land, true).unwrap().unwrap();
        assert_eq!(record["lanes"][&land], "lane/fix");
        // A branch that only points at the landed tip, and one with no part in the land, prove nothing.
        repo.git(&["branch", "lane/other", &trunk]);
        for lane in ["lane/copy", "lane/other"] {
            assert!(repo.check(&lanes_only(&[lane]), &land, true).unwrap_err().contains("no named path hit"), "{lane}");
        }
        // The lane works on after its land: the land is still its own.
        repo.git(&["checkout", "-q", "lane/fix"]);
        repo.change("src/fix.rs", "a second round");
        assert_eq!(repo.check(&lanes_only(&["lane/fix"]), &land, true).unwrap().unwrap()["lanes"][&land], "lane/fix");
        assert_eq!(repo.check(&Row::from_iter([("refs".to_owned(), json!(["src/other.rs", "lane/fix"]))]), &land, true).unwrap().unwrap()["lanes"][&land], "lane/fix");
        let refusal = repo.check(&Row::from_iter([("refs".to_owned(), json!(["src/other.rs", "lane/copy"]))]), &land, true).unwrap_err();
        assert!(refusal.contains("has no named path hit"), "{refusal}");
    }

    #[test]
    fn a_parent_line_in_a_commit_message_is_no_parent() {
        let repo = Checkout::new("forgedparent");
        repo.change("src/base.rs", "shared");
        repo.git(&["checkout", "-qb", "lane/fix"]);
        let tip = repo.change("src/fix.rs", "never landed");
        repo.git(&["checkout", "-q", "main"]);
        // Once for a reader of any parent, twice for a reader of the second.
        repo.git(&["commit", "-q", "--allow-empty", "-m", &format!("note\n\nparent {tip}\nparent {tip}")]);
        let forged = repo.git(&["rev-parse", "HEAD"]);
        assert!(repo.check(&lanes_only(&["lane/fix"]), &forged, true).unwrap_err().contains("no named path hit"));
        // Nor is the FIRST parent of a merge: that is the trunk the land met, whoever wrote it.
        repo.git(&["checkout", "-qb", "lane/first"]);
        repo.change("src/first.rs", "on the trunk");
        repo.git(&["checkout", "-q", "main"]);
        repo.git(&["merge", "-q", "--ff-only", "lane/first"]);
        repo.git(&["merge", "-q", "--no-ff", "-m", "land lane/fix", "lane/fix"]);
        let land = repo.git(&["rev-parse", "HEAD"]);
        assert!(repo.check(&lanes_only(&["lane/first"]), &land, true).unwrap_err().contains("no named path hit"));
    }

    /// danger: refusal: without these 3 true + 3 planted false checks, honest closes on observed.commit, crate dir
    /// prefixes, or ~N re-entered lanes either refuse wrongly or open false-green holes on passing mentions / wide dirs / other lanes.
    #[test]
    fn honest_closes_prove_observed_dir_prefix_and_reentered_lane_and_refuse_planted_false_cases() {
        let repo = Checkout::new("honestclose");
        repo.change("src/base.rs", "base");

        // 1. Trusted `observed.commit` on trunk with genuine attribution vs passing mentions.
        let obs_attr = repo.change("src/other.rs", "fix(hooks): handle record");
        let obs_tasks_trailer = repo.change("src/other.rs", "fix(reboot): excuse limited seat\n\nTasks: task/24220.");
        let obs_tasks_multi = repo.change("src/other.rs", "fix(reboot): multi trailer\n\nTasks: task/20000, task/24220");
        repo.git(&["checkout", "-qb", "tmp-obs"]);
        let obs_tip = repo.change("src/obs_tip.rs", "fix(hooks): close edge\n\nCloses task/24220");
        repo.git(&["checkout", "-q", "main"]);
        repo.git(&["merge", "-q", "--no-ff", "-m", "land lane/obs-tip", "tmp-obs"]);
        let obs_merge = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["branch", "-D", "tmp-obs"]);
        let obs_row = |rank: &str, sha: &str, trunk_sha: &str| {
            Row::from_iter([
                ("id".to_owned(), json!("task/24220")),
                ("refs".to_owned(), json!(["src/unrelated.rs"])),
                ("observed".to_owned(), json!({
                    "rank": rank, "by": "trunk-meter",
                    "evidence": format!("trunk: commit {sha} reached origin/main and its message names task/24220"),
                    "commit": {"sha": sha, "shas": [sha], "trunk_sha": trunk_sha}
                })),
            ])
        };
        assert!(repo.check(&obs_row("measured", &obs_attr, &obs_merge), &obs_attr, true).unwrap().is_some());
        assert!(repo.check(&obs_row("measured", &obs_tasks_trailer, &obs_tasks_trailer), &obs_tasks_trailer, true).unwrap().is_some());
        assert!(repo.check(&obs_row("measured", &obs_tasks_multi, &obs_tasks_multi), &obs_tasks_multi, true).unwrap().is_some());
        assert!(repo.check(&obs_row("measured", &obs_tip, &obs_merge), &obs_merge, true).unwrap().is_some());
        assert!(repo.check(&obs_row("told", &obs_attr, &obs_merge), &obs_attr, true).is_err());
        for passing in [
            "refactor foo (see task/24220)",
            "unrelated change; see task/24220",
            "cf. task/24220",
            "per task/24220",
            "like task/24220",
            "after task/24220",
            "other tasks task/24220",
        ] {
            let pass_sha = repo.change("src/other.rs", passing);
            assert!(repo.check(&obs_row("measured", &pass_sha, &pass_sha), &pass_sha, true).is_err(), "{passing}");
        }

        // 2. Directory `refs` prefix matching (>=3 segments) vs overly-wide folder refs.
        fs::create_dir_all(repo.0.join("rust/crates/fleetd-planner/src")).unwrap();
        let dir_hit = repo.change("rust/crates/fleetd-planner/src/board.rs", "fix planner board");
        let scoped_dir = Row::from_iter([
            ("id".to_owned(), json!("task/25161")),
            ("refs".to_owned(), json!(["rust/crates/fleetd-planner/src"])),
        ]);
        assert!(repo.scope(&scoped_dir));
        let rec = repo.check(&scoped_dir, &dir_hit, true).unwrap().unwrap();
        assert_eq!(rec["paths"], json!(["rust/crates/fleetd-planner/src/board.rs"]));
        for wide in ["rust/crates", "rust", "go", "src"] {
            let r = Row::from_iter([("id".to_owned(), json!("task/25161")), ("refs".to_owned(), json!([wide]))]);
            assert!(!repo.scope(&r), "{wide}");
            assert!(repo.check(&r, &dir_hit, true).is_err(), "{wide}");
            let r2 = Row::from_iter([("id".to_owned(), json!("task/25161")), ("refs".to_owned(), json!([wide, "src/unrelated.rs"]))]);
            assert!(repo.check(&r2, &dir_hit, true).is_err(), "{wide} + untouched file");
        }

        // 3. Re-entry `~N` suffix on bound lanes (merge + merged tip) vs someone else's `~3` lane.
        let land_as = |tmp: &str, file: &str, change: &str| -> (String, String) {
            repo.git(&["checkout", "-qb", tmp]);
            let tip = repo.change(file, change);
            repo.git(&["checkout", "-q", "main"]);
            let msg = format!("land {change}\n\nLand-Record: {}", json!({"change": change, "author": "seat", "undoes": null}));
            repo.git(&["merge", "-q", "--no-ff", "-m", &msg, tmp]);
            let merge = repo.git(&["rev-parse", "HEAD"]);
            repo.git(&["branch", "-D", tmp]);
            (merge, tip)
        };
        let (re_merge, re_tip) = land_as("tmp-15033", "src/re.rs", "lane/helper-fleet-demopc-task-15033~3");
        let (other_merge, other_tip) = land_as("tmp-other", "src/other2.rs", "lane/other-seat-work~3");
        let lane_row = lanes_only(&["lane/helper-fleet-demopc-task-15033"]);
        assert_eq!(repo.check(&lane_row, &re_merge, true).unwrap().unwrap()["lanes"][&re_merge], "lane/helper-fleet-demopc-task-15033");
        assert_eq!(repo.check(&lane_row, &re_tip, true).unwrap().unwrap()["lanes"][&re_tip], "lane/helper-fleet-demopc-task-15033");
        assert!(repo.check(&lane_row, &other_merge, true).is_err());
        assert!(repo.check(&lane_row, &other_tip, true).is_err());

        let (h_merge, h_tip) = land_as("tmp-h991", "src/h991.rs", "lane/helper-worker-q-task-991");
        let (h_re_merge, h_re_tip) = land_as("tmp-h991-re", "src/h991_re.rs", "lane/helper-worker-q-task-991-b~2");
        repo.git(&["checkout", "-qb", "tmp-h991-subj"]);
        let h_subj_tip = repo.change("src/h991_subj.rs", "subject-only helper land");
        repo.git(&["checkout", "-q", "main"]);
        repo.git(&["merge", "-q", "--no-ff", "-m", "land lane/helper-worker-q-task-991", "tmp-h991-subj"]);
        let h_subj_merge = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["branch", "-D", "tmp-h991-subj"]);

        let row_diff_path = Row::from_iter([
            ("id".to_owned(), json!("task/991")),
            ("refs".to_owned(), json!(["src/daemon.rs"])),
        ]);
        let row_unscoped = Row::from_iter([("id".to_owned(), json!("task/991"))]);
        for r in [&row_diff_path, &row_unscoped] {
            for sha in [&h_merge, &h_tip, &h_re_merge, &h_re_tip, &h_subj_merge, &h_subj_tip] {
                let rec = repo.check(r, sha, true).unwrap_or_else(|e| panic!("expected helper land proof for {sha}: {e}")).unwrap();
                let second = if [&h_re_merge, &h_re_tip].contains(&sha) { "-b" } else { "" }; // the second try's lane is the row's too
                assert_eq!(rec["lanes"][sha], format!("lane/helper-worker-q-task-991{second}"), "{sha}");
            }
        }

        // Planted false: prefix collision (`task-9910` vs `task-991`) and foreign row id (`task-992`).
        let (col_merge, col_tip) = land_as("tmp-h9910", "src/h9910.rs", "lane/helper-worker-q-task-9910");
        let (for_merge, for_tip) = land_as("tmp-h992", "src/h992.rs", "lane/helper-worker-q-task-992");
        for sha in [&col_merge, &col_tip, &for_merge, &for_tip] {
            assert!(repo.check(&row_diff_path, sha, true).is_err(), "foreign/prefix helper lane must refuse: {sha}");
            assert!(repo.check(&row_unscoped, sha, true).is_err(), "foreign/prefix helper lane (unscoped) must refuse: {sha}");
        }

        // Planted false: non-trunk commit (never merged into main).
        repo.git(&["checkout", "-qb", "tmp-offtrunk"]);
        let off_tip = repo.change("src/off.rs", "off trunk");
        repo.git(&["checkout", "-q", "main"]);
        assert!(repo.check(&row_diff_path, &off_tip, true).unwrap_err().contains("not on the trunk"));
        repo.git(&["branch", "-D", "tmp-offtrunk"]);

        // Planted false: reverted trunk land merge (merge, its tip, and the undo commit itself must ALL refuse).
        let (rev_merge, rev_tip) = land_as("tmp-h991-rev", "src/h991_rev.rs", "lane/helper-worker-q-task-991~3");
        let undo_msg = format!(
            "take out lane/helper-worker-q-task-991~3: red\n\nThis reverts commit {rev_merge}.\n\nLand-Record: {}",
            json!({"change": format!("undo {rev_merge} of lane/helper-worker-q-task-991~3"), "author": "worker-q", "undoes": "lane/helper-worker-q-task-991~3"})
        );
        repo.git(&["revert", "--no-commit", "-m", "1", &rev_merge]);
        repo.git(&["commit", "-qm", &undo_msg]);
        let undo_sha = repo.git(&["rev-parse", "HEAD"]);
        for sha in [&rev_merge, &rev_tip, &undo_sha] {
            assert!(repo.check(&row_diff_path, sha, true).is_err(), "reverted land / undo must refuse: {sha}");
            assert!(repo.check(&row_unscoped, sha, true).is_err(), "reverted land / undo (unscoped) must refuse: {sha}");
        }

        // Planted false: plain (non-merge) commit on trunk mentioning task/991 or forging a Land-Record.
        let plain_see = repo.change("src/plain1.rs", "unrelated\n\nsee task/991");
        let plain_forged = repo.change(
            "src/plain2.rs",
            &format!("land lane/helper-worker-q-task-991\n\nLand-Record: {}", json!({"change": "lane/helper-worker-q-task-991", "author": "seat", "undoes": null})),
        );
        for sha in [&plain_see, &plain_forged] {
            assert!(repo.check(&row_diff_path, sha, true).is_err(), "plain commit must refuse: {sha}");
            assert!(repo.check(&row_unscoped, sha, true).is_err(), "plain commit (unscoped) must refuse: {sha}");
        }
    }

    /// danger: refusal: without this test a row that names a root file cannot close on the commit that changed it.
    #[test]
    fn a_ref_naming_a_root_file_proves_the_commit_that_changed_it() {
        let repo = Checkout::new("rootfile");
        let hit = repo.change("Cargo.toml", "[package]\nname = \"cured\"\n");
        let other = repo.change("src/a.rs", "elsewhere");
        let row = Row::from_iter([
            ("id".to_owned(), json!("task/25787")),
            ("refs".to_owned(), json!(["Cargo.toml"])),
        ]);
        // The root file is a named path: the row declares a close scope and the commit that changed it proves.
        assert!(repo.scope(&row), "Cargo.toml named no close scope");
        assert_eq!(named_paths(&row), vec!["Cargo.toml".to_owned()]);
        assert_eq!(repo.check(&row, &hit, true).unwrap().unwrap()["paths"], json!(["Cargo.toml"]));
        // THE TOOTH: the same row over a commit that changed another file only still refuses.
        assert!(repo.check(&row, &other, true).unwrap_err().contains("touches none"));
        // A root file named in a sentence, not a ref, proves nothing: no ref, no scope.
        let mentioned = Row::from_iter([
            ("id".to_owned(), json!("task/25787")),
            ("criteria".to_owned(), json!(["the cure lands in Cargo.toml"])),
        ]);
        assert!(!repo.scope(&mentioned), "a loose word in a criterion named a close scope");
        assert!(named_paths(&mentioned).is_empty());
    }

    #[test]
    fn a_slash_word_with_no_extension_passes_when_tracked_on_main() {
        let repo = Checkout::new("slashnoext");
        fs::create_dir_all(repo.0.join("scripts")).unwrap();
        let tracked = repo.change("scripts/land-secrets-check", "add scripts/land-secrets-check");
        let row = Row::from_iter([
            ("id".to_owned(), json!("task/25575")),
            ("project".to_owned(), json!("fleet")),
            ("repo".to_owned(), json!(repo.0.to_str().unwrap())),
            ("refs".to_owned(), json!(["scripts/land-secrets-check"])),
        ]);
        // The word is tracked on main: it classifies as a path and the commit that added it proves.
        let proof = repo.check(&row, &tracked, true).unwrap().unwrap();
        assert_eq!(proof["paths"], json!(["scripts/land-secrets-check"]));
        // A word no repository tracks on its main names no path, and the refusal says so by name.
        let row2 = Row::from_iter([
            ("id".to_owned(), json!("task/25575")),
            ("project".to_owned(), json!("fleet")),
            ("repo".to_owned(), json!(repo.0.to_str().unwrap())),
            ("refs".to_owned(), json!(["scripts/not-tracked-here"])),
        ]);
        let err = repo.check(&row2, &tracked, true).unwrap_err();
        assert!(err.contains("not tracked on main"), "{err}");
        fs::create_dir_all(repo.0.join("rust/crates")).unwrap();
        repo.change("rust/crates/x.rs", "under rust/crates");
        let row3 = Row::from_iter([
            ("id".to_owned(), json!("task/25575")),
            ("project".to_owned(), json!("fleet")),
            ("repo".to_owned(), json!(repo.0.to_str().unwrap())),
            ("refs".to_owned(), json!(["rust/crates"])),
        ]);
        let err = repo.check(&row3, &tracked, true).unwrap_err();
        assert!(err.contains("not tracked on main"), "{err}");
    }

    #[test]
    fn has_close_scope_reads_a_ref_the_way_commit_proof_reads_it() {
        let repo = Checkout::new("scope-agrees");
        fs::create_dir_all(repo.0.join("scripts")).unwrap();
        repo.change("scripts/land-secrets-check", "add scripts/land-secrets-check");
        let tracked_word = Row::from_iter([
            ("id".to_owned(), json!("task/25951")),
            ("project".to_owned(), json!("fleet")),
            ("repo".to_owned(), json!(repo.0.to_str().unwrap())),
            ("refs".to_owned(), json!(["scripts/land-secrets-check"])),
        ]);
        assert!(repo.scope(&tracked_word), "scripts/land-secrets-check names no close scope");
        // A word no repository tracks on its main names no path: still no scope, and the refusal names it.
        let untracked_word = Row::from_iter([
            ("id".to_owned(), json!("task/25951")),
            ("project".to_owned(), json!("fleet")),
            ("repo".to_owned(), json!(repo.0.to_str().unwrap())),
            ("refs".to_owned(), json!(["scripts/not-tracked-here"])),
        ]);
        assert!(!repo.scope(&untracked_word), "an untracked word named a close scope");
        // Must not change: a row that names no file at all still has no scope.
        let no_file = Row::from_iter([("id".to_owned(), json!("task/25951")), ("refs".to_owned(), json!(["task/25951"]))]);
        assert!(!repo.scope(&no_file));
    }

    #[test]
    fn a_commit_below_a_reverted_lanes_tip_is_taken_out() {
        let repo = Checkout::new("taken-out-below-tip");
        repo.change("src/base.rs", "base");
        repo.git(&["checkout", "-q", "-b", "lane/two"]);
        let first = repo.change("src/one.rs", "the first of two");
        let second = repo.change("src/two.rs", "the second of two");
        repo.git(&["checkout", "-q", "main"]);
        repo.git(&["merge", "-q", "--no-ff", "-m", "land lane/two", "lane/two"]);
        let landed = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["revert", "--no-edit", "-m", "1", &landed]);
        let tip = repo.git(&["rev-parse", "HEAD"]);
        assert_eq!(taken_out(&repo.0, &first, &tip), Some(true), "the commit below the lane tip is taken out");
        assert_eq!(taken_out(&repo.0, &second, &tip), Some(true), "the lane tip is taken out");
        assert_eq!(taken_out(&repo.0, &landed, &tip), Some(true), "the landing itself is taken out");
        repo.git(&["revert", "--no-edit", &tip]);
        let back = repo.git(&["rev-parse", "HEAD"]);
        assert_eq!(taken_out(&repo.0, &first, &back), Some(false), "the undo undone reads in again");
        assert_eq!(taken_out(&repo.0, &second, &back), Some(false), "the undo undone reads in again");
    }

    #[test]
    fn a_reverted_landing_asked_by_a_short_sha_reads_out() {
        let repo = Checkout::new("taken-out-short-sha");
        repo.change("src/base.rs", "base");
        repo.git(&["checkout", "-q", "-b", "lane/short"]);
        let inside = repo.change("src/one.rs", "the commit inside the lane");
        repo.git(&["checkout", "-q", "main"]);
        repo.git(&["merge", "-q", "--no-ff", "-m", "land lane/short", "lane/short"]);
        let landed = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["revert", "--no-edit", "-m", "1", &landed]);
        let tip = repo.git(&["rev-parse", "HEAD"]);
        let short = &landed[..12];
        assert_eq!(taken_out(&repo.0, short, &tip), Some(true), "the landing asked by a short sha reads out");
        assert_eq!(taken_out_at(&repo.0, short, &tip), Some(true));
        assert_eq!(taken_out(&repo.0, &inside[..12], &tip), Some(true), "the commit inside it reads out too");
        assert_eq!(taken_out_at(&repo.0, "deadbeef", &tip), None, "a sha git names no commit for reads as none");
        assert_eq!(taken_out(&repo.0, "deadbeef", &tip), None, "and no reading is never an answer that it stands");
    }

    #[test]
    fn a_kept_out_set_answers_without_asking_git_again() {
        let repo = Checkout::new("taken-out-set-kept");
        repo.change("src/base.rs", "base");
        repo.git(&["checkout", "-q", "-b", "lane/two"]);
        let first = repo.change("src/one.rs", "the first of two");
        let second = repo.change("src/two.rs", "the second of two");
        repo.git(&["checkout", "-q", "main"]);
        repo.git(&["merge", "-q", "--no-ff", "-m", "land lane/two", "lane/two"]);
        let landed = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&["revert", "--no-edit", "-m", "1", &landed]);
        let tip = repo.git(&["rev-parse", "HEAD"]);
        assert_eq!(taken_out(&repo.0, &first, &tip), Some(true), "the set is built and answers");
        let execs = crate::git::thread_git_execs();
        assert_eq!(taken_out_at(&repo.0, &first, &tip), Some(true));
        assert_eq!(taken_out_at(&repo.0, &second, &tip), Some(true));
        assert_eq!(taken_out_at(&repo.0, &landed, &tip), Some(true));
        assert_eq!(crate::git::thread_git_execs(), execs, "the kept set answers with no git call");
    }
}

#[cfg(test)]
mod audit16_tests {
    use super::*;

    #[test]
    fn audit16_project_setting_list_rejects_dotdot_project() {
        let outer = std::env::temp_dir().join(format!("g5commitproof-audit16-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outer);
        let root = outer.join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(outer.join("settings.json"), r#"{"k":["escaped"]}"#).unwrap();
        let got = project_setting_list(&root, "..", "k");
        let _ = std::fs::remove_dir_all(&outer);
        assert!(got.is_empty(), "project_setting_list must reject `..` traversal, got {got:?}");
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn resolve_extra_repo_rejects_parent_traversal_spec() {
        let outer = std::env::temp_dir().join(format!("g5-commitproof-w3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outer);
        let escape = outer.join("escape_repo");
        let primary = outer.join("a").join("b").join("c").join("primary");
        let sibling = outer.join("a").join("b").join("c").join("sibling");
        for d in [&escape, &primary, &sibling] {
            std::fs::create_dir_all(d).unwrap();
        }
        let projects = serde_json::Map::new();
        let escaped = resolve_extra_repo(&projects, "../../../escape_repo", Some(&primary));
        let allowed = resolve_extra_repo(&projects, "sibling", Some(&primary));
        let _ = std::fs::remove_dir_all(&outer);
        assert!(
            escaped.is_none(),
            "resolve_extra_repo must reject `..` traversal spec, got {escaped:?}"
        );
        assert_eq!(allowed, Some(sibling), "normal sibling repo must still resolve");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn claim_repos_and_lanes_dedups_and_caches_large_git_config() {
        let root = std::env::temp_dir().join(format!("g5-commitproof-claims-rchar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let main_repo = root.join("repo");
        let git_dir = main_repo.join(".git");
        std::fs::create_dir_all(git_dir.join("worktrees")).unwrap();

        let mut cfg = String::from("[core]\n\trepositoryformatversion = 0\n[branch \"lane/target\"]\n\tfabTask = task/999\n");
        for i in 0..5000 {
            cfg.push_str(&format!("[branch \"lane/other-{i:05}\"]\n\tremote = origin\n\tmerge = refs/heads/lane/other-{i:05}\n\tfabTask = task/{i}\n"));
        }
        assert!(cfg.len() > 380_000, "config fixture must match ~395 KB live size (got {})", cfg.len());
        std::fs::write(git_dir.join("config"), &cfg).unwrap();

        let mut claims = serde_json::Map::new();
        for i in 0..40 {
            let wt = root.join(format!("wt-{i}"));
            let wt_git = git_dir.join("worktrees").join(format!("wt-{i}"));
            std::fs::create_dir_all(&wt).unwrap();
            std::fs::create_dir_all(&wt_git).unwrap();
            std::fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();
            std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
            claims.insert(
                format!("worktree:fleet:other-{i}"),
                serde_json::json!({"repo": wt.to_string_lossy(), "task": format!("task/{i}")}),
            );
        }
        std::fs::write(root.join("claims.json"), serde_json::to_string(&claims).unwrap()).unwrap();
        let mut projects = serde_json::Map::new();
        projects.insert("fleet".into(), serde_json::json!({"checkout": main_repo.to_string_lossy()}));

        // 1. Even unsettled (freshly written .git/config), 40 claims sharing one common git dir
        //    must read .git/config at most once (< 1.5 MiB), not 40+ times (~16+ MiB).
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (repos, lanes) = claim_repos_and_lanes(&root, "claims.json", &projects, Some("task/999"), &[]);
        let cold_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(lanes.iter().any(|l| l == "target"), "expected lane/target, got {lanes:?}");
        assert!(!repos.is_empty(), "expected repo match");
        assert!(
            cold_rchar < 1_500_000,
            "unsettled claim_repos_and_lanes over 40 claims read {cold_rchar} B (must be < 1.5 MiB)"
        );

        // 2. Once settled, 4 repeat calls must hit filecache (< 128 KiB total).
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let _ = claim_repos_and_lanes(&root, "claims.json", &projects, Some("task/999"), &[]);
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..4 {
            let (_, l) = claim_repos_and_lanes(&root, "claims.json", &projects, Some("task/999"), &[]);
            assert!(l.iter().any(|x| x == "target"));
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert!(
            warm_rchar < 128 * 1024,
            "4 warm settled claim_repos_and_lanes calls read {warm_rchar} B (must be < 128 KiB)"
        );

        // 3. Appending a new binding invalidates cleanly.
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).open(git_dir.join("config")).unwrap();
            writeln!(f, "[branch \"lane/added\"]\n\tfabTask = task/999").unwrap();
        }
        let (_, updated) = claim_repos_and_lanes(&root, "claims.json", &projects, Some("task/999"), &[]);
        assert!(updated.iter().any(|l| l == "added"), "new config binding must be observed: {updated:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn project_setting_list_resolves_words_delta() {
        let root = std::env::temp_dir().join(format!("commitproof-delta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("demo")).unwrap();
        std::fs::write(
            root.join("demo").join("settings.json"),
            serde_json::json!({"tasks.commit_proof.extra_repos": {"add": ["~/repo-a", "~/repo-b"], "drop": ["~/repo-b"]}}).to_string(),
        ).unwrap();
        let got = project_setting_list_under(&root, "demo", EXTRA_REPOS_KEY);
        assert_eq!(got, vec!["~/repo-a".to_owned()]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn close_fetches_stale_origin_trunk_once_before_refusing_not_on_trunk() {
        use crate::settings::Settings;
        use serde_json::json;
        use std::fs;
        let base = std::env::temp_dir().join(format!("g5-close-fetch-17480-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (bare, repo_a, repo_b) = (base.join("origin.git"), base.join("a"), base.join("b"));
        fs::create_dir_all(&bare).unwrap();
        fs::create_dir_all(&repo_a).unwrap();
        let run = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(dir)
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.invalid"]).args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        run(&bare, &["init", "-q", "--bare", "-b", "main"]);
        run(&repo_a, &["init", "-q", "-b", "main"]);
        fs::create_dir_all(repo_a.join("src")).unwrap();
        fs::write(repo_a.join("src/a.rs"), "one\n").unwrap();
        run(&repo_a, &["add", "."]);
        run(&repo_a, &["commit", "-qm", "init"]);
        let init_sha = run(&repo_a, &["rev-parse", "HEAD"]);
        run(&repo_a, &["remote", "add", "origin", bare.to_str().unwrap()]);
        run(&repo_a, &["push", "-qu", "origin", "main"]);

        run(&base, &["clone", "-q", bare.to_str().unwrap(), repo_b.to_str().unwrap()]);
        run(&repo_b, &["checkout", "-qb", "lane/fix"]);
        fs::write(repo_b.join("src/a.rs"), "landed\n").unwrap();
        run(&repo_b, &["commit", "-qam", "landed fix"]);
        let landed_sha = run(&repo_b, &["rev-parse", "HEAD"]);
        // Simulate landing engine pushing to bare origin/main while repo_b's refs/remotes/origin/main stays stale at init_sha.
        run(&repo_b, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        run(&repo_b, &["update-ref", "refs/remotes/origin/main", &init_sha]);
        fs::write(repo_b.join("src/a.rs"), "unlanded\n").unwrap();
        run(&repo_b, &["commit", "-qam", "unlanded"]);
        let unlanded_sha = run(&repo_b, &["rev-parse", "HEAD"]);

        let st = Settings::from_values(&Row::new()).unwrap();
        let git = Git { timeout: st.git_timeout };
        let t = crate::Tasks::open(&base);
        let row = Row::from_iter([("id".to_owned(), json!("task/27480")), ("refs".to_owned(), json!(["src/a.rs"]))]);

        // Case 1: local object exists, refs/remotes/origin/main is stale -> fetches once and proves.
        let proof = commit_proof(&t, &row, &landed_sha, None, repo_b.to_str(), &st, &git, Purpose::Close, None);
        assert!(proof.is_ok(), "stale origin/main must fetch once and accept landed commit: {proof:?}");

        // Unlanded commit still refuses "is not on the trunk".
        let err = commit_proof(&t, &row, &unlanded_sha, None, repo_b.to_str(), &st, &git, Purpose::Close, None).unwrap_err();
        assert!(err.contains("is not on the trunk"), "unlanded commit must still refuse: {err}");

        // Case 2: commit pushed to bare origin/main from another checkout (object not yet in repo_b).
        run(&repo_a, &["pull", "-q", "--ff-only", "origin", "main"]);
        fs::write(repo_a.join("src/a.rs"), "remote-landed\n").unwrap();
        run(&repo_a, &["commit", "-qam", "remote landed"]);
        let remote_sha = run(&repo_a, &["rev-parse", "HEAD"]);
        run(&repo_a, &["push", "-q", "origin", "main"]);
        let proof2 = commit_proof(&t, &row, &remote_sha, None, repo_b.to_str(), &st, &git, Purpose::Close, None);
        assert!(proof2.is_ok(), "remote-only freshly landed commit must fetch once and prove: {proof2:?}");

        let _ = fs::remove_dir_all(&base);
    }
}
